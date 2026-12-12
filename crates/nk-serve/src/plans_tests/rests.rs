//! A run that asks a person rests and gives up its place. The fake `nika` and planner of the parent; the
//! runner here goes through the gate the loop gives it, as the engine does: asked something, the gate puts the question
//! to Nanika without waiting and asks the run's token to rest, and the runner leaves its run at rest (a log with no end).
//! Carried on, the run (through `resume`) asks the same question again and is handed the answer.

use super::beside::{ONE, TWO, say_run};
use super::*;
use crate::state::{Pause, RestAnswer, RunAsk};
use nk_core::{FailReason, HumanAsk};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

const QUESTION: &str = "Phase build has reached the budget";
const HELP_WITH_RUN: &str = "Agents: state, tasks, task, ask (--options and/or --text, --run), screen put\n";

/// What the fake runner does and what a test wants to know of it.
#[derive(Default)]
struct Rest {
    counter: AtomicU32,
    /// "start <title>", "resume <title>", "rest <title>", "answered <title>: <answer> by <who>", "end <title>", ...
    trail: Mutex<Vec<String>>,
    /// The missions that ask a question (by title) when they are run.
    asking: Mutex<HashSet<String>>,
    /// The missions that ask their question LATE: when `ask <title>` is released (the loop may have been asked to drain by then).
    late_asking: Mutex<HashSet<String>>,
    /// The missions allowed to end (by title).
    released: Mutex<HashSet<String>>,
    /// The title of the mission each run was started for, so that a resume knows what it carries on.
    titles: Mutex<HashMap<String, String>>,
    /// Every question the gate was asked: the run and the title.
    gated: Mutex<Vec<(String, String)>>,
    /// Missions that ask the same question a second time right after they were given the answer to the first.
    again: Mutex<HashSet<String>>,
    /// Missions that, carried on, start an attempt first and only then ask the question (the question the answer was kept for
    /// does not come first).
    attempt_first: Mutex<HashSet<String>>,
    /// Missions that, carried on, wait for `go <title>` before they do anything, and leave at the boundary a rest asks for
    /// (a hold that comes on meanwhile).
    slow_resume: Mutex<HashSet<String>>,
    /// Called when the gate left a run at rest: a stop that lands at that moment (it may cancel the token). The run then ends
    /// as its token says, and its log has the end.
    at_gate: Mutex<Option<Arc<dyn Fn(&CancelToken) + Send + Sync>>>,
    /// The hold watcher wakes the run's token in the instant between the gate's answer and the engine's look at it.
    wake_at_gate: std::sync::atomic::AtomicBool,
    /// The engine fails right after the gate put the question (a log write that fails): the run ends in an error.
    fail_at_gate: std::sync::atomic::AtomicBool,
    /// After the `at_gate` hook ran, the run still rests (its log has no end): a stop that is written down while the run rests.
    hook_then_rests: std::sync::atomic::AtomicBool,
}

