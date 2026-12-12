//! The run goes on beside the loop. Same fake `nika` and planner as the parent; the runner here can be
//! held in motion for as long as a test wants (it ends when its mission is released, or when it is asked to
//! stop), it can be given its id (`run_as`), and it keeps a trail of what it did, so that a test can say what
//! was in motion while something else was done, and in what order the runs began and ended.

use super::*;
use crate::deliver::Choice;
use crate::state::{Pause, PendingDelivery};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};

/// What the runner does and what a test wants to know of it.
#[derive(Default)]
pub(super) struct Shared {
    counter: AtomicU32,
    /// "start <title>", "end <title>" and "cancelled <title>", in the order they happened.
    trail: Mutex<Vec<String>>,
    /// The missions allowed to end (by title).
    released: Mutex<HashSet<String>>,
    /// The ids the runner was given by the loop (`run_as`).
    named: Mutex<Vec<String>>,
    /// How many times the runner was asked to run a mission under an id of its own.
    plain: AtomicU32,
    /// For each mission, whether the task's entry already named the run when the runner was called.
    entry_named: Mutex<Vec<(String, bool)>>,
    /// How long the runner takes to wind up once it is asked to stop.
    pub(super) wind_up: Mutex<Duration>,
    /// The state file of the loop, so that the runner can look at the entry it was called for.
    state_file: Mutex<Option<PathBuf>>,
    /// When set, the runner gives out no id and reports no event: a run the loop cannot name, in motion and silent.
    pub(super) anonymous: std::sync::atomic::AtomicBool,
    /// When set, the runner reports a workspace that starts from this commit right after the start of its run.
    pub(super) workspace_base: Mutex<Option<String>>,
    /// The runner reports a question of its own right after the start of its run (`HumanAsked`).
    pub(super) asks_a_question: std::sync::atomic::AtomicBool,
}

impl Shared {
    pub(super) fn release(&self, title: &str) {
        self.released.lock().unwrap().insert(title.to_string());
    }
    pub(super) fn trail(&self) -> Vec<String> {
        self.trail.lock().unwrap().clone()
    }
    fn mark(&self, line: String) {
        self.trail.lock().unwrap().push(line);
    }
    pub(super) fn started(&self) -> Vec<String> {
        self.trail().iter().filter_map(|line| line.strip_prefix("start ").map(str::to_string)).collect()
    }
    pub(super) fn has(&self, line: &str) -> bool {
        self.trail().iter().any(|seen| seen == line)
    }
}

struct Beside {
    shared: Arc<Shared>,
    reporter: Arc<dyn Reporter>,
    dir: PathBuf,
}

