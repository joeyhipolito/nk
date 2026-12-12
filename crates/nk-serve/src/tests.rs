//! The loop against a fake `nika` script, a fake planner and a fake runner. The fake
//! `nika` records every call it answers (the ones it refuses during a pretend outage are
//! left out) and keeps its answers in files, so each test sets the scene by writing files.
//! It writes each call in one step, and the reader looks only at whole records.
//!
//! The shared scene turns uploading off (`upload = false`) because most tests list the exact
//! calls; the last tests turn it on and check what the run sends to the Nanika server.

use super::*;
use crate::state::StateFile;
use nk_core::{
    Event, EventKind, FailReason, Fault, FaultKind, HumanAsk, MissionSpec, PhaseKind, PhaseOutcome, RunId, RunOutcome, RunSummary,
};
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
# A pretend outage: once the first `send` is asked for, the next N calls fail.
if [ -f "$dir/outage" ] && [ "$1" = send ]; then touch "$dir/outage-started"; fi
if [ -f "$dir/outage-started" ] && [ -f "$dir/outage" ]; then
  n=$(cat "$dir/outage")
  if [ "$n" -gt 0 ]; then echo $((n-1)) > "$dir/outage"; echo "crew is down" >&2; exit 1; fi
fi
rec=$({ for a in "$@"; do printf '%s\037' "$a"; done; printf 'ENV=%s|%s|%s|%s\036' "${NIKA_SERVER-unset}" "${NIKA_TOKEN-unset}" "${CREW_SERVER-unset}" "${CREW_TOKEN-unset}"; }); printf '%s' "$rec" >> "$dir/calls.log"
case "$1" in
  tasks) if [ -f "$dir/closed" ]; then echo '[]'; else cat "$dir/tasks.json"; fi ;;
  members) cat "$dir/members.json" ;;
  channels) cat "$dir/channels.json" ;;
  task)
    if [ "$3" = "--state" ]; then case "$4" in done|error|cancelled) touch "$dir/closed" ;; esac; fi
    echo '{}' ;;
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  ask)
    echo apr_1 >&2
    wait=no
    for a in "$@"; do [ "$a" = "--wait" ] && wait=yes; done
    line=$(head -n 1 "$dir/answers" 2>/dev/null)
    if [ -z "$line" ]; then
      echo $$ > "$dir/pid"
      # A question from inside a run is waited for. The plan's question is not: it is put, and stays open.
      if [ "$wait" = yes ]; then exec sleep 30; fi
      echo '{"id":"apr_1","status":"pending","answer":null,"answered_by":null}'; exit 0
    fi
    tail -n +2 "$dir/answers" > "$dir/answers.rest"; mv "$dir/answers.rest" "$dir/answers"
    printf '{"id":"apr_1","status":"answered","answer":"%s","answered_by":"mem_joan"}\n' "$line" ;;
  run) if [ "$2" = append ]; then cat >> "$dir/appended.log"; fi; echo '{}' ;;
  *) echo '{}' ;;
esac
"#;

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"},{"id":"mem_ana","username":"ana","owner_id":null}]"#;

/// One recorded call of the fake `nika`.
#[derive(Clone, Debug)]
struct Call {
    args: Vec<String>,
    env: String,
}

impl Call {
    fn verb(&self) -> &str {
        self.args.first().map_or("", String::as_str)
    }
    fn has(&self, word: &str) -> bool {
        self.args.iter().any(|a| a == word)
    }
    fn after(&self, flag: &str) -> Option<&str> {
        self.args.iter().position(|a| a == flag).and_then(|i| self.args.get(i + 1)).map(String::as_str)
    }
    /// `task <id> --state <terminal>`.
    fn closes_task(&self) -> bool {
        self.verb() == "task" && matches!(self.after("--state"), Some("done" | "error" | "cancelled"))
    }
}

/// The scene: a fake `nika`, a throwaway repo, and a state file.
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
        world.set("channels.json", r##"[{"channel":{"id":"chan_1","name":"runs"},"unread":0}]"##);
        world.set_task("created", "mem_joan", &format!("Add the parser repo:{}", world.repo.display()));
        world.set("answers", "run\n");
        world
    }

    fn set(&self, file: &str, contents: &str) {
        std::fs::write(self.dir.path().join(file), contents).unwrap();
    }

    fn set_task(&self, state: &str, requested_by: &str, request: &str) {
        let task = serde_json::json!([{
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": requested_by, "assignee": "mem_nk", "title": "Add the parser", "request": request,
            "state": state, "created_at": 1, "updated_at": 1, "result": null
        }]);
        self.set("tasks.json", &task.to_string());
    }

    fn config(&self) -> ServeConfig {
        let mut config = ServeConfig::new(self.dir.path().join("crew"), "nk", self.dir.path().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 5;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        config
    }

    fn state(&self) -> StateFile {
        StateFile::open(&self.dir.path().join("serve-state.json")).unwrap()
    }

    /// Every whole call, the start announcement included. A record whose end has not been
    /// written yet is left out.
    fn all_calls(&self) -> Vec<Call> {
        let raw = crate::fakenika::raw_calls(self.dir.path());
        raw.rsplit_once('\x1e')
            .map_or("", |(whole, _)| whole)
            .split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut parts: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                let env = parts.pop().unwrap_or_default();
                Call { args: parts, env }
            })
            .collect()
    }

    /// The calls after the announcement every start makes first (`state idle --note "waiting for
    /// tasks"`, checked on its own in `a_start_says_the_agent_is_waiting_before_anything_else`);
    /// the other tests are about what a task does, not about starting.
    fn calls(&self) -> Vec<Call> {
        let mut calls = self.all_calls();
        if calls.first().is_some_and(|c| c.args == ["state", "idle", "--note", "waiting for tasks"]) {
            calls.remove(0);
        }
        calls
    }

    fn verbs(&self) -> Vec<String> {
        self.calls().iter().map(|c| c.verb().to_string()).collect()
    }

    fn sends(&self) -> Vec<String> {
        self.calls().iter().filter(|c| c.verb() == "send").filter_map(|c| c.args.get(2).cloned()).collect()
    }
}

