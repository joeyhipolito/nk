//! A restarted loop carries on. Each test plays one or two "lives" of the loop against the
//! same fake `nika` folder and the same state file: the first life is stopped (or the state is
//! written by hand, as a killed process would have left it), the second starts from there.
//!
//! The fake `nika` keeps the task's state in a file and records every call. The engine is
//! simulated: a runner that goes through two phases and a resume function that goes through
//! the ones that are left, both recording which phases they ran, so a test can say that no
//! phase ran twice.
//!
//! Round 3 (item 10): the fake joined each call's record and its separator into one argument of
//! `printf`, the reader ignores a record that is not whole, and `life` cancels the loop on every
//! way out, a panic of a test's own check included.
//!
//! Round 6 (item 6), the cause of the screen tests that failed by chance: joining the record into
//! one `printf` is one write only while the record fits what the shell writes in one step. A plan
//! message (a long path and the whole mission text) does not, so the shell wrote it in two, and the
//! screen thread's `nika screen put`, called at that moment, landed between the two halves. The
//! record of the screen call was then inside the plan message's record: one call too few was seen
//! (`left: 1, right: 2`, or `left: 0, right: 1` for the old-`nika` test). The fake now takes a lock
//! (a folder made with `mkdir`, which only one process can do at a time) around the append, so a
//! record is whole whatever its size. Before the change the two screen tests failed in 10 of 48
//! runs when four copies of them ran at the same time; after it, in none of 100.

use super::*;
use crate::deliver::Choice;
use crate::state::{Carry, PendingDelivery, SavedPlan, StateFile};
use nk_core::{
    Event, EventKind, Fault, FaultKind, MissionSpec, PhaseKind, PhaseOutcome, RunOutcome, RunSummary, Usage,
};
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
# One record per call, written whole. The screen thread and the loop call `nika` at the same time,
# and a long record is written by the shell in more than one step, so the append is done holding a
# lock (a folder made with `mkdir`: only one process at a time can make it).
us=$(printf '\037'); rs=$(printf '\036'); rec=""
for a in "$@"; do rec="$rec$a$us"; done
until mkdir "$dir/.lock" 2>/dev/null; do :; done
printf '%s' "$rec$rs" >> "$dir/calls.log"
rmdir "$dir/.lock"
case "$1" in
  tasks)
    st=$(cat "$dir/task-state" 2>/dev/null || echo created)
    case "$st" in
      done|error|cancelled) echo '[]' ;;
      *) printf '['; sed "s/__STATE__/$st/" "$dir/task.json"; printf ']' ;;
    esac ;;
  members) cat "$dir/members.json" ;;
  channels) echo '[]' ;;
  task) if [ "$3" = "--state" ]; then echo "$4" > "$dir/task-state"; fi; echo '{}' ;;
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  ask)
    wait=no
    for a in "$@"; do [ "$a" = "--wait" ] && wait=yes; done
    plan=no
    case "$2" in "Run this plan?"|"Run the plan for "*) plan=yes ;; esac
    if [ "$wait" = yes ] || [ "$plan" = yes ]; then
      n=$(cat "$dir/pn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/pn"
      echo "apr_p$n" >&2
      line=$(head -n 1 "$dir/answers" 2>/dev/null)
      if [ -z "$line" ]; then
        # A question from inside a run is waited for; the plan's question is put and stays open.
        if [ "$plan" = yes ]; then echo "{\"id\":\"apr_p$n\",\"status\":\"pending\",\"answer\":null,\"answered_by\":null}"; exit 0; fi
        exec sleep 30
      fi
      tail -n +2 "$dir/answers" > "$dir/answers.rest"; mv "$dir/answers.rest" "$dir/answers"
      printf '{"id":"apr_p%s","status":"answered","answer":"%s","answered_by":"mem_joan"}\n' "$n" "$line"
    else
      echo apr_d1 >&2
      echo '{"id":"apr_d1","status":"pending","answer":null,"answered_by":null}'
    fi ;;
  approvals)
    if [ "$2" = withdraw ]; then echo '{}'
    elif [ "$2" = "--id" ] && [ -f "$dir/no-id" ]; then echo 'error: unknown flag --id' >&2; exit 2
    else cat "$dir/approvals.json" 2>/dev/null || echo '[]'; fi ;;
  screen)
    if [ -f "$dir/old-crew" ]; then echo 'crew: unknown command "screen"' >&2; exit 1; fi
    n=$(cat "$dir/sn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/sn"
    cat > "$dir/screen-$n.txt" ;;
  run) if [ "$2" = append ]; then cat >> "$dir/appended.log"; fi; echo '{}' ;;
  *) echo '{}' ;;
esac
"#;

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"},{"id":"mem_ana","username":"ana","owner_id":null}]"#;
const RUN: &str = "run_sim1";
const PLAN_TEXT: &str = "PHASE: one | OBJECTIVE: a | CHECK: true\nPHASE: two | OBJECTIVE: b | CHECK: true";