impl Beside {
    fn go(&self, spec: &MissionSpec, run: &RunId, cancel: &CancelToken) -> Outcome<RunSummary> {
        let title = spec.title.clone();
        // Is the run named in the task's entry by now? (Before any event of the run was reported.)
        let named = self
            .shared
            .state_file
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|path| StateFile::open(path).ok())
            .and_then(|state| state.all().ok())
            .is_some_and(|all| all.iter().any(|(_, entry)| entry.run.as_deref() == Some(run.as_str())));
        self.shared.entry_named.lock().unwrap().push((title.clone(), named));
        self.shared.mark(format!("start {title}"));
        if !self.shared.anonymous.load(Ordering::SeqCst) {
            self.reporter.on_event(&Event {
                seq: 1,
                at_ms: 1,
                run: run.clone(),
                phase: None,
                attempt: None,
                kind: EventKind::RunStarted { title: title.clone(), repo: None, phases: vec![], spec: spec.clone(), effort_recorded: false },
            });
        }
        if let Some(base) = self.shared.workspace_base.lock().unwrap().clone() {
            self.reporter.on_event(&Event {
                seq: 3,
                at_ms: 3,
                run: run.clone(),
                phase: None,
                attempt: None,
                kind: EventKind::WorkspaceReady { path: "/wt/run".into(), branch: "nk/run".into(), base_commit: base },
            });
        }
        if self.shared.asks_a_question.load(Ordering::SeqCst) {
            let ask = nk_core::HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: String::new(), options: vec!["try again".into(), "stop".into()] };
            self.reporter.on_event(&Event { seq: 2, at_ms: 2, run: run.clone(), phase: None, attempt: None, kind: EventKind::HumanAsked { ask } });
        }
        let log_path = self.dir.join(format!("{run}.jsonl"));
        std::fs::write(&log_path, "").unwrap();
        loop {
            if self.shared.released.lock().unwrap().contains(&title) {
                self.shared.mark(format!("end {title}"));
                return Ok(RunSummary { run: run.clone(), outcome: RunOutcome::Accepted, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path });
            }
            if cancel.is_cancelled() {
                std::thread::sleep(*self.shared.wind_up.lock().unwrap());
                self.shared.mark(format!("cancelled {title}"));
                return Ok(RunSummary { run: run.clone(), outcome: RunOutcome::Cancelled, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl MissionRunner for Beside {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        self.shared.plain.fetch_add(1, Ordering::SeqCst);
        let run = self.new_run_id().unwrap_or_else(|| RunId::from("run_b0"));
        self.go(spec, &run, cancel)
    }

    fn run_as(&self, spec: &MissionSpec, run: &RunId, cancel: &CancelToken) -> Outcome<RunSummary> {
        self.shared.named.lock().unwrap().push(run.to_string());
        self.go(spec, run, cancel)
    }

    fn new_run_id(&self) -> Option<RunId> {
        if self.shared.anonymous.load(Ordering::SeqCst) {
            return None;
        }
        Some(RunId::from(format!("run_b{}", self.shared.counter.fetch_add(1, Ordering::SeqCst) + 1).as_str()))
    }
}

/// The runner of `live_beside`, for a test that drives `serve` itself.
pub(super) fn runner(shared: &Arc<Shared>, reporter: Arc<dyn Reporter>, dir: &std::path::Path) -> impl MissionRunner + use<> {
    Beside { shared: Arc::clone(shared), reporter, dir: dir.to_path_buf() }
}

/// Like `live`, with the runner above. A test that never gets where it says is ended after 12 seconds.
pub(super) fn live_beside(world: &World, config: &ServeConfig, planner: &Planner, shared: &Arc<Shared>, until: impl Fn(&World) -> bool) -> Vec<String> {
    *shared.state_file.lock().unwrap() = Some(config.state_file.clone());
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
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
                &|reporter, _gate| Ok(Arc::new(Beside { shared: Arc::clone(shared), reporter, dir: world.dir.path().to_path_buf() }) as Arc<dyn MissionRunner>),
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        let started = Instant::now();
        while !until(world) {
            if started.elapsed() > crate::fakenika::LONG {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point within two minutes.\ntrail: {:#?}\ncalls: {:#?}\nlog: {:#?}", shared.trail(), world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap()
    });
    assert_eq!(result, Ok(()));
    log.into_inner().unwrap()
}

/// Answers `run` to the plan question of `task` once, when it is open. True once it was answered.
pub(super) fn say_run(world: &World, task: usize, done: &Mutex<HashSet<usize>>, at: u64) -> bool {
    let mut done = done.lock().unwrap();
    if done.contains(&task) {
        return true;
    }
    let Some(id) = open_question(world, task) else { return false };
    let Ok(n) = id.trim_start_matches("apr_").parse::<u32>() else { return false };
    world.answer(n, "run", "mem_joan", at);
    done.insert(task);
    true
}

pub(super) const ONE: &str = "mission for Do 1";
pub(super) const TWO: &str = "mission for Do 2";

// ------------------------------------------------------------------------------------------ the tests

#[test]
fn while_a_run_is_in_motion_a_second_request_is_planned_and_asked_about() {
    let world = World::new(2);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        // The second request is asked about while the first run has started and has not ended.
        w.asks().len() == 2 && shared.has(&format!("start {ONE}"))
    });
    assert_eq!(planner.goals(), ["Do 1", "Do 2"]);
    assert_eq!(world.asks(), ["msg_t1", "msg_t2"]);
    assert_eq!(shared.started(), [ONE], "only the first run began");
    assert!(!shared.has(&format!("end {ONE}")), "and it had not ended when the second was asked about");
    assert!(world.closed(1).is_none() && world.closed(2).is_none());
    assert_eq!(world.plan_posts("msg_t2"), 1, "its plan was said in its own thread");
}

#[test]
fn a_run_to_the_second_plan_is_taken_during_the_first_run_and_it_starts_only_when_the_first_has_ended() {
    let world = World::new(2);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let released = Mutex::new(false);
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        if shared.has(&format!("start {ONE}")) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        // The answer to the second plan is taken (written down as approved) while the first run goes on.
        let taken = w.carry(2).is_some_and(|carry| carry.approved);
        let mut released = released.lock().unwrap();
        if taken && !*released {
            assert_eq!(shared.started(), [ONE], "the second plan waits for its turn");
            assert!(!shared.has(&format!("end {ONE}")));
            *released = true;
            shared.release(ONE);
        }
        if *released && shared.has(&format!("start {TWO}")) {
            shared.release(TWO);
        }
        w.closed(1).is_some() && w.closed(2).is_some()
    });
    assert_eq!(shared.trail(), [format!("start {ONE}"), format!("end {ONE}"), format!("start {TWO}"), format!("end {TWO}")], "one run at a time, in the order of the yes");
    assert_eq!(shared.named.lock().unwrap().len(), 2, "each run was given its id by the loop");
}