/// True once the task has been closed and the agent set idle after it.
fn closed_and_idle(calls: &[Call]) -> bool {
    calls.iter().position(Call::closes_task).is_some_and(|i| calls[i..].iter().any(|c| c.verb() == "state" && c.has("idle")))
}

/// A scripted planner that remembers what it was asked.
struct Planner {
    plans: Mutex<VecDeque<Outcome<Plan>>>,
    asked: Mutex<Vec<(String, Option<PathBuf>)>>,
    /// When set, planning waits for a cancel and then reports one.
    hang: bool,
}

impl Planner {
    fn new(plans: Vec<Outcome<Plan>>) -> Self {
        Self { plans: Mutex::new(plans.into()), asked: Mutex::new(Vec::new()), hang: false }
    }

    fn hanging() -> Self {
        Self { hang: true, ..Self::new(vec![]) }
    }

    fn call(&self, request: &PlanRequest, cancel: &CancelToken) -> Outcome<Plan> {
        self.asked.lock().unwrap().push((request.goal.clone(), request.repo.clone()));
        if self.hang {
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            return Err(Fault::new(FaultKind::Cancelled, "planning was cancelled"));
        }
        self.plans.lock().unwrap().pop_front().unwrap_or_else(|| Err(Fault::internal("the fake planner has no more plans")))
    }

    fn goals(&self) -> Vec<String> {
        self.asked.lock().unwrap().iter().map(|(goal, _)| goal.clone()).collect()
    }
}

fn plan(text: &str, concerns: &[&str]) -> Plan {
    let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    Plan { spec, text: text.into(), tries: 1, usage: nk_core::Usage::default(), concerns: concerns.iter().map(ToString::to_string).collect() }
}

/// What the fake runner does, and what it saw.
#[derive(Clone)]
struct Script {
    outcome: RunOutcome,
    /// A question the mission asks mid-run, through the gate it was given.
    mid_run_ask: Option<HumanAsk>,
    /// The workspace branch the run reports ("" for a mission with no repo).
    branch: String,
    /// When set, the runner fails with this message after the run has started, with no summary.
    fail_with: Option<String>,
    /// When set, the runner waits for a cancel before it finishes the phase.
    hold_until_cancel: bool,
    log_dir: PathBuf,
    runs: Arc<AtomicU32>,
    asked_answers: Arc<Mutex<Vec<String>>>,
}

impl Script {
    fn new(world: &World) -> Self {
        Self::in_dir(world.dir.path())
    }

    fn in_dir(dir: &std::path::Path) -> Self {
        Self {
            outcome: RunOutcome::Accepted,
            mid_run_ask: None,
            branch: "nk/run_fake1".into(),
            fail_with: None,
            hold_until_cancel: false,
            log_dir: dir.to_path_buf(),
            runs: Arc::new(AtomicU32::new(0)),
            asked_answers: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn build(&self, reporter: Arc<dyn Reporter>, gate: Arc<dyn HumanGate>) -> Outcome<Arc<dyn MissionRunner>> {
        Ok(Arc::new(FakeRunner { script: self.clone(), reporter, gate }))
    }
}

struct FakeRunner {
    script: Script,
    reporter: Arc<dyn Reporter>,
    gate: Arc<dyn HumanGate>,
}

impl MissionRunner for FakeRunner {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        self.script.runs.fetch_add(1, Ordering::SeqCst);
        let run = RunId::from("run_fake1");
        let seq = AtomicU32::new(0);
        let emit = |phase: Option<&str>, kind: EventKind| {
            let event = Event {
                seq: u64::from(seq.fetch_add(1, Ordering::SeqCst)) + 1,
                at_ms: 1_000 * (u64::from(seq.load(Ordering::SeqCst)) + 1),
                run: run.clone(),
                phase: phase.map(Into::into),
                attempt: None,
                kind,
            };
            self.reporter.on_event(&event);
            event
        };
        emit(None, EventKind::RunStarted { title: spec.title.clone(), repo: spec.repo.clone(), phases: vec!["build".into()], spec: spec.clone(), effort_recorded: false });
        if let Some(message) = &self.script.fail_with {
            return Err(Fault::internal(message.clone()));
        }
        let workspace = emit(None, EventKind::WorkspaceReady { path: "/wt/run_fake1".into(), branch: self.script.branch.clone(), base_commit: "abc1234".into() });
        emit(Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work });
        while self.script.hold_until_cancel && !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(ask) = &self.script.mid_run_ask {
            emit(Some("build"), EventKind::HumanAsked { ask: ask.clone() });
            let answer = self.gate.ask(&run, ask, cancel)?;
            self.script.asked_answers.lock().unwrap().push(answer.answer.clone());
            emit(Some("build"), EventKind::HumanAnswered { answer });
        }
        let phase_outcome = match &self.script.outcome {
            RunOutcome::Accepted => PhaseOutcome::Passed,
            RunOutcome::Failed { why, .. } => PhaseOutcome::Failed { why: why.clone() },
            RunOutcome::Cancelled => PhaseOutcome::Failed { why: FailReason::Cancelled },
        };
        emit(Some("build"), EventKind::PhaseFinished { outcome: phase_outcome });
        emit(None, EventKind::RunFinished { outcome: self.script.outcome.clone() });
        let log_path = self.script.log_dir.join("events.jsonl");
        std::fs::write(&log_path, format!("{}\n", serde_json::to_string(&workspace).unwrap())).unwrap();
        Ok(RunSummary { run, outcome: self.script.outcome.clone(), duration_ms: 4_000, cost_usd: Some(0.5), attempts: 1, log_path })
    }
}