impl Rest {
    fn asks(&self, title: &str) {
        self.asking.lock().unwrap().insert(title.to_string());
    }
    fn asks_late(&self, title: &str) {
        self.late_asking.lock().unwrap().insert(title.to_string());
    }
    /// For a mission that asks late: waits until `ask <title>` is released, and says whether to ask (false when the run was cancelled first).
    fn wait_to_ask(&self, title: &str, cancel: &CancelToken) -> bool {
        if !self.late_asking.lock().unwrap().contains(title) {
            return false;
        }
        loop {
            if self.released.lock().unwrap().contains(&format!("ask {title}")) {
                return true;
            }
            if cancel.is_cancelled() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn release(&self, title: &str) {
        self.released.lock().unwrap().insert(title.to_string());
    }
    fn trail(&self) -> Vec<String> {
        self.trail.lock().unwrap().clone()
    }
    fn mark(&self, line: String) {
        self.trail.lock().unwrap().push(line);
    }
    fn has(&self, line: &str) -> bool {
        self.trail().iter().any(|seen| seen == line)
    }
    fn count(&self, line: &str) -> usize {
        self.trail().iter().filter(|seen| *seen == line).count()
    }
    fn remember(&self, run: &str, title: &str) {
        self.titles.lock().unwrap().insert(run.to_string(), title.to_string());
    }

    /// One run, new (`resumed` false) or carried on.
    #[allow(clippy::too_many_arguments)]
    fn go(&self, title: &str, run: &RunId, resumed: bool, reporter: &Arc<dyn Reporter>, gate: &Arc<dyn HumanGate>, cancel: &CancelToken, dir: &Path) -> Outcome<RunSummary> {
        self.remember(run.as_str(), title);
        self.mark(format!("{} {title}", if resumed { "resume" } else { "start" }));
        let log_path = dir.join(format!("{run}.jsonl"));
        std::fs::write(&log_path, "").unwrap();
        let summary = |outcome: RunOutcome| RunSummary { run: run.clone(), outcome, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path: log_path.clone() };
        if !resumed {
            let spec = MissionSpec { title: title.to_string(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
            reporter.on_event(&Event { seq: 1, at_ms: 1, run: run.clone(), phase: None, attempt: None, kind: EventKind::RunStarted { title: title.to_string(), repo: None, phases: vec![], spec, effort_recorded: false } });
        }
        // A stopped run carried on is finished at once, with no worker and no question (as the engine does, which writes
        // the end of the run in its log).
        if cancel.is_cancelled() {
            self.mark(format!("cancelled {title}"));
            let end = Event { seq: 99, at_ms: 99, run: run.clone(), phase: None, attempt: None, kind: EventKind::RunFinished { outcome: RunOutcome::Cancelled } };
            std::fs::write(&log_path, format!("{}\n", serde_json::to_string(&end).unwrap())).unwrap();
            return Ok(summary(RunOutcome::Cancelled));
        }
        if resumed && self.slow_resume.lock().unwrap().contains(title) {
            loop {
                if self.released.lock().unwrap().contains(&format!("go {title}")) {
                    break;
                }
                if cancel.is_cancelled() {
                    self.mark(format!("cancelled {title}"));
                    return Ok(summary(RunOutcome::Cancelled));
                }
                if cancel.is_rest_asked() {
                    // A rest at a boundary (the hold): the log has no end.
                    self.mark(format!("boundary rest {title}"));
                    return Ok(summary(RunOutcome::Cancelled));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if resumed && self.attempt_first.lock().unwrap().contains(title) {
            let started = EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier: nk_core::Tier::Work, effort: None };
            reporter.on_event(&Event { seq: 9, at_ms: 9, run: run.clone(), phase: Some("build".into()), attempt: Some(1), kind: started });
            self.mark(format!("attempt {title}"));
        }
        if self.asking.lock().unwrap().contains(title) || self.wait_to_ask(title, cancel) {
            let ask_id = format!("ask-{}", if resumed { 2 } else { 1 });
            let ask = HumanAsk { ask_id, title: QUESTION.to_string(), detail: "$0.50 is spent of the $0.40 budget.".to_string(), options: vec!["keep going".to_string(), "stop".to_string()] };
            reporter.on_event(&Event { seq: 10, at_ms: 10, run: run.clone(), phase: Some("build".into()), attempt: None, kind: EventKind::HumanAsked { ask: ask.clone() } });
            self.gated.lock().unwrap().push((run.to_string(), ask.title.clone()));
            return match gate.ask(run, &ask, cancel) {
                Ok(answer) => {
                    self.mark(format!("answered {title}: {} by {}", answer.answer, answer.by));
                    let done = answer.answer == "keep going";
                    reporter.on_event(&Event { seq: 11, at_ms: 11, run: run.clone(), phase: Some("build".into()), attempt: None, kind: EventKind::HumanAnswered { answer } });
                    if done && self.again.lock().unwrap().remove(title) {
                        // The same question a second time: it is a new question, so it goes to Nanika.
                        let second = HumanAsk { ask_id: "ask-3".to_string(), ..ask.clone() };
                        reporter.on_event(&Event { seq: 12, at_ms: 12, run: run.clone(), phase: Some("build".into()), attempt: None, kind: EventKind::HumanAsked { ask: second.clone() } });
                        self.gated.lock().unwrap().push((run.to_string(), second.title.clone()));
                        return match gate.ask(run, &second, cancel) {
                            Err(fault) if fault.kind == nk_core::FaultKind::Cancelled && !cancel.is_cancelled() => {
                                self.mark(format!("rest {title}"));
                                Ok(summary(RunOutcome::Cancelled))
                            }
                            Ok(again) => {
                                self.mark(format!("answered again {title}: {} by {}", again.answer, again.by));
                                Ok(summary(RunOutcome::Accepted))
                            }
                            Err(fault) => {
                                self.mark(format!("not answered again {title}: {}", fault.message));
                                Ok(summary(RunOutcome::Failed { phase: None, why: FailReason::Internal { detail: fault.message } }))
                            }
                        };
                    }
                    Ok(summary(if done { RunOutcome::Accepted } else { RunOutcome::Failed { phase: None, why: FailReason::Rejected { by: "joan".into() } } }))
                }
                // The engine's rule: a gate that answers "cancelled" while the run's token is not cancelled leaves the run at rest
                // (the token's own rest bit is not looked at: the gate does not touch it).
                Err(fault) if fault.kind == nk_core::FaultKind::Cancelled && !cancel.is_cancelled() => {
                    if self.wake_at_gate.load(Ordering::SeqCst) {
                        cancel.wake();
                    }
                    if self.fail_at_gate.load(Ordering::SeqCst) {
                        return Err(Fault::io("the run's log could not be written"));
                    }
                    // A stop that lands at this moment: the run ends as its token says, and its log has the end.
                    let hook = self.at_gate.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        hook(cancel);
                        if self.hook_then_rests.load(Ordering::SeqCst) {
                            self.mark(format!("rest {title}"));
                            return Ok(summary(RunOutcome::Cancelled));
                        }
                        let outcome = if cancel.is_cancelled() { RunOutcome::Cancelled } else { RunOutcome::Accepted };
                        let end = Event { seq: 99, at_ms: 99, run: run.clone(), phase: None, attempt: None, kind: EventKind::RunFinished { outcome: outcome.clone() } };
                        std::fs::write(&log_path, format!("{}\n", serde_json::to_string(&end).unwrap())).unwrap();
                        return Ok(summary(outcome));
                    }
                    // Left at rest: the log has no end.
                    self.mark(format!("rest {title}"));
                    Ok(summary(RunOutcome::Cancelled))
                }
                Err(fault) if fault.kind == nk_core::FaultKind::Cancelled => Ok(summary(RunOutcome::Cancelled)),
                Err(fault) => {
                    self.mark(format!("not answered {title}: {}", fault.message));
                    Ok(summary(RunOutcome::Failed { phase: None, why: FailReason::Internal { detail: fault.message } }))
                }
            };
        }
        loop {
            if self.released.lock().unwrap().contains(title) {
                self.mark(format!("end {title}"));
                return Ok(summary(RunOutcome::Accepted));
            }
            if cancel.is_cancelled() {
                self.mark(format!("cancelled {title}"));
                let end = Event { seq: 99, at_ms: 99, run: run.clone(), phase: None, attempt: None, kind: EventKind::RunFinished { outcome: RunOutcome::Cancelled } };
                std::fs::write(&log_path, format!("{}\n", serde_json::to_string(&end).unwrap())).unwrap();
                return Ok(summary(RunOutcome::Cancelled));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

struct Goes {
    rest: Arc<Rest>,
    reporter: Arc<dyn Reporter>,
    gate: Arc<dyn HumanGate>,
    dir: PathBuf,
}

impl MissionRunner for Goes {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        let run = self.new_run_id().unwrap_or_else(|| RunId::from("run_r0"));
        self.run_as(spec, &run, cancel)
    }
    fn run_as(&self, spec: &MissionSpec, run: &RunId, cancel: &CancelToken) -> Outcome<RunSummary> {
        self.rest.go(&spec.title, run, false, &self.reporter, &self.gate, cancel, &self.dir)
    }
    fn new_run_id(&self) -> Option<RunId> {
        Some(RunId::from(format!("run_r{}", self.rest.counter.fetch_add(1, Ordering::SeqCst) + 1).as_str()))
    }
}

/// A config that reads the hold and the stops, carries runs on through the fake runner, and rests a run that asks.
fn config_for(world: &World, rest: &Arc<Rest>) -> ServeConfig {
    let mut config = world.holding();
    let (rest, dir) = (Arc::clone(rest), world.dir.path().to_path_buf());
    config.resume = Some(Arc::new(move |run: &str, reporter: Arc<dyn Reporter>, gate: Arc<dyn HumanGate>, history: Arc<HistoryFn>, cancel: &CancelToken| {
        history(&[]);
        let title = rest.titles.lock().unwrap().get(run).cloned().unwrap_or_else(|| "unknown".to_string());
        rest.go(&title, &RunId::from(run), true, &reporter, &gate, cancel, &dir)
    }));
    config
}

/// Like `live`, with the runner above. A test that never gets where it says is ended after 20 seconds.
fn live_rest(world: &World, config: &ServeConfig, planner: &Planner, rest: &Arc<Rest>, until: impl Fn(&World) -> bool) -> Vec<String> {
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let dir = world.dir.path().to_path_buf();
    let result = std::thread::scope(|scope| {
        struct Stop<'a>(&'a CancelToken);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _stop = Stop(&cancel);
        let handle = scope.spawn(|| {
            serve(
                config,
                &|ask, _cancel| planner.plan(ask),
                &|reporter, gate| Ok(Arc::new(Goes { rest: Arc::clone(rest), reporter, gate, dir: dir.clone() }) as Arc<dyn MissionRunner>),
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        let started = Instant::now();
        while !until(world) {
            if started.elapsed() > crate::fakenika::LONG {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point within two minutes.\ntrail: {:#?}\ncalls: {:#?}\nlog: {:#?}", rest.trail(), world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap()
    });
    assert_eq!(result, Ok(()));
    log.into_inner().unwrap()
}

/// The questions the loop (or a gate) put to Nanika with this title, as the calls to `nika ask`.
fn question_calls(world: &World) -> Vec<Vec<String>> {
    world.calls_of("ask").into_iter().filter(|call| call.get(1).is_some_and(|title| crate::server::names::is_titled(title, QUESTION))).collect()
}


fn pause_of(world: &World, task: usize) -> Option<Pause> {
    world.entry(task).and_then(|entry| entry.pause)
}

fn asked_of(world: &World, task: usize) -> Option<RunAsk> {
    pause_of(world, task).and_then(|pause| pause.asked)
}

/// The number of the question task `task`'s run rests on (`apr_<n>`): the numbers are given in the order questions are
/// put, which depends on the turn each was put in.
fn rest_question(world: &World, task: usize) -> u32 {
    asked_of(world, task).and_then(|asked| asked.approval.trim_start_matches("apr_").parse().ok()).unwrap_or(0)
}

fn lines_with(world: &World, thread: &str, what: &str) -> usize {
    world.said_in(thread).iter().filter(|line| line.contains(what)).count()
}

/// Task 1 asks, rests, and the question is open in Nanika with its id written down.
fn rests_on_a_question(world: &World) -> bool {
    asked_of(world, 1).is_some_and(|asked| !asked.approval.is_empty())
}

// ------------------------------------------------------------------------------------------ the tests

mod answers;
mod choices;
mod names;
mod round2;
mod round3;
mod round4;

/// The review's W1 and the lead's break of `waits_in_place(..., self.drain.draining())`: a run that asks a person AFTER the loop was
/// asked to drain is put to rest when `rests_ahead` is already reached (here 0: no new question rests), so that it does not hold the
/// drain until somebody answers. With the loop not draining the same question waits in place (the limit stands).
#[test]
fn a_run_that_asks_a_person_while_the_loop_drains_is_put_to_rest_even_when_rests_ahead_is_reached() {
    use super::drain::drain_with;
    let world = World::new(1);
    world.set("help.txt", HELP_WITH_RUN);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks_late(ONE);
    let mut config = config_for(&world, &rest);
    config.rests_ahead = 0;
    let dir = world.dir.path().to_path_buf();
    let released = std::sync::atomic::AtomicBool::new(false);
    let first_between = Mutex::new(None::<Instant>);
    let (log, was_cancelled) = drain_with(
        &world,
        &config,
        &planner,
        &|reporter, gate| Ok(Arc::new(Goes { rest: Arc::clone(&rest), reporter, gate, dir: dir.clone() }) as Arc<dyn MissionRunner>),
        &|| rest.trail(),
        |w| {
            say_run(w, 1, &done, 100);
            rest.has(&format!("start {ONE}"))
        },
        |w| {
            // The drain is asked; the run is let ask once the loop has said it drains (and not before: every turn after that drains).
            let mut first = first_between.lock().unwrap();
            let began = *first.get_or_insert_with(Instant::now);
            let seen = w.agent_notes().iter().any(|note| note.starts_with("draining for a restart"));
            if (seen || began.elapsed() > Duration::from_secs(3)) && !released.swap(true, std::sync::atomic::Ordering::SeqCst) {
                rest.release(&format!("ask {ONE}"));
            }
        },
    );
    assert!(!was_cancelled, "the loop left by itself, so the run did not hold the drain: {log:#?}");
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}")], "the run asked and was put to rest, not left waiting in place");
    let asked = asked_of(&world, 1).expect("the entry keeps the question, which is open in Nanika");
    assert_eq!(asked.title, QUESTION);
    assert!(world.closed(1).is_none(), "the run is at rest, not closed: it is carried on at the next start");
}

#[test]
fn a_run_that_asks_rests_with_its_question_open_and_the_next_approved_plan_starts() {
    let world = World::new(2);
    world.set("help.txt", HELP_WITH_RUN);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        if rests_on_a_question(w) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        // The second run is started while the first rests: hold it, to see what the agent says meanwhile.
        if rest.has(&format!("start {TWO}")) && w.agent_notes().iter().any(|note| note.ends_with("; 1 run waits for an answer")) {
            rest.release(TWO);
        }
        w.closed(2).is_some()
    });
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}"), format!("start {TWO}"), format!("end {TWO}")], "the next plan ran while the first run rested");
    // The first run is not closed, not finished: its question stays open and its entry says so.
    assert!(world.closed(1).is_none());
    let asked = asked_of(&world, 1).expect("the entry keeps the question");
    assert_eq!((asked.title.as_str(), asked.options.as_slice()), (QUESTION, ["keep going".to_string(), "stop".to_string()].as_slice()));
    assert_eq!(world.status_of(rest_question(&world, 1)), "pending", "the question is open in Nanika");
    let pause = pause_of(&world, 1).unwrap();
    assert!(pause.paused && pause.reported && pause.said, "a run at rest is a paused run that is never reported to Nanika as paused: {pause:?}");
    assert_eq!(pause.run, "run_r1");
    // The question was put without waiting, in the run's thread and channel, naming the run.
    let calls = question_calls(&world);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(!calls[0].iter().any(|arg| arg == "--wait"), "no waiting: {:?}", calls[0]);
    assert_eq!(arg_after(&calls[0], "--thread").as_deref(), Some("msg_t1"));
    assert_eq!(arg_after(&calls[0], "--channel").as_deref(), Some("chan_1"));
    assert_eq!(arg_after(&calls[0], "--run").as_deref(), Some("run_r1"));
    // The thread says "Waiting for an answer" once, and says nothing of a pause for the hold.
    assert_eq!(lines_with(&world, "msg_t1", "Waiting for an answer: Phase build has reached the budget"), 1);
    assert_eq!(lines_with(&world, "msg_t1", "Paused: managed work is held"), 0);
    assert!(world.calls_of("run").iter().all(|call| call.get(1).map(String::as_str) != Some("pause")), "nika run pause is the hold's");
}

#[test]
fn nothing_in_motion_and_a_run_at_rest_the_agent_is_blocked_on_a_question_with_its_title() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        w.calls_of("state").iter().any(|call| call.get(1).map(String::as_str) == Some("blocked") && arg_after(call, "--note").as_deref() == Some("waiting for an answer: Phase build has reached the budget") && arg_after(call, "--reason").as_deref() == Some("question"))
            && rest.has(&format!("rest {ONE}"))
            && w.carry(1).is_some()
    });
    // Nothing else was started, and the question is still the only one.
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}")]);
    assert_eq!(question_calls(&world).len(), 1);
}

#[test]
fn the_question_of_a_run_at_rest_is_read_on_every_turn_without_asking_again_or_saying_anything_again() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        if !rests_on_a_question(w) {
            return false;
        }
        // Counted in turns: the question is read (`approvals --id`) at least once a turn while it is open.
        let reads = w.calls_of("approvals").iter().filter(|call| call.get(1).map(String::as_str) == Some("--id") && call.get(2).map(String::as_str) == Some("apr_2")).count();
        reads >= 8
    });
    assert_eq!(question_calls(&world).len(), 1, "one question, however many turns it waits");
    assert_eq!(lines_with(&world, "msg_t1", "Waiting for an answer"), 1);
    assert_eq!(rest.count(&format!("start {ONE}")), 1);
    assert!(world.closed(1).is_none());
}

#[test]
fn an_answer_carries_the_run_on_in_its_turn_and_the_engine_is_given_it_with_no_second_question_and_no_second_waiting_line() {
    let world = World::new(2);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let answered = Mutex::new(false);
    let released = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        if rests_on_a_question(w) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        // He answers while the second run is in motion: the answer is taken, and the run waits for its turn.
        let mut answered = answered.lock().unwrap();
        if rest.has(&format!("start {TWO}")) && !*answered {
            *answered = true;
            w.answer(rest_question(w, 1), "keep going", "mem_joan", 300);
        }
        // Looked at once: this closure is called again and again, and after the second run was let go the first is carried on
        // (a slow turn of the loop can make the next call come after that).
        let mut released = released.lock().unwrap();
        if !*released && rest.has(&format!("start {TWO}")) && asked_of(w, 1).is_some_and(|asked| asked.answer.is_some()) && lines_with(w, "msg_t1", "This run carries on when the run that is going now has ended.") == 1 {
            *released = true;
            assert!(!rest.has(&format!("resume {ONE}")), "it carries on only when the second run has ended");
            rest.release(TWO);
        }
        w.closed(1).is_some() && w.closed(2).is_some()
    });
    assert_eq!(
        rest.trail(),
        [format!("start {ONE}"), format!("rest {ONE}"), format!("start {TWO}"), format!("end {TWO}"), format!("resume {ONE}"), format!("answered {ONE}: keep going by joan")],
        "the answer was given to the engine, by the person who gave it"
    );
    assert_eq!(world.closed(1).map(|closed| closed.0).as_deref(), Some("done"));
    assert_eq!(question_calls(&world).len(), 1, "the carried-on run asked again and nothing was put to Nanika");
    assert_eq!(rest.gated.lock().unwrap().len(), 2, "the engine's gate was asked twice (new number in the log), once at rest and once given the answer");
    assert_eq!(lines_with(&world, "msg_t1", "Waiting for an answer: Phase build has reached the budget"), 1, "no second waiting line");
    assert_eq!(lines_with(&world, "msg_t1", "Answered by joan: keep going"), 1);
    assert_eq!(lines_with(&world, "msg_t1", "This run carries on when the run that is going now has ended."), 1, "said once");
}