#[test]
fn a_delivery_answer_for_an_earlier_run_is_carried_out_during_a_run() {
    let world = World::new(2);
    // Task 2 finished a run earlier and waits for an answer to "Deliver this change?".
    world.set_task_state(2, "blocked");
    world
        .state()
        .update("task_2", |entry| {
            entry.delivery = Some(PendingDelivery {
                approval: "apr_d1".into(),
                run: "run_old".into(),
                log: world.dir.path().join("none.jsonl"),
                branch: "nk/run_old".into(),
                summary: "Run accepted.".into(),
                offer: "How?".into(),
                offered: vec![Choice::Leave],
                asked_at_ms: nk_core::now_ms(),
                auto: false,
            });
        })
        .unwrap();
    world.set("q-d1.json", r#"{"id":"apr_d1","status":"pending","title":"Deliver this change?","thread_root":"msg_t2","answer":null,"answered_by":null}"#);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let answered = Mutex::new(false);
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut answered = answered.lock().unwrap();
        if !*answered && shared.has(&format!("start {ONE}")) {
            *answered = true;
            w.set("q-d1.json", r#"{"id":"apr_d1","status":"answered","title":"Deliver this change?","thread_root":"msg_t2","answer":"leave it","answered_by":"mem_joan"}"#);
        }
        w.closed(2).is_some()
    });
    assert_eq!(world.closed(2).map(|closed| closed.0).as_deref(), Some("done"), "the delivery was settled and the task closed");
    assert!(!shared.has(&format!("end {ONE}")), "while the first run was still in motion");
}

#[test]
fn a_stop_for_a_paused_run_is_seen_during_another_run() {
    let world = World::new(2);
    // Task 2's run was paused by a hold earlier; a person has since pressed Stop.
    world.set_task_state(2, "working");
    world
        .state()
        .update("task_2", |entry| {
            entry.run = Some("run_p".into());
            entry.pause = Some(Pause { run: "run_p".into(), paused: true, seq: 2, changes: 1, reported: true, said: true, ..Pause::default() });
        })
        .unwrap();
    world.hold(false, 3);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let resumed: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let mut config = world.holding();
    {
        let resumed = Arc::clone(&resumed);
        let dir = world.dir.path().to_path_buf();
        config.resume = Some(Arc::new(move |run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, history: Arc<HistoryFn>, cancel: &CancelToken| {
            // The engine gives the loop the run's log once it has read it; a stopped run is cancelled then.
            history(&[]);
            resumed.lock().unwrap().push((run.to_string(), cancel.is_cancelled()));
            Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Cancelled, duration_ms: 1, cost_usd: None, attempts: 0, log_path: dir.join("no-such-log.jsonl") })
        }));
    }
    let stopped = Mutex::new(false);
    live_beside(&world, &config, &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut stopped = stopped.lock().unwrap();
        if !*stopped && shared.has(&format!("start {ONE}")) {
            *stopped = true;
            let hold = serde_json::json!({ "seq": 3, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
            let stop = serde_json::json!({ "run_id": "run_p", "task_id": "task_2", "by": "mem_joan", "by_username": "joan", "at": 7 });
            w.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
        }
        w.closed(2).is_some()
    });
    assert_eq!(world.closed(2).map(|closed| closed.0).as_deref(), Some("cancelled"), "the paused run was ended as stopped");
    assert_eq!(*resumed.lock().unwrap(), [("run_p".to_string(), true)], "with no worker: its token was already cancelled");
    assert!(!shared.has(&format!("end {ONE}")), "while the first run was still in motion");
}