/// What a driven loop left behind.
struct Driven {
    result: Outcome<()>,
    log: Vec<String>,
}

/// Cancels the loop when it is dropped, so it stops on every way out of the block that drives
/// it, a panic of the test's own check included. A scope waits for its threads, so a loop left
/// running would hold the test up for ever.
struct StopLoop<'a>(&'a CancelToken);

impl Drop for StopLoop<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Runs the loop on a thread until `done` is true of the recorded calls (or 30 seconds pass),
/// then cancels it and waits for it to stop. The loop is stopped however this ends, a panic
/// of `done` included.
fn drive(world: &World, config: &ServeConfig, planner: &Planner, script: &Script, done: impl Fn(&[Call]) -> bool) -> Driven {
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let result = std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            serve(
                config,
                &|request, cancel| planner.call(request, cancel),
                &|reporter, gate| script.build(reporter, gate),
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        let started = Instant::now();
        while !done(&world.calls()) {
            if started.elapsed() > crate::fakenika::LONG {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point. calls: {:#?}\nlog: {:#?}", world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap()
    });
    Driven { result, log: log.into_inner().unwrap() }
}

fn run_to_the_end(world: &World, config: &ServeConfig, planner: &Planner, script: &Script) -> Driven {
    drive(world, config, planner, script, closed_and_idle)
}

// ------------------------------------------------------------------------- the tests

#[test]
fn the_happy_path_makes_exactly_these_nika_calls_in_this_order() {
    let world = World::new();
    let mut config = world.config();
    config.server = Some("http://crew.test".into());
    config.token = Some("tok-agent".into());
    let planner = Planner::new(vec![Ok(plan("PHASE: build | OBJECTIVE: x", &["a check always passes"]))]);
    let script = Script::new(&world);
    let driven = run_to_the_end(&world, &config, &planner, &script);
    assert_eq!(driven.result, Ok(()));

    // The run goes on beside the loop, which keeps turning while it does: a later look at the tasks can fall
    // anywhere among the run's own calls. The calls compared are the first look and everything that is not one.
    let calls: Vec<Call> = world.calls().into_iter().enumerate().filter(|(at, call)| *at == 0 || call.verb() != "tasks").map(|(_, call)| call).collect();
    // The run's own end is not announced by the Nanika link: the loop's closing message (and the
    // task state) say it once.
    // (The loop looks at what `ask` takes, once, right before the first question it puts: `help`.)
    let verbs: Vec<&str> = calls.iter().map(Call::verb).take(14).collect();
    assert_eq!(
        verbs,
        ["tasks", "members", "task", "state", "send", "help", "ask", "members", "send", "state", "send", "send", "task", "state"],
        "{calls:#?}"
    );
    assert_eq!(calls[0].args, ["tasks", "--open"]);
    assert_eq!(calls[2].args, ["task", "task_1", "--state", "working"]);
    assert_eq!(calls[3].args, ["state", "working", "--note", "planning: Add the parser", "--task", "task_1"]);
    // The plan goes in the task's thread, mission text in a code block, concerns listed.
    assert_eq!(calls[4].args[1], "chan_1");
    assert_eq!(calls[4].after("--thread"), Some("msg_root"));
    assert!(calls[4].args[2].contains("```\nPHASE: build | OBJECTIVE: x\n```"), "{}", calls[4].args[2]);
    assert!(calls[4].args[2].contains("- a check always passes"), "{}", calls[4].args[2]);
    // The question is the approval, aimed at the thread, with free text allowed.
    assert_eq!(
        calls[6].args,
        ["ask", "Run the plan for \"Add the parser\"?", "--kind", "question", "--options", "run,stop", "--text", "--channel", "chan_1", "--thread", "msg_root"],
        "the question is put and not waited for"
    );
    // The run reports into the same thread: no new thread, token passed to every call.
    for call in calls.iter().filter(|c| c.verb() == "send") {
        assert_eq!(call.after("--thread"), Some("msg_root"), "{call:?}");
    }
    assert!(calls[8].args[2].starts_with("Run started: Add the parser"), "{:?}", calls[8]);
    // ... and every call gives the program both pairs: the new variables and the old two, the same values.
    assert!(calls.iter().all(|c| c.env == "ENV=http://crew.test|tok-agent|http://crew.test|tok-agent"), "{calls:#?}");
    // Closing: one result message, then the task done with the same text, then idle.
    let expected = text::result_text(
        &RunSummary { run: "run_fake1".into(), outcome: RunOutcome::Accepted, duration_ms: 4_000, cost_usd: Some(0.5), attempts: 1, log_path: PathBuf::new() },
        Some(&text::Workspace { path: "/wt/run_fake1".into(), branch: "nk/run_fake1".into(), base_commit: "abc1234".into() }),
        Some(&world.repo),
    );
    assert!(expected.contains("See the work: git -C "), "{expected}");
    assert!(expected.contains("diff abc1234..nk/run_fake1"), "{expected}");
    assert_eq!(calls[11].args[2], expected);
    assert_eq!(calls[12].args, ["task", "task_1", "--state", "done", "--result", expected.as_str()]);
    assert_eq!(calls[13].args, ["state", "idle", "--note", "waiting for tasks"]);

    // The planner was given the request without the repo word, and the repo.
    assert_eq!(planner.goals(), ["Add the parser"]);
    assert_eq!(planner.asked.lock().unwrap()[0].1.as_deref(), Some(world.repo.as_path()));
    assert_eq!(script.runs.load(Ordering::SeqCst), 1);
    // The task is forgotten once closed in Nanika.
    assert_eq!(world.state().get("task_1").unwrap(), None);
    assert!(driven.log.iter().any(|l| l.contains("approved by joan")), "{:?}", driven.log);
    // And when stopped the agent is left idle.
    assert_eq!(world.calls().last().map(|c| c.args.clone()), Some(vec!["state".into(), "idle".into(), "--note".into(), "stopped".into()]));
}

#[test]
fn a_start_says_the_agent_is_waiting_before_anything_else() {
    // The last stop left the note at "stopped"; a start must replace it before it polls, or Nanika
    // shows a serving agent as stopped until its first task closes.
    let world = World::new();
    let config = world.config();
    let planner = Planner::new(vec![]);
    let driven = drive(&world, &config, &planner, &Script::new(&world), |calls| calls.iter().any(|c| c.verb() == "tasks"));
    let all = world.all_calls();
    assert_eq!(all[0].args, ["state", "idle", "--note", "waiting for tasks"], "{all:#?}\nlog: {:?}", driven.log);
    assert_eq!(all[1].args, ["tasks", "--open"], "{all:#?}");
}

#[test]
fn a_task_from_someone_who_may_not_ask_gets_one_reply_and_is_cancelled() {
    let world = World::new();
    world.set_task("created", "mem_ana", "Add the parser");
    let planner = Planner::new(vec![]);
    let script = Script::new(&world);
    let driven = run_to_the_end(&world, &world.config(), &planner, &script);
    assert_eq!(driven.result, Ok(()));

    let calls = world.calls();
    let verbs: Vec<&str> = calls.iter().map(Call::verb).take(5).collect();
    assert_eq!(verbs, ["tasks", "members", "send", "task", "state"]);
    assert_eq!(calls[2].args[2], "Only @joan can ask me to run missions, so I did nothing with this request.");
    assert_eq!(calls[2].after("--thread"), Some("msg_root"));
    assert_eq!(&calls[3].args[..4], ["task", "task_1", "--state", "cancelled"]);
    assert!(planner.goals().is_empty());
    assert_eq!(script.runs.load(Ordering::SeqCst), 0);
    assert_eq!(world.sends().len(), 1, "exactly one reply");
}

#[test]
fn an_allow_list_adds_people_to_the_owner_and_never_replaces_the_owner() {
    // This test said "an allow list replaces the owner" and pinned the refusal of the owner. The list now adds to the owner.
    let world = World::new();
    let mut config = world.config();
    config.allow = vec!["@ana".into()];
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    run_to_the_end(&world, &config, &planner, &script);
    // The owner, joan, asked and is not on the list: the request is taken all the same.
    assert_eq!(planner.goals().len(), 1, "the owner may always ask");
    assert_eq!(script.runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_member_who_is_neither_the_owner_nor_on_the_list_is_refused_and_told_the_owner_first() {
    let world = World::new();
    world.set(
        "members.json",
        r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"},{"id":"mem_ana","username":"ana","owner_id":null},{"id":"mem_bob","username":"bob","owner_id":null}]"#,
    );
    world.set_task("created", "mem_bob", "Add the parser");
    let mut config = world.config();
    config.allow = vec!["@ana".into()];
    let planner = Planner::new(vec![]);
    let script = Script::new(&world);
    run_to_the_end(&world, &config, &planner, &script);
    assert_eq!(world.sends()[0], "Only @joan, @ana can ask me to run missions, so I did nothing with this request.", "the owner first, then the list without repeating the owner");
    assert!(planner.goals().is_empty());
}

#[test]
fn an_allow_listed_member_who_is_not_the_owner_can_ask() {
    let world = World::new();
    world.set_task("created", "mem_ana", &format!("Add the parser repo:{}", world.repo.display()));
    let mut config = world.config();
    config.allow = vec!["ANA".into()];
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    run_to_the_end(&world, &config, &planner, &script);
    assert_eq!(planner.goals().len(), 1);
    assert_eq!(script.runs.load(Ordering::SeqCst), 1);
}

#[test]
fn stop_cancels_the_task_and_nothing_runs() {
    let world = World::new();
    world.set("answers", "stop\n");
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);

    let calls = world.calls();
    // (`help` is the loop's one look at what `ask` takes, right before its first question.)
    let verbs: Vec<&str> = calls.iter().map(Call::verb).take(11).collect();
    assert_eq!(verbs, ["tasks", "members", "task", "state", "send", "help", "ask", "members", "send", "task", "state"]);
    assert_eq!(calls[8].args[2], "Stopped by joan. Nothing was run.");
    assert_eq!(calls[9].args, ["task", "task_1", "--state", "cancelled", "--result", "Stopped by joan. Nothing was run."]);
    assert_eq!(script.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn feedback_makes_a_new_plan_with_the_feedback_in_the_goal_and_then_run_goes_on() {
    let world = World::new();
    world.set("answers", "make it smaller\nrun\n");
    let planner = Planner::new(vec![Ok(plan("first", &[])), Ok(plan("second", &[]))]);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);

    let goals = planner.goals();
    assert_eq!(goals.len(), 2);
    assert_eq!(goals[0], "Add the parser");
    assert_eq!(goals[1], "Add the parser\n\nChanges asked for after earlier plans, oldest first:\n- make it smaller");
    let sends = world.sends();
    assert!(sends[0].starts_with("The plan for \"Add the parser\": "), "{}", sends[0]);
    assert!(sends[1].starts_with("The revised plan for \"Add the parser\": "), "{}", sends[1]);
    assert!(sends[1].contains("```\nsecond\n```"), "{}", sends[1]);
    assert_eq!(script.runs.load(Ordering::SeqCst), 1);
    let asks = world.calls().into_iter().filter(|c| c.verb() == "ask").count();
    assert_eq!(asks, 2);
}

#[test]
fn after_three_rounds_of_feedback_the_question_no_longer_offers_free_text() {
    let world = World::new();
    world.set("answers", "one\ntwo\nthree\nrun\n");
    let plans = (1..=4).map(|n| Ok(plan(&format!("plan {n}"), &[]))).collect();
    let planner = Planner::new(plans);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);

    let asks: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "ask").collect();
    assert_eq!(asks.len(), 4);
    assert!(asks[..3].iter().all(|c| c.has("--text")), "free text offered for the first three");
    assert!(!asks[3].has("--text"), "{:?}", asks[3].args);
    assert_eq!(planner.goals().len(), 4);
    let last_goal = planner.goals().pop().unwrap();
    assert!(last_goal.ends_with("- one\n- two\n- three"), "{last_goal}");
    assert!(world.sends()[3].ends_with("Say run or stop."), "{}", world.sends()[3]);
    assert_eq!(script.runs.load(Ordering::SeqCst), 1);
}

#[test]
fn text_where_free_text_is_not_offered_does_not_run_anything() {
    let world = World::new();
    world.set("answers", "one\ntwo\nthree\nlooks fine to me\n");
    let plans = (1..=4).map(|n| Ok(plan(&format!("plan {n}"), &[]))).collect();
    let planner = Planner::new(plans);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);
    assert_eq!(script.runs.load(Ordering::SeqCst), 0, "only the word run approves");
    assert!(world.sends().iter().any(|s| s.starts_with("Stopped by joan.")), "{:?}", world.sends());
}

#[test]
fn a_repo_that_is_not_a_repo_is_answered_in_the_thread_and_the_task_is_an_error() {
    let world = World::new();
    world.set_task("created", "mem_joan", "Add the parser repo:/definitely/not/here");
    let planner = Planner::new(vec![]);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);

    let calls = world.calls();
    let verbs: Vec<&str> = calls.iter().map(Call::verb).take(5).collect();
    assert_eq!(verbs, ["tasks", "members", "send", "task", "state"]);
    assert_eq!(calls[2].args[2], "I cannot use the repo /definitely/not/here: it is not the top folder of a git repository. Nothing was started.");
    assert_eq!(&calls[3].args[..4], ["task", "task_1", "--state", "error"]);
    assert!(planner.goals().is_empty());
    assert!(!calls.iter().any(|c| c.verb() == "task" && c.after("--state") == Some("working")), "never marked working");
}