#[test]
fn an_answer_with_nothing_in_motion_carries_the_run_on_at_once_without_saying_it_waits() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let answered = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut answered = answered.lock().unwrap();
        if rests_on_a_question(w) && !*answered {
            *answered = true;
            w.answer(rest_question(w, 1), "keep going", "mem_joan", 300);
        }
        w.closed(1).is_some()
    });
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}"), format!("resume {ONE}"), format!("answered {ONE}: keep going by joan")]);
    assert_eq!(lines_with(&world, "msg_t1", "This run carries on when"), 0);
}

#[test]
fn an_answer_from_someone_who_may_not_answer_is_not_used_the_thread_is_told_and_it_is_asked_again() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let answered = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut answered = answered.lock().unwrap();
        if rests_on_a_question(w) && !*answered {
            *answered = true;
            w.answer(rest_question(w, 1), "keep going", "mem_ana", 300);
        }
        // Asked again: a second question, and the run is still at rest.
        question_calls(w).len() == 2 && rests_on_a_question(w) && asked_of(w, 1).is_some_and(|asked| asked.approval == "apr_3")
    });
    assert_eq!(lines_with(&world, "msg_t1", "ana answered, but only"), 1, "{:#?}", world.said_in("msg_t1"));
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}")], "the run was not carried on");
    assert!(asked_of(&world, 1).is_some_and(|asked| asked.answer.is_none()));
}