/// What a loop that went down leaves for `task_n`: its plan approved and waiting for its turn to run.
pub(super) fn approved(world: &World, n: usize) {
    world.seed(n, Carry { plan: Some(World::saved_plan(n, true)), approved: true, approved_at: 5, plan_no: 1, ..Carry::default() });
}

#[test]
fn the_end_of_a_run_is_taken_within_a_fraction_of_a_second_however_long_the_poll_interval_is() {
    let world = World::new(1);
    approved(&world, 1);
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    // A long wait between looks when there is nothing to do: the end of a run ends the wait at once.
    let mut config = world.carrying();
    config.poll_interval = Duration::from_secs(30);
    let released: Mutex<Option<Instant>> = Mutex::new(None);
    let taken_in: Mutex<Option<Duration>> = Mutex::new(None);
    live_beside(&world, &config, &planner, &shared, |w| {
        let mut released = released.lock().unwrap();
        if released.is_none() && shared.has(&format!("start {ONE}")) {
            std::thread::sleep(Duration::from_millis(500));
            *released = Some(Instant::now());
            shared.release(ONE);
        }
        if let Some(at) = *released
            && w.closed(1).is_some()
        {
            *taken_in.lock().unwrap() = Some(at.elapsed());
            return true;
        }
        false
    });
    let taken_in = taken_in.lock().unwrap().unwrap();
    assert!(taken_in < Duration::from_millis(900), "the end of the run was taken after {taken_in:?}");
}

#[test]
fn while_a_run_is_in_motion_the_loop_turns_at_its_usual_rate_not_once_a_second() {
    let world = World::new(1);
    approved(&world, 1);
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    let mut config = world.carrying();
    config.poll_interval = Duration::from_secs(3);
    // How many times the loop looked at its tasks when the run began, and how long ago that was.
    let began: Mutex<Option<(Instant, usize)>> = Mutex::new(None);
    let looks_during: Mutex<Option<usize>> = Mutex::new(None);
    live_beside(&world, &config, &planner, &shared, |w| {
        let mut began = began.lock().unwrap();
        if began.is_none() && shared.has(&format!("start {ONE}")) {
            *began = Some((Instant::now(), w.calls_of("tasks").len()));
        }
        if let Some((at, before)) = *began
            && looks_during.lock().unwrap().is_none()
            && at.elapsed() > Duration::from_secs(9)
        {
            *looks_during.lock().unwrap() = Some(w.calls_of("tasks").len() - before);
            shared.release(ONE);
        }
        w.closed(1).is_some()
    });
    // Nine seconds at three seconds a turn: about three looks. One a second would be nine.
    let looks = looks_during.lock().unwrap().unwrap();
    assert!(looks <= 5, "the loop looked at its tasks {looks} times in nine seconds of a run");
}

#[test]
fn the_run_is_named_in_the_tasks_entry_before_the_engine_is_called() {
    let world = World::new(1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        if shared.has(&format!("start {ONE}")) {
            shared.release(ONE);
        }
        w.closed(1).is_some()
    });
    assert_eq!(*shared.entry_named.lock().unwrap(), [(ONE.to_string(), true)], "the entry had the run's id when the runner began");
    assert_eq!(shared.named.lock().unwrap().len(), 1, "the loop gave the id");
    assert_eq!(shared.plain.load(Ordering::SeqCst), 0, "the runner was never left to make its own");
}

/// What a loop that went down just after naming a run leaves for `task_1`: the plan approved, and the run named.
fn named_but_not_started(world: &World) {
    world.seed(1, Carry { plan: Some(World::saved_plan(1, true)), approved: true, approved_at: 5, plan_no: 1, ..Carry::default() });
    world.state().update("task_1", |entry| entry.run = Some("run_named1".into())).unwrap();
}