#[test]
fn a_request_with_no_repo_word_uses_the_repo_set_for_its_channel() {
    let world = World::new();
    world.set_task("created", "mem_joan", "Add the parser");
    let mut config = world.config();
    config.channel_repos.insert("#runs".into(), world.repo.clone());
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    run_to_the_end(&world, &config, &planner, &script);
    assert_eq!(planner.asked.lock().unwrap()[0].1.as_deref(), Some(world.repo.as_path()));
    assert_eq!(world.verbs()[..3], ["tasks", "members", "channels"]);
}

#[test]
fn a_request_with_no_repo_anywhere_plans_without_one() {
    let world = World::new();
    world.set_task("created", "mem_joan", "Write a haiku");
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let mut script = Script::new(&world);
    script.branch = String::new();
    run_to_the_end(&world, &world.config(), &planner, &script);
    assert_eq!(planner.asked.lock().unwrap()[0].1, None);
    assert!(world.sends()[0].contains("It has no repo"), "{}", world.sends()[0]);
    let result = world.sends().pop().unwrap();
    assert!(result.contains("There is no repo. The files are in /wt/run_fake1"), "{result}");
    assert!(!world.verbs().contains(&"channels".to_string()), "no table, so no channel lookup");
}

#[test]
fn a_mission_that_fails_closes_the_task_as_an_error_with_the_reason_and_the_branch() {
    let world = World::new();
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let mut script = Script::new(&world);
    script.outcome = RunOutcome::Failed { phase: Some("build".into()), why: FailReason::CheckFailed { check: "tests".into() } };
    run_to_the_end(&world, &world.config(), &planner, &script);

    let calls = world.calls();
    let closing = calls.iter().find(|c| c.closes_task()).unwrap();
    assert_eq!(closing.after("--state"), Some("error"));
    let result = closing.after("--result").unwrap();
    assert!(result.starts_with("Run failed at build: check tests failed. Took 4.0s, $0.50.\nRun: run_fake1\nBranch: nk/run_fake1"), "{result}");
    let result_message = world.sends().pop().unwrap();
    assert_eq!(result_message, result);
}