#[test]
fn a_question_taken_back_in_nika_carries_the_run_on_and_it_asks_again() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let taken_back = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut taken_back = taken_back.lock().unwrap();
        if rests_on_a_question(w) && !*taken_back {
            *taken_back = true;
            w.reply(2, "withdrawn", None, None, 300);
        }
        // The run was carried on, asked again (a new question, the old one is not given an answer) and rests again.
        rest.count(&format!("rest {ONE}")) == 2 && asked_of(w, 1).is_some_and(|asked| asked.approval == "apr_3")
    });
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}"), format!("resume {ONE}"), format!("rest {ONE}")]);
    assert_eq!(question_calls(&world).len(), 2);
}

#[test]
fn the_limit_makes_the_run_that_asks_next_wait_in_place_and_zero_turns_the_whole_of_it_off() {
    // At the limit: the second run asks while the first rests, and waits in place (`nika ask --wait`).
    let world = World::new(2);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    rest.asks(TWO);
    let mut config = config_for(&world, &rest);
    config.rests_ahead = 1;
    live_rest(&world, &config, &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        if rests_on_a_question(w) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        question_calls(w).len() == 2 && rest.trail().iter().any(|line| line.starts_with(&format!("not answered {TWO}")))
    });
    let calls = question_calls(&world);
    assert!(!calls[0].iter().any(|arg| arg == "--wait"), "the first rested: {:?}", calls[0]);
    assert!(calls[1].iter().any(|arg| arg == "--wait"), "the fourth (here the second) waits in place: {:?}", calls[1]);
    assert_eq!(rest.count(&format!("rest {TWO}")), 0, "it did not rest");
    assert!(asked_of(&world, 2).is_none(), "and its entry has no question");

    // `rests_ahead` 0 is today's behaviour: the gate is the Nanika link, which waits.
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let mut config = config_for(&world, &rest);
    config.rests_ahead = 0;
    live_rest(&world, &config, &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        rest.trail().iter().any(|line| line.starts_with(&format!("not answered {ONE}")))
    });
    assert!(question_calls(&world)[0].iter().any(|arg| arg == "--wait"));
    assert!(!rest.trail().iter().any(|line| line.starts_with("rest ")));
    assert!(pause_of(&world, 1).is_none());
}