#[derive(Clone, Debug)]
struct Call {
    args: Vec<String>,
}

impl Call {
    fn verb(&self) -> &str {
        self.args.first().map_or("", String::as_str)
    }
    fn has(&self, word: &str) -> bool {
        self.args.iter().any(|a| a == word)
    }
    fn closes_task(&self) -> bool {
        self.verb() == "task" && matches!(self.args.get(3).map(String::as_str), Some("done" | "error" | "cancelled"))
    }
}

/// The scene: a fake `nika`, a repo, and the state file that outlives each life of the loop.
struct World {
    dir: TempDir,
    repo: PathBuf,
}

impl World {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, crate::fakenika::script(SCRIPT)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let world = Self { dir, repo };
        world.set("members.json", MEMBERS);
        world.set("answers", "");
        let task = serde_json::json!({
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Add the parser",
            "request": format!("Add the parser repo:{}", world.repo.display()),
            "state": "__STATE__", "created_at": 1, "updated_at": 1, "result": null
        });
        world.set("task.json", &task.to_string());
        world
    }

    fn set(&self, file: &str, contents: &str) {
        std::fs::write(self.dir.path().join(file), contents).unwrap();
    }

    fn touch(&self, file: &str) {
        self.set(file, "");
    }

    fn task_state(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("task-state")).map(|s| s.trim().to_string()).unwrap_or_else(|_| "created".into())
    }

    fn set_task_state(&self, state: &str) {
        self.set("task-state", state);
    }

    fn config(&self, sim: &Sim) -> ServeConfig {
        let mut config = ServeConfig::new(self.dir.path().join("crew"), "nk", self.dir.path().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 2;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        let sim = sim.clone();
        config.resume = Some(Arc::new(move |run: &str, reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, _history: Arc<HistoryFn>, _cancel: &CancelToken| sim.resume(run, &reporter)));
        config
    }

    fn state(&self) -> StateFile {
        StateFile::open(&self.dir.path().join("serve-state.json")).unwrap()
    }

    /// Every whole call. A record whose end has not been written yet is left out.
    fn calls(&self) -> Vec<Call> {
        let raw = crate::fakenika::raw_calls(self.dir.path());
        raw.rsplit_once('\x1e')
            .map_or("", |(whole, _)| whole)
            .split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                Call { args }
            })
            .collect()
    }

    fn sends(&self) -> Vec<String> {
        self.calls().iter().filter(|c| c.verb() == "send").filter_map(|c| c.args.get(2).cloned()).collect()
    }

    fn closings(&self) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(Call::closes_task).map(|c| c.args).collect()
    }

    fn log_file(&self) -> PathBuf {
        self.dir.path().join("events.jsonl")
    }

    /// A run log with a workspace and no change, so nothing is offered for delivery.
    fn write_log(&self) {
        let event = Event {
            seq: 2,
            at_ms: 5,
            run: RUN.into(),
            phase: None,
            attempt: None,
            kind: EventKind::WorkspaceReady { path: "/wt/run_sim1".into(), branch: "nk/run_sim1".into(), base_commit: "abc1234".into() },
        };
        std::fs::write(self.log_file(), format!("{}\n", serde_json::to_string(&event).unwrap())).unwrap();
    }

    /// What a loop killed after planning leaves: the plan made and posted, the task working.
    fn leave_plan_asked(&self, said: bool) {
        self.set_task_state("working");
        let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        let saved = SavedPlan { spec, text: PLAN_TEXT.into(), concerns: vec![], free_text: true, said };
        let carry = Carry { goal: "Add the parser".into(), repo: Some(self.repo.clone()), plan: Some(saved), ..Carry::default() };
        self.state().update("task_1", |entry| entry.carry = Some(carry)).unwrap();
    }

    /// What a loop killed mid-run leaves: the run recorded, the phase it was in, the task working.
    fn leave_run_going(&self, phase: &str) {
        self.set_task_state("working");
        let carry = Carry { goal: "Add the parser".into(), repo: Some(self.repo.clone()), phase: Some(phase.to_string()), ..Carry::default() };
        self.state()
            .update("task_1", |entry| {
                entry.run = Some(RUN.to_string());
                entry.carry = Some(carry);
            })
            .unwrap();
    }

    fn approvals(&self, rows: &[(&str, &str, &str)]) {
        let list: Vec<serde_json::Value> = rows
            .iter()
            .map(|(id, status, answer)| {
                serde_json::json!({
                    "id": id, "status": status, "title": "Run the plan for \"Add the parser\"?", "thread_root": "msg_root",
                    "answer": if answer.is_empty() { serde_json::Value::Null } else { serde_json::json!(answer) },
                    "answered_by": if answer.is_empty() { serde_json::Value::Null } else { serde_json::json!("mem_joan") }
                })
            })
            .collect();
        self.set("approvals.json", &serde_json::Value::Array(list).to_string());
    }
}