#[test]
fn a_runner_that_fails_without_a_summary_closes_the_task_as_an_error() {
    let world = World::new();
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let mut script = Script::new(&world);
    script.fail_with = Some("the run log could not be written".into());
    run_to_the_end(&world, &world.config(), &planner, &script);

    let calls = world.calls();
    let closing = calls.iter().find(|c| c.closes_task()).unwrap();
    assert_eq!(closing.after("--state"), Some("error"));
    assert_eq!(closing.after("--result"), Some("The run could not finish: the run log could not be written."));
    assert_eq!(world.state().get("task_1").unwrap(), None, "closed in Nanika, so forgotten");
}

#[test]
fn a_nika_outage_in_the_middle_is_retried_and_the_task_still_finishes() {
    let world = World::new();
    // The first `send` and the two calls after it fail; the fourth try works.
    world.set("outage", "3");
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    let driven = run_to_the_end(&world, &world.config(), &planner, &script);
    assert_eq!(driven.result, Ok(()));

    assert_eq!(planner.goals().len(), 1, "planned once, not again after the outage");
    assert_eq!(script.runs.load(Ordering::SeqCst), 1);
    assert_eq!(world.sends().iter().filter(|s| s.starts_with("The plan for ")).count(), 1, "the plan was posted once");
    assert!(world.calls().iter().any(|c| c.closes_task() && c.after("--state") == Some("done")));
    assert_eq!(std::fs::read_to_string(world.dir.path().join("outage")).unwrap().trim(), "0", "all three refusals were used up by retries");
}