#[test]
fn a_stop_for_a_run_at_rest_on_a_question_ends_it_at_once_and_takes_its_question_back() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let stopped = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut stopped = stopped.lock().unwrap();
        if rests_on_a_question(w) && !*stopped {
            *stopped = true;
            let hold = serde_json::json!({ "seq": 1, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
            let stop = serde_json::json!({ "run_id": "run_r1", "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 7 });
            w.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
        }
        w.closed(1).is_some()
    });
    assert_eq!(world.closed(1).map(|closed| closed.0).as_deref(), Some("cancelled"));
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}"), format!("resume {ONE}"), format!("cancelled {ONE}")], "no worker and no question after the stop");
    assert_eq!(rest.gated.lock().unwrap().len(), 1, "the carried-on run asked nothing");
    assert_eq!(world.status_of(2), "withdrawn", "the question was taken back");
}

#[test]
fn an_answer_under_a_hold_is_kept_and_the_run_carries_on_after_the_release_with_no_second_question() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    world.hold(false, 1);
    let step = Mutex::new(0u8);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        if *step == 0 && rests_on_a_question(w) {
            // The hold goes on, then he answers.
            *step = 1;
            w.hold(true, 2);
            std::thread::sleep(Duration::from_millis(100));
            w.answer(rest_question(w, 1), "keep going", "mem_joan", 300);
        }
        if *step == 1 && asked_of(w, 1).is_some_and(|asked| asked.answer.is_some() && asked.said_held) {
            assert!(!rest.has(&format!("resume {ONE}")), "held: it does not carry on");
            *step = 2;
            w.hold(false, 3);
        }
        w.closed(1).is_some()
    });
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}"), format!("resume {ONE}"), format!("answered {ONE}: keep going by joan")]);
    assert_eq!(question_calls(&world).len(), 1, "no second question");
    assert_eq!(lines_with(&world, "msg_t1", "Managed work is held, so this run carries on after the release."), 1, "said once");
    assert_eq!(lines_with(&world, "msg_t1", "Paused: managed work is held"), 0, "the hold does not pause a run at rest");
}