/// The simulated engine, shared by every life of the loop in one test.
#[derive(Clone)]
struct Sim {
    log: PathBuf,
    seq: Arc<AtomicU64>,
    /// Phases that passed, in order, across every life.
    passed: Arc<Mutex<Vec<String>>>,
    /// Phases each life started, in order, across every life (a phase twice means a re-run).
    executed: Arc<Mutex<Vec<String>>>,
    /// The runs the resume function was asked to carry on.
    resumed: Arc<Mutex<Vec<String>>>,
    runs: Arc<AtomicU32>,
    /// While set, the second phase waits for a cancel and the run ends without `RunFinished`,
    /// as a run stopped by `nk serve` does.
    hold_second: Arc<std::sync::atomic::AtomicBool>,
    resume_fails: Arc<Mutex<Option<String>>>,
}

impl Sim {
    fn new(world: &World) -> Self {
        world.write_log();
        Self {
            log: world.log_file(),
            seq: Arc::new(AtomicU64::new(0)),
            passed: Arc::default(),
            executed: Arc::default(),
            resumed: Arc::default(),
            runs: Arc::new(AtomicU32::new(0)),
            hold_second: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            resume_fails: Arc::default(),
        }
    }

    fn emit(&self, reporter: &Arc<dyn Reporter>, phase: Option<&str>, kind: EventKind) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        reporter.on_event(&Event { seq, at_ms: 1_000 * seq, run: RUN.into(), phase: phase.map(Into::into), attempt: None, kind });
    }

    fn phase(&self, reporter: &Arc<dyn Reporter>, name: &str) {
        self.emit(reporter, Some(name), EventKind::PhaseStarted { kind: PhaseKind::Work });
        self.executed.lock().unwrap().push(name.to_string());
        self.emit(reporter, Some(name), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        self.passed.lock().unwrap().push(name.to_string());
    }

    fn summary(&self, outcome: RunOutcome) -> RunSummary {
        RunSummary { run: RUN.into(), outcome, duration_ms: 4_000, cost_usd: Some(0.5), attempts: 2, log_path: self.log.clone() }
    }

    fn runner(&self, reporter: Arc<dyn Reporter>) -> Arc<dyn MissionRunner> {
        Arc::new(SimRunner { sim: self.clone(), reporter })
    }

    fn resume(&self, run: &str, reporter: &Arc<dyn Reporter>) -> Outcome<RunSummary> {
        self.resumed.lock().unwrap().push(run.to_string());
        if let Some(why) = self.resume_fails.lock().unwrap().clone() {
            return Err(Fault::invalid(why));
        }
        self.emit(reporter, None, EventKind::Note { level: nk_core::Level::Warn, message: "resumed after interruption".into() });
        for name in ["one", "two"] {
            if !self.passed.lock().unwrap().iter().any(|p| p == name) {
                self.phase(reporter, name);
            }
        }
        self.emit(reporter, None, EventKind::RunFinished { outcome: RunOutcome::Accepted });
        Ok(self.summary(RunOutcome::Accepted))
    }
}

struct SimRunner {
    sim: Sim,
    reporter: Arc<dyn Reporter>,
}

impl MissionRunner for SimRunner {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        let sim = &self.sim;
        sim.runs.fetch_add(1, Ordering::SeqCst);
        sim.emit(&self.reporter, None, EventKind::RunStarted { title: spec.title.clone(), repo: None, phases: vec!["one".into(), "two".into()], spec: spec.clone(), effort_recorded: false });
        sim.phase(&self.reporter, "one");
        sim.emit(&self.reporter, Some("two"), EventKind::PhaseStarted { kind: PhaseKind::Work });
        if sim.hold_second.load(Ordering::SeqCst) {
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            return Ok(sim.summary(RunOutcome::Cancelled));
        }
        sim.executed.lock().unwrap().push("two".into());
        sim.emit(&self.reporter, Some("two"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        sim.passed.lock().unwrap().push("two".into());
        sim.emit(&self.reporter, None, EventKind::RunFinished { outcome: RunOutcome::Accepted });
        Ok(sim.summary(RunOutcome::Accepted))
    }
}

/// A scripted planner that remembers how often it was asked.
struct Planner {
    plans: Mutex<VecDeque<Outcome<Plan>>>,
    asked: AtomicU32,
    /// Wait for a cancel instead of planning.
    hang: bool,
}

impl Planner {
    fn planning() -> Self {
        Self { plans: Mutex::new(VecDeque::from([Ok(plan())])), asked: AtomicU32::new(0), hang: false }
    }
    fn never() -> Self {
        Self { plans: Mutex::default(), asked: AtomicU32::new(0), hang: false }
    }
    fn hanging() -> Self {
        Self { hang: true, ..Self::never() }
    }
    fn call(&self, cancel: &CancelToken) -> Outcome<Plan> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.hang {
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            return Err(Fault::new(FaultKind::Cancelled, "planning was cancelled"));
        }
        self.plans.lock().unwrap().pop_front().unwrap_or_else(|| Err(Fault::internal("the planner was not supposed to be asked")))
    }
    fn asked(&self) -> u32 {
        self.asked.load(Ordering::SeqCst)
    }
}