#[test]
fn an_entry_that_names_a_run_with_no_log_starts_it_under_that_id_once() {
    let world = World::new(1);
    named_but_not_started(&world);
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    let resumed = Arc::new(AtomicU32::new(0));
    let mut config = world.carrying();
    config.run_logged = Some(Arc::new(|_run: &str| false));
    {
        let resumed = Arc::clone(&resumed);
        config.resume = Some(Arc::new(move |_: &str, _: Arc<dyn Reporter>, _: Arc<dyn HumanGate>, _: Arc<HistoryFn>, _: &CancelToken| {
            resumed.fetch_add(1, Ordering::SeqCst);
            Err(Fault::invalid("there is no log to carry on"))
        }));
    }
    live_beside(&world, &config, &planner, &shared, |w| {
        if shared.has(&format!("start {ONE}")) {
            shared.release(ONE);
        }
        w.closed(1).is_some()
    });
    assert_eq!(*shared.named.lock().unwrap(), ["run_named1"], "started once, under the id it was given");
    assert_eq!(shared.plain.load(Ordering::SeqCst), 0);
    assert_eq!(resumed.load(Ordering::SeqCst), 0, "nothing was carried on: there was no log");
    assert!(planner.goals().is_empty(), "and no new plan was made");
    assert!(world.asks().is_empty(), "or asked about");
}

#[test]
fn an_entry_that_names_a_run_with_a_log_is_carried_on_and_nothing_is_started_again() {
    let world = World::new(1);
    named_but_not_started(&world);
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    let resumed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut config = world.carrying();
    config.run_logged = Some(Arc::new(|_run: &str| true));
    {
        let resumed = Arc::clone(&resumed);
        let dir = world.dir.path().to_path_buf();
        config.resume = Some(Arc::new(move |run: &str, _: Arc<dyn Reporter>, _: Arc<dyn HumanGate>, _: Arc<HistoryFn>, _: &CancelToken| {
            resumed.lock().unwrap().push(run.to_string());
            Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Accepted, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path: dir.join("log.jsonl") })
        }));
    }
    live_beside(&world, &config, &planner, &shared, |w| w.closed(1).is_some());
    assert_eq!(*resumed.lock().unwrap(), ["run_named1"], "carried on once");
    assert!(shared.trail().is_empty(), "no second run was started: {:?}", shared.trail());
    assert!(shared.named.lock().unwrap().is_empty() && shared.plain.load(Ordering::SeqCst) == 0);
}

#[test]
fn stopping_the_loop_waits_for_the_runs_thread_and_the_run_is_left_to_be_carried_on() {
    let world = World::new(2);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    // The run takes a moment to wind up once it is asked to stop.
    *shared.wind_up.lock().unwrap() = Duration::from_millis(400);
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        // The loop is stopped (by `live_beside`) while the run is in motion and the second plan has been asked about.
        w.asks().len() == 2 && shared.has(&format!("start {ONE}"))
    });
    // `serve` has returned: the run's thread had ended before it did, and its end was taken, not lost.
    assert!(shared.has(&format!("cancelled {ONE}")), "the run was asked to stop and ended before the loop left: {:?}", shared.trail());
    assert!(world.closed(1).is_none(), "a loop that carries tasks over a restart leaves the run as it is");
    assert!(world.entry(1).is_some_and(|entry| entry.run.is_some()), "and its entry still names the run");
}

#[test]
fn the_note_on_the_agent_carries_the_runs_words_and_after_them_how_many_plans_wait() {
    let world = World::new(3);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        w.asks().len() == 3 && w.agent_notes().iter().any(|note| note.ends_with("; 2 plans wait for an answer"))
    });
    let notes = world.agent_notes();
    let after_start: Vec<&String> = notes.iter().skip_while(|note| !note.starts_with("starting")).collect();
    assert!(after_start.iter().any(|note| **note == format!("starting {ONE}; 2 plans wait for an answer")), "{notes:#?}");
    // While the run is in motion the state is the run's: the loop does not say it is idle or blocked.
    assert!(after_start.iter().all(|note| *note != "waiting for tasks" && **note != "2 plans wait for an answer"), "{notes:#?}");
    let states = world.calls_of("state");
    assert!(states.iter().all(|call| call.get(3).is_none_or(|note| !note.ends_with("plans wait for an answer") || call.get(1).map(String::as_str) == Some("working"))), "the state stayed the run's: {states:#?}");
}