/// What a loop that went down leaves for `task_n`: its run at rest on a question that is pending (or answered).
fn seed_rest(world: &World, n: usize, run: &str, question: u32, answer: Option<RestAnswer>) {
    world.set_task_state(n, "working");
    let id = format!("apr_{question}");
    world.set(&format!("q-{question}.json"), &format!(r#"{{"id":"{id}","status":"pending","title":"{QUESTION}","thread_root":"msg_t{n}","answer":null,"answered_by":null}}"#));
    let asked = RunAsk { approval: id, put: true, title: QUESTION.to_string(), detail: String::new(), options: vec!["keep going".into(), "stop".into()], answer, ..RunAsk::default() };
    world
        .state()
        .update(&format!("task_{n}"), |entry| {
            entry.run = Some(run.to_string());
            entry.carry = Some(Carry { goal: format!("Do {n}"), repo: Some(world.repo.clone()), plan: Some(World::saved_plan(n, true)), approved: true, approved_at: 5, plan_no: 1, ..Carry::default() });
            entry.pause = Some(Pause { run: run.to_string(), paused: true, reported: true, said: true, asked: Some(asked), ..Pause::default() });
        })
        .unwrap();
}

#[test]
fn after_a_restart_a_run_at_rest_is_not_asked_again_nor_carried_on_before_its_answer_and_one_that_was_answered_goes_on() {
    let world = World::new(2);
    // Task 1 rests on question 1 (pending). Task 2 rested on question 2, was answered, and was not carried on yet.
    seed_rest(&world, 1, "run_x", 1, None);
    seed_rest(&world, 2, "run_y", 2, Some(RestAnswer { answer: "keep going".into(), by: "joan".into(), at: 50 }));
    world.hold(false, 1);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    rest.remember("run_y", TWO);
    rest.asks(ONE);
    rest.asks(TWO);
    let answered = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        // The answered one goes on first and ends; the other is still not carried on.
        if w.closed(2).is_some() {
            let mut answered = answered.lock().unwrap();
            if !*answered {
                assert!(!rest.has(&format!("resume {ONE}")), "not carried on before its answer: {:?}", rest.trail());
                *answered = true;
                w.answer(1, "keep going", "mem_joan", 300);
            }
        }
        w.closed(1).is_some() && w.closed(2).is_some()
    });
    assert_eq!(rest.trail(), [format!("resume {TWO}"), format!("answered {TWO}: keep going by joan"), format!("resume {ONE}"), format!("answered {ONE}: keep going by joan")]);
    assert!(world.calls_of("ask").is_empty(), "nothing was asked: not the ones that rested, not the plans: {:?}", world.calls_of("ask"));
    assert_eq!(planner.goals().len(), 0, "and nothing was planned again");
}