#[test]
fn a_nika_program_that_is_missing_never_crashes_the_loop() {
    let dir = TempDir::new().unwrap();
    let mut config = ServeConfig::new(dir.path().join("no-such-crew"), "nk", dir.path().join("state.json"));
    config.poll_interval = Duration::from_millis(10);
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let planner = Planner::new(vec![]);
    let script = Script::in_dir(dir.path());
    let failures = || log.lock().unwrap().iter().filter(|l| l.starts_with("nika tasks failed")).count();
    let result = std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            serve(&config, &|r, c| planner.call(r, c), &|rep, gate| script.build(rep, gate), &|l| log.lock().unwrap().push(l.to_string()), &cancel)
        });
        let started = Instant::now();
        while failures() < 3 && started.elapsed() < crate::fakenika::LONG {
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap()
    });
    assert_eq!(result, Ok(()));
    assert!(failures() >= 3, "the loop kept polling after each failure");
}

#[test]
fn a_planner_that_fails_ends_the_task_with_the_reason() {
    let world = World::new();
    let planner = Planner::new(vec![Err(Fault::invalid("the planner could not parse its own reply"))]);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);
    assert_eq!(world.sends()[0], "I could not make a plan: the planner could not parse its own reply. Nothing was run.");
    let calls = world.calls();
    assert_eq!(calls.iter().find(|c| c.closes_task()).and_then(|c| c.after("--state")), Some("error"));
    assert!(!calls.iter().any(|c| c.verb() == "ask"), "nobody is asked about a plan that does not exist");
    assert_eq!(script.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn a_task_left_working_with_a_recorded_run_is_reported_interrupted_with_the_resume_command() {
    let world = World::new();
    world.set_task("working", "mem_joan", "Add the parser");
    world.state().update("task_1", |e| e.run = Some("run_old".into())).unwrap();
    let planner = Planner::new(vec![]);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);

    let calls = world.calls();
    let verbs: Vec<&str> = calls.iter().map(Call::verb).take(4).collect();
    assert_eq!(verbs, ["tasks", "send", "task", "state"]);
    assert!(calls[1].args[2].ends_with("To pick it up, run: nk resume run_old"), "{}", calls[1].args[2]);
    assert_eq!(calls[2].args, ["task", "task_1", "--state", "error", "--result", "interrupted; resume with: nk resume run_old"]);
    assert!(planner.goals().is_empty(), "nothing is planned or run again");
    assert_eq!(script.runs.load(Ordering::SeqCst), 0);
    assert_eq!(world.state().get("task_1").unwrap(), None);
}