/// Runs `serve` on a thread of its own, with a planner that panics on its `panic_on`th call (1 is the first), and
/// says whether `serve` ended (by unwinding) within ten seconds.
fn serve_that_panics(world: &Arc<World>, shared: &Arc<Shared>, panic_on: u32, until_started: bool) -> Option<bool> {
    let (config, world_dir, shared) = (world.carrying(), world.dir.path().to_path_buf(), Arc::clone(shared));
    *shared.state_file.lock().unwrap() = Some(config.state_file.clone());
    let (done, outcome) = std::sync::mpsc::channel();
    let calls = Arc::new(AtomicU32::new(0));
    let runner_shared = Arc::clone(&shared);
    std::thread::spawn(move || {
        let planner = Planner::default();
        let cancel = CancelToken::new();
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            serve(
                &config,
                &|ask, _cancel| {
                    if calls.fetch_add(1, Ordering::SeqCst) + 1 == panic_on {
                        panic!("the planner fell over (this is the test)");
                    }
                    planner.plan(ask)
                },
                &|reporter, _gate| Ok(Arc::new(Beside { shared: Arc::clone(&runner_shared), reporter, dir: world_dir.clone() }) as Arc<dyn MissionRunner>),
                &|_line| {},
                &cancel,
            )
        }));
        let _ = done.send(ended.is_err());
    });
    let started = Instant::now();
    let mut answered = HashSet::new();
    let answers = Mutex::new(HashSet::new());
    while started.elapsed() < crate::fakenika::LONG {
        if until_started {
            // Answer the first plan `run`, so that its run is in motion when the second request is planned.
            say_run(world, 1, &answers, 100);
            answered.insert(1);
        }
        if let Ok(unwound) = outcome.recv_timeout(Duration::from_millis(50)) {
            return Some(unwound);
        }
    }
    // Let a hung loop's run go, so that the test does not leave it spinning.
    shared.release(ONE);
    None
}

#[test]
fn a_loop_whose_turn_panics_returns_by_unwinding_and_does_not_hang_the_program() {
    let world = Arc::new(World::new(1));
    let shared = Arc::new(Shared::default());
    assert_eq!(serve_that_panics(&world, &shared, 1, false), Some(true), "serve must unwind within ten seconds, not wait for ever for its run's thread");
}

#[test]
fn a_loop_whose_turn_panics_with_a_run_in_motion_asks_the_run_to_stop_and_returns_by_unwinding() {
    let world = Arc::new(World::new(2));
    let shared = Arc::new(Shared::default());
    // The first plan is made and answered; its run is in motion when the second request's planner panics.
    assert_eq!(serve_that_panics(&world, &shared, 2, true), Some(true), "{:?}", shared.trail());
    assert!(shared.has(&format!("cancelled {ONE}")), "the run in motion was asked to stop, as on Ctrl-C: {:?}", shared.trail());
}

fn taken_lines(world: &World, thread: &str) -> Vec<String> {
    world.said_in(thread).into_iter().filter(|line| line.starts_with("Taken.")).collect()
}

#[test]
fn a_yes_that_has_to_wait_for_the_run_in_motion_says_so_once_in_its_thread_before_its_run_starts() {
    let world = World::new(2);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let released = Mutex::new(false);
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        if shared.has(&format!("start {ONE}")) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        let mut released = released.lock().unwrap();
        // Let the first run go only after the yes was taken and said, with a few turns of the loop in between.
        if !*released && w.carry(2).is_some_and(|carry| carry.approved) && !taken_lines(w, "msg_t2").is_empty() {
            std::thread::sleep(Duration::from_millis(300));
            *released = true;
            shared.release(ONE);
        }
        if *released && shared.has(&format!("start {TWO}")) {
            shared.release(TWO);
        }
        w.closed(1).is_some() && w.closed(2).is_some()
    });
    let said = world.said_in("msg_t2");
    assert_eq!(taken_lines(&world, "msg_t2"), ["Taken. This runs next, when the run that is going now has ended."], "{said:#?}");
    let at = |prefix: &str| said.iter().position(|line| line.starts_with(prefix));
    assert!(at("Taken.") < at("Run started"), "it is said before its run starts: {said:#?}");
    let ids: Vec<String> = world.calls_of("send").iter().filter(|c| arg_after(c, "--thread").as_deref() == Some("msg_t2")).filter_map(|c| arg_after(c, "--client-id")).collect();
    assert!(ids.iter().any(|id| id == "next-task_2-1"), "it goes with an identity of its own, so it can never be twice: {ids:?}");
}