fn plan() -> Plan {
    let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    Plan { spec, text: PLAN_TEXT.into(), tries: 1, usage: Usage::default(), concerns: vec![] }
}

/// What one life of the loop left behind.
struct Life {
    result: Outcome<()>,
    log: Vec<String>,
    /// How long the loop took to stop once it was told to.
    stopping: Duration,
    elapsed: Duration,
}

/// Cancels the loop when it is dropped, so it stops on every way out of the block that drives it,
/// a panic of a test's own check included. A scope waits for its threads, so a loop left running
/// would hold the test up for ever.
struct StopLoop<'a>(&'a CancelToken);

impl Drop for StopLoop<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Runs the loop until `done` says so (it is also given the world, to change files as a
/// person or Nanika would), then stops it as a signal would, and waits.
fn life(world: &World, config: &ServeConfig, planner: &Planner, sim: &Sim, done: impl Fn(&World, &[Call]) -> bool) -> Life {
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let started = Instant::now();
    let (result, stopping) = std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            serve(
                config,
                &|_ask, cancel| planner.call(cancel),
                &|reporter, _gate| Ok(sim.runner(reporter)),
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        while !done(world, &world.calls()) {
            if started.elapsed() > crate::fakenika::LONG {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point.\ncalls: {:#?}\nlog: {:#?}", world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let elapsed = started.elapsed();
        let told = Instant::now();
        cancel.cancel();
        let result = handle.join().unwrap();
        let _ = elapsed;
        (result, told.elapsed())
    });
    Life { result, log: log.into_inner().unwrap(), stopping, elapsed: started.elapsed() }
}

fn closed(_: &World, calls: &[Call]) -> bool {
    calls.iter().position(Call::closes_task).is_some_and(|i| calls[i..].iter().any(|c| c.verb() == "state" && c.has("idle")))
}

fn plan_posts(sends: &[String]) -> usize {
    sends.iter().filter(|s| s.starts_with("The plan for ")).count()
}

fn asks(calls: &[Call]) -> usize {
    calls.iter().filter(|c| c.verb() == "ask").count()
}

// ------------------------------------------------------------------------ the restart points

#[test]
fn a_restart_during_planning_plans_again_and_the_thread_hears_nothing_in_between() {
    let world = World::new();
    let sim = Sim::new(&world);
    let hanging = Planner::hanging();
    let first = life(&world, &world.config(&sim), &hanging, &sim, |_, _| hanging.asked() > 0);
    assert_eq!(first.result, Ok(()));
    assert!(first.stopping < Duration::from_secs(10), "{:?}", first.stopping);
    // The stop said nothing and closed nothing; the task is still working and written down.
    assert!(world.sends().is_empty(), "{:?}", world.sends());
    assert!(world.closings().is_empty());
    assert_eq!(world.task_state(), "working");
    let carry = world.state().get("task_1").unwrap().unwrap().carry.unwrap();
    assert_eq!((carry.goal.as_str(), carry.plan), ("Add the parser", None));

    world.set("answers", "run\n");
    let planner = Planner::planning();
    let second = life(&world, &world.config(&sim), &planner, &sim, closed);
    assert_eq!(second.result, Ok(()));
    assert_eq!(planner.asked(), 1, "the plan was not made before the stop, so it is made now");
    let sends = world.sends();
    assert_eq!(plan_posts(&sends), 1, "{sends:#?}");
    assert!(!sends.iter().any(|s| s.contains("restarted")), "nothing about a restart is said when only planning was lost");
    assert_eq!(world.closings().len(), 1);
    assert_eq!(world.closings()[0][3], "done");
    assert_eq!(world.state().get("task_1").unwrap(), None);
}

#[test]
fn a_restart_with_the_plan_question_withdrawn_asks_again_without_planning_or_posting_the_plan_again() {
    let world = World::new();
    let sim = Sim::new(&world);
    let planner = Planner::planning();
    // Nanika has the question the fake `nika ask` is about to put (a question Nanika does not have is a gone one).
    world.approvals(&[("apr_p1", "pending", "")]);
    let first = life(&world, &world.config(&sim), &planner, &sim, |_, calls| {
        // Give the fake `nika ask` time to print the question's id before the stop, as the
        // real one does as soon as the question exists.
        asks(calls) == 1 && {
            std::thread::sleep(Duration::from_millis(200));
            true
        }
    });
    assert_eq!(first.result, Ok(()));
    assert!(first.stopping < Duration::from_secs(10), "{:?}", first.stopping);
    // The question is not waited for, so a stop has nothing to withdraw: it stays open, its id written
    // down. The plan was said once; the task is not closed.
    let calls = world.calls();
    assert!(!calls.iter().any(|c| c.verb() == "approvals" && c.has("withdraw")), "{calls:#?}");
    assert_eq!(plan_posts(&world.sends()), 1);
    assert!(world.closings().is_empty());
    let carry = world.state().get("task_1").unwrap().unwrap().carry.unwrap();
    let saved = carry.plan.unwrap();
    assert!(saved.said && saved.text == PLAN_TEXT);
    assert_eq!(carry.asked.map(|question| question.approval), Some("apr_p1".to_string()), "the question's id is written down");

    world.approvals(&[("apr_p1", "withdrawn", "")]);
    world.set("answers", "run\n");
    let again = Planner::never();
    let second = life(&world, &world.config(&sim), &again, &sim, closed);
    assert_eq!(second.result, Ok(()));
    assert_eq!(again.asked(), 0, "the saved plan is used, not made again");
    assert_eq!(plan_posts(&world.sends()), 1, "the plan is not posted twice: {:#?}", world.sends());
    assert_eq!(asks(&world.calls()), 2, "the withdrawn question is asked again");
    assert_eq!(world.closings().len(), 1);
    assert_eq!(world.closings()[0][3], "done");
}

#[test]
fn a_restart_with_the_plan_question_still_open_waits_on_that_question_and_asks_nothing_more() {
    let world = World::new();
    let sim = Sim::new(&world);
    // A killed loop: the plan was made and posted, the question is still open in Nanika.
    world.leave_plan_asked(true);
    world.approvals(&[("apr_old", "answered", "stop"), ("apr_p1", "pending", "")]);
    let planner = Planner::never();
    let driven = life(&world, &world.config(&sim), &planner, &sim, |world, calls| {
        // A person answers a little later.
        if calls.iter().filter(|c| c.verb() == "approvals" && c.has("--id")).count() >= 3 {
            world.approvals(&[("apr_old", "answered", "stop"), ("apr_p1", "answered", "run")]);
        }
        closed(world, calls)
    });
    assert_eq!(driven.result, Ok(()));
    let calls = world.calls();
    assert_eq!(asks(&calls), 0, "no new question: {calls:#?}");
    assert_eq!(planner.asked(), 0);
    assert!(world.sends().iter().all(|s| !s.starts_with("The plan for ")), "the plan was already posted: {:#?}", world.sends());
    assert_eq!(sim.runs.load(Ordering::SeqCst), 1, "the answer `run` started the mission");
    assert_eq!(world.closings()[0][3], "done");
    assert!(driven.log.iter().any(|l| l.contains("waiting on it")), "{:?}", driven.log);
}

#[test]
fn a_plan_that_was_made_but_not_yet_posted_is_posted_once_after_the_restart() {
    let world = World::new();
    let sim = Sim::new(&world);
    world.leave_plan_asked(false);
    world.set("answers", "run\n");
    let planner = Planner::never();
    let driven = life(&world, &world.config(&sim), &planner, &sim, closed);
    assert_eq!(driven.result, Ok(()));
    assert_eq!(plan_posts(&world.sends()), 1);
    assert_eq!(planner.asked(), 0);
}

#[test]
fn an_answer_that_was_feedback_for_an_earlier_round_is_not_taken_for_this_rounds_answer() {
    let world = World::new();
    let sim = Sim::new(&world);
    world.leave_plan_asked(true);
    world.state().update("task_1", |e| e.carry.as_mut().unwrap().feedback = vec!["make it smaller".into()]).unwrap();
    // The newest question in the thread is the old round's, answered with the feedback.
    world.approvals(&[("apr_p1", "answered", "make it smaller")]);
    world.set("answers", "run\n");
    let driven = life(&world, &world.config(&sim), &Planner::never(), &sim, closed);
    assert_eq!(driven.result, Ok(()));
    assert_eq!(asks(&world.calls()), 1, "a fresh question is asked, and the old feedback is not used again");
    assert_eq!(world.closings()[0][3], "done");
}

#[test]
fn a_restart_mid_run_resumes_it_with_one_line_and_no_phase_runs_twice() {
    let world = World::new();
    let sim = Sim::new(&world);
    sim.hold_second.store(true, Ordering::SeqCst);
    world.set("answers", "run\n");
    let planner = Planner::planning();
    let first = life(&world, &world.config(&sim), &planner, &sim, |world, _| {
        world.state().get("task_1").unwrap().and_then(|e| e.carry).and_then(|c| c.phase).as_deref() == Some("two")
    });
    assert_eq!(first.result, Ok(()));
    assert!(first.stopping < Duration::from_secs(10), "{:?}", first.stopping);
    assert!(world.closings().is_empty(), "the stop closed nothing");
    assert_eq!(world.task_state(), "working");
    let entry = world.state().get("task_1").unwrap().unwrap();
    assert_eq!(entry.run.as_deref(), Some(RUN));
    let said_before = world.sends();

    sim.hold_second.store(false, Ordering::SeqCst);
    let again = Planner::never();
    let second = life(&world, &world.config(&sim), &again, &sim, closed);
    assert_eq!(second.result, Ok(()));
    let sends = world.sends();
    assert_eq!(sends[said_before.len()], "I was restarted and am carrying on with run run_sim1 from phase two.", "{sends:#?}");
    assert_eq!(sends.iter().filter(|s| s.contains("carrying on")).count(), 1);
    assert_eq!(*sim.resumed.lock().unwrap(), [RUN]);
    assert_eq!(*sim.executed.lock().unwrap(), ["one", "two"], "phase one was not run again");
    assert_eq!(sim.runs.load(Ordering::SeqCst), 1, "no new run was started");
    assert_eq!(again.asked(), 0);
    assert_eq!(plan_posts(&sends), 1);
    let closings = world.closings();
    assert_eq!(closings.len(), 1);
    assert_eq!(&closings[0][..4], ["task", "task_1", "--state", "done"]);
    assert!(closings[0][5].starts_with("Run accepted."), "{closings:?}");
    assert_eq!(world.state().get("task_1").unwrap(), None);
}

#[test]
fn a_run_that_cannot_be_resumed_is_the_only_case_closed_as_an_error_and_the_reason_is_plain() {
    let world = World::new();
    let sim = Sim::new(&world);
    *sim.resume_fails.lock().unwrap() = Some("the workspace /wt/run_sim1 no longer exists".into());
    world.leave_run_going("two");
    let driven = life(&world, &world.config(&sim), &Planner::never(), &sim, closed);
    assert_eq!(driven.result, Ok(()));
    let sends = world.sends();
    assert_eq!(sends[0], "I was restarted and am carrying on with run run_sim1 from phase two.");
    assert_eq!(
        sends[1],
        "I was restarted but cannot carry on with run run_sim1: the workspace /wt/run_sim1 no longer exists. What it did so far is in its log: nk status run_sim1"
    );
    let closings = world.closings();
    assert_eq!(&closings[0][3..], ["error", "--result", "could not carry on with run run_sim1 after a restart"]);
    assert_eq!(world.state().get("task_1").unwrap(), None);
}

#[test]
fn a_task_left_waiting_on_a_delivery_answer_is_not_resumed_or_called_interrupted() {
    let world = World::new();
    let sim = Sim::new(&world);
    world.set_task_state("blocked");
    let pending = PendingDelivery {
        approval: "apr_d1".into(),
        run: RUN.into(),
        log: world.log_file(),
        branch: "nk/run_sim1".into(),
        summary: "Run accepted.".into(),
        offer: "How?".into(),
        offered: vec![Choice::Patch, Choice::Leave],
        asked_at_ms: nk_core::now_ms(),
        auto: false,
    };
    world.state().update("task_1", |e| e.delivery = Some(pending)).unwrap();
    world.set("approvals.json", r#"[{"id":"apr_d1","status":"answered","answer":"leave it","answered_by":"mem_joan"}]"#);
    let driven = life(&world, &world.config(&sim), &Planner::never(), &sim, closed);
    assert_eq!(driven.result, Ok(()));
    assert!(sim.resumed.lock().unwrap().is_empty(), "a run that already ended is not resumed");
    let sends = world.sends();
    assert_eq!(sends.len(), 1, "{sends:#?}");
    assert!(sends[0].starts_with("Left the change on branch nk/run_sim1"), "{sends:#?}");
    assert!(!sends.iter().any(|s| s.contains("restarted") || s.contains("stopped")));
    assert_eq!(world.closings()[0][3], "done");
}

#[test]
fn a_question_being_answered_when_the_loop_stopped_is_answered_once_after_the_restart() {
    let world = World::new();
    let sim = Sim::new(&world);
    world.set(
        "task.json",
        &serde_json::json!({
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Why", "request": "ask: why is it slow?",
            "state": "__STATE__", "created_at": 1, "updated_at": 1, "result": null
        })
        .to_string(),
    );
    let mut config = world.config(&sim);
    config.triage = Some(Arc::new(|_, _| unreachable!("`ask:` is never triaged")));
    let tries = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&tries);
    config.answer = Some(Arc::new(move |request: &AnswerRequest, cancel: &CancelToken| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            return Err(Fault::new(FaultKind::Cancelled, "cancelled"));
        }
        Ok(format!("Because of {}.", request.text))
    }));
    let planner = Planner::never();
    let first = life(&world, &config, &planner, &sim, |_, _| tries.load(Ordering::SeqCst) == 1);
    assert_eq!(first.result, Ok(()));
    assert!(world.sends().is_empty() && world.closings().is_empty(), "the stop said and closed nothing");
    let second = life(&world, &config, &planner, &sim, closed);
    assert_eq!(second.result, Ok(()));
    assert_eq!(world.sends(), ["Because of why is it slow?."]);
    assert_eq!(world.closings()[0][3], "done");
    assert_eq!(planner.asked(), 0);
}

#[test]
fn without_a_resume_function_saved_progress_changes_nothing_and_a_working_task_is_closed_as_interrupted() {
    let world = World::new();
    let sim = Sim::new(&world);
    world.leave_run_going("two");
    let mut config = world.config(&sim);
    config.resume = None;
    let driven = life(&world, &config, &Planner::never(), &sim, closed);
    assert_eq!(driven.result, Ok(()));
    assert!(world.sends()[0].ends_with("To pick it up, run: nk resume run_sim1"), "{:#?}", world.sends());
    assert_eq!(world.closings()[0][3], "error");
    assert!(sim.resumed.lock().unwrap().is_empty());
}

#[test]
fn the_tasks_in_progress_are_counted_from_the_state_file() {
    let world = World::new();
    let path = world.dir.path().join("serve-state.json");
    assert_eq!(tasks_in_progress(&path), 0, "no file, nothing in progress");
    world.leave_run_going("one");
    world.state().update("task_2", |e| e.carry = Some(Carry::default())).unwrap();
    world.state().update("task_3", |e| e.closing = Some(crate::state::Closing { state: "done".into(), result: "ok".into() })).unwrap();
    assert_eq!(tasks_in_progress(&path), 2, "a task about to be closed is not in progress");
}

// ----------------------------------------------------------------------------- the screen

fn screens(world: &World) -> Vec<String> {
    (1..)
        .map_while(|n| std::fs::read_to_string(world.dir.path().join(format!("screen-{n}.txt"))).ok())
        .collect()
}

#[test]
fn the_agents_screen_is_sent_while_a_task_runs_rate_limited_and_once_more_at_the_end() {
    let world = World::new();
    let sim = Sim::new(&world);
    world.set("answers", "run\n");
    let mut config = world.config(&sim);
    config.resume = None;
    config.screen = Some(Duration::from_millis(400));
    let driven = life(&world, &config, &Planner::planning(), &sim, closed);
    assert_eq!(driven.result, Ok(()));
    let sent = screens(&world);
    assert!(sent.len() >= 2, "at least the first update and the last one: {sent:#?}");
    let limit = 2 + driven.elapsed.as_millis() / 400;
    assert!(sent.len() as u128 <= limit, "{} updates in {:?}", sent.len(), driven.elapsed);
    let last = sent.last().unwrap();
    assert!(last.contains("phase two passed") && last.contains("run finished: accepted"), "{last}");
    assert!(last.contains("planning task_1: Add the parser"), "the loop's own log lines are on it: {last}");
    assert!(sent.iter().all(|text| text.lines().count() <= 40 && text.ends_with('\n')));
    assert_eq!(world.calls().iter().filter(|c| c.verb() == "screen").count(), sent.len());
    assert!(world.calls().iter().filter(|c| c.verb() == "screen").all(|c| c.args == ["screen", "put"]));
}

#[test]
fn an_older_nika_without_a_screen_command_gives_one_log_line_and_the_feature_turns_itself_off() {
    let world = World::new();
    let sim = Sim::new(&world);
    world.touch("old-crew");
    world.set("answers", "run\n");
    let mut config = world.config(&sim);
    config.resume = None;
    config.screen = Some(Duration::from_millis(20));
    let driven = life(&world, &config, &Planner::planning(), &sim, closed);
    assert_eq!(driven.result, Ok(()));
    assert_eq!(world.calls().iter().filter(|c| c.verb() == "screen").count(), 1, "tried once, then never again");
    assert_eq!(driven.log.iter().filter(|l| l.contains("has no `screen` command")).count(), 1, "{:?}", driven.log);
    assert_eq!(world.closings()[0][3], "done", "everything else works");
}

#[test]
fn with_no_screen_setting_nothing_is_sent() {
    let world = World::new();
    let sim = Sim::new(&world);
    world.set("answers", "run\n");
    let mut config = world.config(&sim);
    config.resume = None;
    life(&world, &config, &Planner::planning(), &sim, closed);
    assert!(!world.calls().iter().any(|c| c.verb() == "screen"));
}

// ------------------------------------------------------------ the age of a delivery question

fn waiting_for_delivery(world: &World, sim: &Sim, asked_at_ms: u64) {
    let _ = sim;
    world.set_task_state("blocked");
    let pending = PendingDelivery {
        approval: "apr_d1".into(),
        run: RUN.into(),
        log: world.log_file(),
        branch: "nk/run_sim1".into(),
        summary: "Run accepted.".into(),
        offer: "How?".into(),
        offered: vec![Choice::Merge, Choice::Leave],
        asked_at_ms,
        auto: false,
    };
    world.state().update("task_1", |e| e.delivery = Some(pending)).unwrap();
}

#[test]
fn a_delivery_question_nobody_answers_is_withdrawn_when_it_gets_too_old_and_the_task_is_closed_done() {
    let world = World::new();
    let sim = Sim::new(&world);
    waiting_for_delivery(&world, &sim, 1);
    world.set("approvals.json", r#"[{"id":"apr_d1","status":"pending"}]"#);
    let mut config = world.config(&sim);
    config.resume = None;
    config.deliver_wait = Duration::from_secs(72 * 3600);
    let driven = life(&world, &config, &Planner::never(), &sim, closed);
    assert_eq!(driven.result, Ok(()));
    let calls = world.calls();
    assert!(calls.iter().any(|c| c.args == ["approvals", "withdraw", "apr_d1"]), "{calls:#?}");
    let sends = world.sends();
    assert_eq!(
        sends,
        ["Nobody answered the delivery question in 72 hours, so I took it back. The change stays on branch nk/run_sim1. To deliver it yourself: nk deliver run_sim1 --merge (or --pr, or --patch). Add --dry-run to see what it would do first."]
    );
    let closing = &world.closings()[0];
    assert_eq!(closing[3], "done");
    assert!(closing[5].starts_with("Run accepted.") && closing[5].contains("nk deliver run_sim1"), "{closing:?}");
    assert_eq!(world.state().get("task_1").unwrap(), None);
}

#[test]
fn a_young_delivery_question_is_left_open_and_an_entry_with_no_age_starts_counting() {
    let world = World::new();
    let sim = Sim::new(&world);
    waiting_for_delivery(&world, &sim, 0);
    world.set("approvals.json", r#"[{"id":"apr_d1","status":"pending"}]"#);
    let mut config = world.config(&sim);
    config.resume = None;
    config.deliver_wait = Duration::from_secs(3600);
    life(&world, &config, &Planner::never(), &sim, |_, calls| calls.iter().filter(|c| c.verb() == "approvals").count() >= 3);
    assert!(world.closings().is_empty() && world.sends().is_empty());
    let age = world.state().get("task_1").unwrap().unwrap().delivery.unwrap().asked_at_ms;
    assert!(age > 1_700_000_000_000, "the age was stamped with the time of the first look: {age}");
}

#[test]
fn the_poll_asks_for_the_one_question_when_nika_has_approvals_id() {
    let world = World::new();
    let sim = Sim::new(&world);
    waiting_for_delivery(&world, &sim, nk_core::now_ms());
    world.set("approvals.json", r#"[{"id":"apr_d1","status":"answered","answer":"leave it","answered_by":"mem_joan"}]"#);
    let mut config = world.config(&sim);
    config.resume = None;
    let driven = life(&world, &config, &Planner::never(), &sim, closed);
    assert_eq!(driven.result, Ok(()));
    let approvals: Vec<Vec<String>> = world.calls().into_iter().filter(|c| c.verb() == "approvals").map(|c| c.args).collect();
    assert_eq!(approvals, [["approvals", "--id", "apr_d1"]], "one call for one question, no full listing");
    assert!(world.sends()[0].starts_with("Left the change"), "{:?}", world.sends());
}

#[test]
fn a_nika_without_approvals_id_falls_back_to_the_listing_and_does_not_try_the_flag_again() {
    let world = World::new();
    let sim = Sim::new(&world);
    waiting_for_delivery(&world, &sim, nk_core::now_ms());
    world.touch("no-id");
    world.set("approvals.json", r#"[{"id":"apr_d1","status":"pending"}]"#);
    let mut config = world.config(&sim);
    config.resume = None;
    let driven = life(&world, &config, &Planner::never(), &sim, |world, calls| {
        if calls.iter().filter(|c| c.verb() == "approvals").count() >= 4 {
            world.set("approvals.json", r#"[{"id":"apr_d1","status":"answered","answer":"leave it","answered_by":"mem_joan"}]"#);
        }
        closed(world, calls)
    });
    assert_eq!(driven.result, Ok(()));
    let approvals: Vec<Vec<String>> = world.calls().into_iter().filter(|c| c.verb() == "approvals").map(|c| c.args).collect();
    assert_eq!(approvals.iter().filter(|a| a.get(1).map(String::as_str) == Some("--id")).count(), 1, "{approvals:?}");
    assert!(approvals.len() >= 3 && approvals[1..].iter().all(|a| a == &["approvals"]), "{approvals:?}");
    assert!(driven.log.iter().any(|l| l.contains("does not answer `approvals --id`")), "{:?}", driven.log);
    assert!(world.sends()[0].starts_with("Left the change"), "{:?}", world.sends());
}

#[test]
fn the_config_debug_output_names_resume_screen_and_the_delivery_wait() {
    let world = World::new();
    let sim = Sim::new(&world);
    let mut config = world.config(&sim);
    config.screen = Some(Duration::from_secs(2));
    let shown = format!("{config:?}");
    assert!(shown.contains("resume: Some(\"given\")") && shown.contains("screen: Some(2s)") && shown.contains("deliver_wait: 259200s"), "{shown}");
    assert_eq!(ServeConfig::new("crew", "nk", "s.json").deliver_wait, Duration::from_secs(72 * 3600));
}