#[test]
fn a_task_left_working_before_any_run_started_is_also_closed_and_not_planned_again() {
    let world = World::new();
    world.set_task("working", "mem_joan", "Add the parser");
    let planner = Planner::new(vec![]);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);
    assert_eq!(world.sends()[0], "I was stopped before the run started, so nothing was changed. Ask again if you still want it.");
    assert!(planner.goals().is_empty());
}

#[test]
fn a_new_task_that_the_state_file_already_knows_is_not_planned_twice() {
    let world = World::new();
    world.state().update("task_1", |e| e.run = Some("run_old".into())).unwrap();
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    let driven = drive(&world, &world.config(), &planner, &script, |calls| calls.iter().filter(|c| c.verb() == "tasks").count() >= 4);
    assert_eq!(driven.result, Ok(()));
    assert!(planner.goals().is_empty());
    assert!(!world.verbs().contains(&"members".to_string()), "the task was passed over without a look at members");
}

#[test]
fn a_close_that_nika_refused_is_finished_on_the_next_poll() {
    let world = World::new();
    world.set_task("working", "mem_joan", "Add the parser");
    world.state().update("task_1", |e| e.closing = Some(crate::state::Closing { state: "done".into(), result: "all good".into() })).unwrap();
    let planner = Planner::new(vec![]);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);
    let calls = world.calls();
    assert_eq!(calls[1].args, ["task", "task_1", "--state", "done", "--result", "all good"]);
    assert!(!world.sends().iter().any(|s| s.contains("stopped")), "no interrupted message for a task that had finished");
    assert_eq!(world.state().get("task_1").unwrap(), None);
}