#[test]
fn with_other_approved_plans_before_it_the_line_says_how_many() {
    let world = World::new(3);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        if shared.has(&format!("start {ONE}")) {
            if open_question(w, 2).is_some() {
                say_run(w, 2, &done, 200);
            }
            if open_question(w, 3).is_some() && w.carry(2).is_some_and(|carry| carry.approved) {
                say_run(w, 3, &done, 300);
            }
        }
        !taken_lines(w, "msg_t3").is_empty() && !taken_lines(w, "msg_t2").is_empty()
    });
    assert_eq!(taken_lines(&world, "msg_t2"), ["Taken. This runs next, when the run that is going now has ended."]);
    assert_eq!(taken_lines(&world, "msg_t3"), ["Taken. This runs after the run that is going now and 1 approved plan before it."]);
}

#[test]
fn a_yes_that_starts_at_once_says_nothing_of_waiting() {
    let world = World::new(1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        if shared.has(&format!("start {ONE}")) {
            shared.release(ONE);
        }
        w.closed(1).is_some()
    });
    assert!(taken_lines(&world, "msg_t1").is_empty(), "{:#?}", world.said_in("msg_t1"));
}

#[test]
fn a_named_run_that_never_began_goes_the_way_of_any_restarted_approved_plan_and_says_the_start_moved_once() {
    let world = World::new(1);
    // The plan said its run starts from `aaa1111`; the loop died after naming the run, before the engine began.
    world.seed(1, Carry { plan: Some(World::saved_plan(1, true)), approved: true, approved_at: 5, plan_no: 1, plan_start: Some("aaa1111".into()), ..Carry::default() });
    world.state().update("task_1", |entry| entry.run = Some("run_named1".into())).unwrap();
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    // The start has moved since: the workspace is made from another commit.
    *shared.workspace_base.lock().unwrap() = Some("bbb2222".into());
    let mut config = world.carrying();
    config.places = true;
    config.run_logged = Some(Arc::new(|_run: &str| false));
    live_beside(&world, &config, &planner, &shared, |w| {
        if shared.has(&format!("start {ONE}")) {
            shared.release(ONE);
        }
        w.closed(1).is_some()
    });
    let said = world.said_in("msg_t1");
    // The run reports no event after its workspace, so the correction rides in the closing message (as for any
    // run whose start moved and that has no later event to say it): said once, with the commit it started from.
    let moved: Vec<&String> = said.iter().filter(|line| line.contains("The start moved since the plan")).collect();
    assert_eq!(moved.len(), 1, "the correction is said, once: {said:#?}");
    assert!(moved[0].contains("bbb2222"), "{moved:?}");
}

#[test]
fn with_the_hold_on_the_yes_does_not_say_it_runs_next_it_says_it_waits_for_the_release_once() {
    let world = World::new(2);
    world.hold(false, 1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let step = Mutex::new(0u8);
    live_beside(&world, &world.holding(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        match *step {
            // Run 1 is in motion and plan 2 is asked about: the hold goes on, and then the yes to plan 2 is given.
            0 if shared.has(&format!("start {ONE}")) && open_question(w, 2).is_some() => {
                w.hold(true, 2);
                std::thread::sleep(Duration::from_millis(200));
                say_run(w, 2, &done, 200);
                *step = 1;
            }
            1 if !taken_lines(w, "msg_t2").is_empty() => {
                // Run 1 ends and the hold goes: plan 2 runs. Its thread never hears it "runs next".
                shared.release(ONE);
                *step = 2;
            }
            2 if shared.has(&format!("end {ONE}")) => {
                w.hold(false, 3);
                *step = 3;
            }
            3 if shared.has(&format!("start {TWO}")) => {
                shared.release(TWO);
                *step = 4;
            }
            _ => {}
        }
        w.closed(2).is_some()
    });
    assert_eq!(taken_lines(&world, "msg_t2"), ["Taken. Managed work is held, so this waits for the release."], "{:#?}", world.said_in("msg_t2"));
}