#[test]
fn the_note_while_a_run_goes_says_what_waits_for_an_answer_what_is_next_and_how_many_runs_wait() {
    let world = World::new(4);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        if rests_on_a_question(w) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        // Run 2 is in motion: task 3's plan stays unanswered, task 4's is approved and waits its turn.
        if rest.has(&format!("start {TWO}")) && open_question(w, 4).is_some() {
            say_run(w, 4, &done, 400);
        }
        w.agent_notes().iter().any(|note| note == "starting mission for Do 2; 1 plan waits for an answer; 1 plan is next; 1 run waits for an answer")
    });
}

#[test]
fn a_run_given_its_answer_hears_no_second_waiting_line_even_when_the_loop_restarted_in_between() {
    // The answer was stored before the restart; the run is carried on at the start and asks again: it is given the answer.
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, Some(RestAnswer { answer: "keep going".into(), by: "joan".into(), at: 50 }));
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| w.closed(1).is_some());
    assert_eq!(rest.trail(), [format!("resume {ONE}"), format!("answered {ONE}: keep going by joan")]);
    assert_eq!(lines_with(&world, "msg_t1", "Waiting for an answer"), 0, "the thread already says it for this question");
    assert_eq!(lines_with(&world, "msg_t1", "Answered by joan: keep going"), 1);
}