#[test]
fn stopping_the_loop_during_planning_cancels_the_task_and_asks_nobody() {
    let world = World::new();
    let planner = Planner::hanging();
    let script = Script::new(&world);
    let driven = drive(&world, &world.config(), &planner, &script, |_| !planner.goals().is_empty());
    assert_eq!(driven.result, Ok(()));

    let calls = world.calls();
    let closing = calls.iter().find(|c| c.closes_task()).unwrap();
    assert_eq!(closing.after("--state"), Some("cancelled"));
    assert_eq!(world.sends(), ["I was stopped before the run started. Nothing was run."]);
    assert!(!calls.iter().any(|c| c.verb() == "ask"));
    assert_eq!(script.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn stopping_the_loop_during_the_approval_question_withdraws_it_and_cancels_the_task() {
    let world = World::new();
    world.set("answers", ""); // the fake `nika ask` waits for ever
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    let pid_file = world.dir.path().join("pid");
    let driven = drive(&world, &world.config(), &planner, &script, |_| pid_file.exists());
    assert_eq!(driven.result, Ok(()));

    let calls = world.calls();
    assert!(calls.iter().any(|c| c.args == ["approvals", "withdraw", "apr_1"]), "{calls:#?}");
    let closing = calls.iter().find(|c| c.closes_task()).unwrap();
    assert_eq!(closing.after("--state"), Some("cancelled"));
    assert!(world.sends().iter().any(|s| s == "I was stopped before the run started. Nothing was run."), "{:?}", world.sends());
    assert_eq!(script.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn the_run_id_is_remembered_while_the_run_is_going_and_stopping_closes_the_task_as_cancelled() {
    let world = World::new();
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let mut script = Script::new(&world);
    script.outcome = RunOutcome::Cancelled;
    script.hold_until_cancel = true;
    let driven = drive(&world, &world.config(), &planner, &script, |_| {
        world.state().get("task_1").ok().flatten().and_then(|entry| entry.run).as_deref() == Some("run_fake1")
    });
    assert_eq!(driven.result, Ok(()));

    // Remembered the moment the run's first event arrived (the wait above proves it was there
    // while the run was still holding), and forgotten once the task was closed.
    let calls = world.calls();
    let closing = calls.iter().find(|c| c.closes_task()).unwrap();
    assert_eq!(closing.after("--state"), Some("cancelled"));
    assert!(closing.after("--result").unwrap().starts_with("Run cancelled."), "{:?}", closing.args);
    assert_eq!(world.state().get("task_1").unwrap(), None);
}

#[test]
fn a_question_the_mission_asks_goes_to_the_task_thread_through_the_nika_gate() {
    let world = World::new();
    world.set("answers", "run\ntry again\n");
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let mut script = Script::new(&world);
    script.mid_run_ask = Some(HumanAsk { ask_id: "a1".into(), title: "Phase build is out of attempts".into(), detail: String::new(), options: vec!["try again".into(), "stop".into()] });
    run_to_the_end(&world, &world.config(), &planner, &script);

    assert_eq!(*script.asked_answers.lock().unwrap(), ["try again"]);
    let asks: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "ask").collect();
    assert_eq!(asks.len(), 2);
    assert_eq!(
        asks[1].args,
        ["ask", "\"Add the parser\": Phase build is out of attempts", "--kind", "question", "--options", "try again,stop", "--channel", "chan_1", "--thread", "msg_root", "--wait"]
    );
}

#[test]
fn a_state_file_that_cannot_be_read_stops_the_loop_before_it_touches_nika() {
    let world = World::new();
    std::fs::write(world.dir.path().join("serve-state.json"), "{broken").unwrap();
    let cancel = CancelToken::new();
    let planner = Planner::new(vec![]);
    let script = Script::new(&world);
    let result = serve(&world.config(), &|r, c| planner.call(r, c), &|rep, gate| script.build(rep, gate), &|_| {}, &cancel);
    assert_eq!(result.err().map(|f| f.kind), Some(FaultKind::Invalid));
    assert!(world.calls().is_empty());
}

#[test]
fn an_agent_nika_does_not_know_is_a_fatal_setup_error() {
    let world = World::new();
    let mut config = world.config();
    config.agent = "ghost".into();
    let cancel = CancelToken::new();
    let planner = Planner::new(vec![]);
    let script = Script::new(&world);
    let result = serve(&config, &|r, c| planner.call(r, c), &|rep, gate| script.build(rep, gate), &|_| {}, &cancel);
    let fault = result.err().unwrap();
    assert!(fault.message.contains("no member named ghost"), "{}", fault.message);
}

#[test]
fn the_config_debug_output_hides_the_token() {
    let mut config = ServeConfig::new("crew", "nk", "state.json");
    config.token = Some("tok-secret".into());
    let shown = format!("{config:?}");
    assert!(!shown.contains("tok-secret"), "{shown}");
    assert!(shown.contains("***"), "{shown}");
}

#[test]
fn uploading_is_on_by_default() {
    assert!(ServeConfig::new("crew", "nk", "state.json").upload);
}

#[test]
fn a_run_is_created_on_the_server_for_its_task_in_its_thread_and_its_events_are_appended() {
    let world = World::new();
    let mut config = world.config();
    config.upload = true;
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    let driven = run_to_the_end(&world, &config, &planner, &script);
    assert_eq!(driven.result, Ok(()));

    let calls = world.calls();
    let creates: Vec<&Call> = calls.iter().filter(|c| c.verb() == "run" && c.args.get(1).map(String::as_str) == Some("create")).collect();
    assert_eq!(creates.len(), 1, "{calls:#?}");
    // The fake runner stamps its first event at 2,000 ms.
    assert_eq!(
        creates[0].args,
        ["run", "create", "--id", "run_fake1", "--title", "Add the parser", "--started-at", "2000", "--task", "task_1", "--channel", "chan_1", "--thread", "msg_root"]
    );
    assert!(calls.iter().any(|c| c.args == ["run", "append", "run_fake1"]), "the events were sent: {calls:#?}");
    let created = calls.iter().position(|c| c.verb() == "run").unwrap();
    let closed = calls.iter().position(Call::closes_task).unwrap();
    assert!(created < closed, "everything is uploaded before the task is closed");
}

#[test]
fn the_end_of_a_served_run_reaches_the_server_even_though_the_thread_is_told_once() {
    let world = World::new();
    let mut config = world.config();
    config.upload = true;
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    run_to_the_end(&world, &config, &planner, &script);

    // All five events of the fake run, in order, the last one being how the run ended: the
    // server reads its state and finish time from that event.
    let raw = std::fs::read_to_string(world.dir.path().join("appended.log")).unwrap_or_default();
    let events: Vec<serde_json::Value> = raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap_or(0)).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5], "{raw}");
    assert_eq!(events[4]["type"], "run_finished");
    assert_eq!(events[4]["outcome"]["outcome"], "accepted");
    // The thread still hears the end once: the loop's closing message, not the link's.
    assert_eq!(world.sends().iter().filter(|s| s.starts_with("Run accepted.")).count(), 1, "{:?}", world.sends());
}

#[test]
fn with_uploading_off_in_the_settings_no_run_command_is_made() {
    let world = World::new();
    let planner = Planner::new(vec![Ok(plan("m", &[]))]);
    let script = Script::new(&world);
    run_to_the_end(&world, &world.config(), &planner, &script);
    assert!(!world.verbs().contains(&"run".to_string()), "{:?}", world.verbs());
}
