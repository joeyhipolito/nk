//! Tests for the loop, using scripted fakes for every part. No real processes.

mod after_tests;
mod ask_rest_tests;
mod ask_rest2_tests;
mod base_tests;
mod baseline_tests;
mod budget_tests;
mod head_tests;
mod phase_base_tests;
mod pointer_tests;
mod proof_tests;
mod resume_tests;
mod review_access_tests;
mod rest_tests;
mod runtime_failure_tests;
mod cost_switch_tests;
mod cost_switch_effect_tests;
mod effort_log_tests;
mod room_wait_note_tests;
mod check_place_tests;
mod check_before_work_tests;
mod review_of_fix_tests;

use super::*;
use nk_core::{
    AttemptResult, Change, CheckResult, CheckSpec, Event, EventKind, FailReason, Fault, FaultKind, HumanAnswer, HumanAsk,
    Level, PhaseId, PhaseKind, PhaseOutcome, PhaseSpec, RunOutcome, Usage, WorkRequest, WorkerExit, Workspace,
};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

// ---------------------------------------------------------------- fakes

/// Keeps every event in memory, numbering them like the real log.
struct Recorder {
    events: Mutex<Vec<Event>>,
    /// Refuse every emit once this many events have been written.
    fail_after: Option<usize>,
}

impl EventSink for Recorder {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut events = self.events.lock().unwrap();
        if self.fail_after.is_some_and(|n| events.len() >= n) {
            return Err(Fault::io("disk full"));
        }
        let event = Event {
            seq: events.len() as u64 + 1,
            at_ms: now_ms(),
            run: RunId::from("run_test"),
            phase: phase.cloned(),
            attempt,
            kind,
        };
        events.push(event.clone());
        Ok(event)
    }
}

/// One scripted worker run.
struct Step {
    exit: WorkerExit,
    cost: Option<f64>,
    /// The worker's final message.
    text: String,
    /// Written to `.nk/review.json` in the workdir, as test code run by a reviewer could write it. The engine never reads
    /// the file: only the final message is a verdict.
    verdict: Option<String>,
    fault: Option<Fault>,
    /// Cancels the run's token while "running".
    cancel_now: bool,
    /// Cancels the run's token by name while "running", as a stop from Nanika does.
    cancel_by: Option<&'static str>,
    /// The session id the worker's result carries.
    session: Option<String>,
}

impl Step {
    fn done() -> Self {
        Self {
            exit: WorkerExit::Completed,
            cost: Some(0.5),
            text: "done".into(),
            verdict: None,
            fault: None,
            cancel_now: false,
            cancel_by: None,
            session: None,
        }
    }
    fn crash(detail: &str) -> Self {
        Self { exit: WorkerExit::Crashed { exit_code: Some(1), detail: detail.into() }, ..Self::done() }
    }
    /// A reviewer whose final message is the verdict `json` alone. (It once wrote `.nk/review.json`; that file is no
    /// longer read.)
    fn verdict(json: &str) -> Self {
        Self { text: json.into(), ..Self::done() }
    }
    /// A reviewer that gives its verdict only in its final message.
    fn says(text: &str) -> Self {
        Self { text: text.into(), ..Self::done() }
    }
    fn fault(fault: Fault) -> Self {
        Self { fault: Some(fault), ..Self::done() }
    }
    fn cancelling() -> Self {
        Self { exit: WorkerExit::Cancelled, cancel_now: true, ..Self::done() }
    }
    /// A worker that is stopped by somebody with a name while it runs.
    fn stopped_by(who: &'static str) -> Self {
        Self { exit: WorkerExit::Cancelled, cancel_by: Some(who), ..Self::done() }
    }
}

/// Answers each phase from its own queue of steps; a phase with no steps left just finishes.
#[derive(Default)]
struct ScriptWorker {
    steps: Mutex<HashMap<String, VecDeque<Step>>>,
    requests: Mutex<Vec<WorkRequest>>,
}

impl ScriptWorker {
    fn script(&self, phase: &str, steps: Vec<Step>) {
        self.steps.lock().unwrap().insert(phase.to_string(), steps.into());
    }
    fn requests_for(&self, phase: &str) -> Vec<WorkRequest> {
        self.requests.lock().unwrap().iter().filter(|r| r.phase.as_str() == phase).cloned().collect()
    }
    /// The tier of every run of `phase`, in order.
    fn tiers_for(&self, phase: &str) -> Vec<Tier> {
        self.requests_for(phase).iter().map(|r| r.tier).collect()
    }
}

impl Worker for ScriptWorker {
    fn run(&self, request: &WorkRequest, _sink: &dyn EventSink, cancel: &CancelToken) -> Outcome<AttemptResult> {
        self.requests.lock().unwrap().push(request.clone());
        let step = self.steps.lock().unwrap().get_mut(request.phase.as_str()).and_then(VecDeque::pop_front);
        let step = step.unwrap_or_else(Step::done);
        if let Some(fault) = step.fault {
            return Err(fault);
        }
        if step.cancel_now {
            cancel.cancel();
        }
        if let Some(who) = step.cancel_by {
            cancel.cancel_by(who);
        }
        if let Some(json) = step.verdict {
            let dir = request.workdir.join(".nk");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("review.json"), json).unwrap();
        }
        let usage = Usage { cost_usd: step.cost, ..Usage::default() };
        Ok(AttemptResult { exit: step.exit, usage, session: step.session, final_text: step.text })
    }
}

struct FakeWorkspaces {
    path: PathBuf,
    /// Whether `record` finds a change to commit.
    changes: AtomicBool,
    /// Whether the workspace is a plain folder (a mission with no repo): an empty branch.
    plain_folder: AtomicBool,
    prepare_fault: Option<Fault>,
    released: Mutex<Vec<bool>>,
    /// What each call to `discard_changes` answers, in order. With none left it answers
    /// `Ok(false)`: nothing was thrown away.
    discards: Mutex<VecDeque<Outcome<bool>>>,
    /// How many times `discard_changes` was called.
    discard_calls: AtomicUsize,
    /// What `tracked_changed` answers, in order; `Ok(false)` when nothing is scripted.
    tracked: Mutex<VecDeque<Outcome<bool>>>,
    /// When set, every `record` fails with this fault (a refused workspace).
    record_fault: Mutex<Option<Fault>>,
}

impl Workspaces for FakeWorkspaces {
    fn prepare(&self, _run: &RunId, _spec: &MissionSpec) -> Outcome<Workspace> {
        match &self.prepare_fault {
            Some(fault) => Err(fault.clone()),
            None if self.plain_folder.load(Ordering::SeqCst) => {
                Ok(Workspace { path: self.path.clone(), branch: String::new(), base_commit: String::new() })
            }
            None => Ok(Workspace { path: self.path.clone(), branch: "nk/test".into(), base_commit: "base123".into() }),
        }
    }
    fn record(&self, _workspace: &Workspace, _message: &str) -> Outcome<Option<Change>> {
        if let Some(fault) = self.record_fault.lock().unwrap().clone() {
            return Err(fault);
        }
        let change = Change { commit: "c0ffee".into(), files_changed: 2, insertions: 5, deletions: 1 };
        Ok(self.changes.load(Ordering::SeqCst).then_some(change))
    }
    fn release(&self, _workspace: &Workspace, discard: bool) -> Outcome<()> {
        self.released.lock().unwrap().push(discard);
        Ok(())
    }
    fn discard_changes(&self, _workspace: &Workspace) -> Outcome<bool> {
        self.discard_calls.fetch_add(1, Ordering::SeqCst);
        self.discards.lock().unwrap().pop_front().unwrap_or(Ok(false))
    }
    fn tracked_changed(&self, _workspace: &Workspace) -> Outcome<bool> {
        self.tracked.lock().unwrap().pop_front().unwrap_or(Ok(false))
    }
}

/// Passes every check unless a result is scripted for its name.
#[derive(Default)]
struct FakeChecker {
    script: Mutex<HashMap<String, VecDeque<Outcome<CheckResult>>>>,
}

fn passing() -> CheckResult {
    CheckResult { passed: true, exit_code: Some(0), duration_ms: 5, timed_out: false, output_tail: "ok".into(), place: None, notes: Vec::new() }
}

fn failing(tail: &str) -> CheckResult {
    CheckResult { passed: false, exit_code: Some(1), duration_ms: 5, timed_out: false, output_tail: tail.into(), place: None, notes: Vec::new() }
}

impl FakeChecker {
    fn script(&self, check: &str, results: Vec<Outcome<CheckResult>>) {
        self.script.lock().unwrap().insert(check.to_string(), results.into());
    }
}

impl Checker for FakeChecker {
    fn run(&self, check: &CheckSpec, _workdir: &Path, _cancel: &CancelToken) -> Outcome<CheckResult> {
        let next = self.script.lock().unwrap().get_mut(&check.name).and_then(VecDeque::pop_front);
        next.unwrap_or_else(|| Ok(passing()))
    }
}

/// Answers each question from a queue of answers; with none left it says "stop".
#[derive(Default)]
struct FakeGate {
    answers: Mutex<VecDeque<Outcome<String>>>,
    asks: Mutex<Vec<HumanAsk>>,
}

impl HumanGate for FakeGate {
    fn ask(&self, _run: &RunId, ask: &HumanAsk, _cancel: &CancelToken) -> Outcome<HumanAnswer> {
        self.asks.lock().unwrap().push(ask.clone());
        let next = self.answers.lock().unwrap().pop_front().unwrap_or_else(|| Ok("stop".to_string()));
        next.map(|answer| HumanAnswer { ask_id: ask.ask_id.clone(), answer, by: "joan".into() })
    }
}

// ---------------------------------------------------------------- harness

struct Harness {
    dir: tempfile::TempDir,
    sink: Arc<Recorder>,
    worker: Arc<ScriptWorker>,
    workspaces: Arc<FakeWorkspaces>,
    checker: Arc<FakeChecker>,
    gate: Arc<FakeGate>,
    with_gate: bool,
    policy: Policy,
}

impl Harness {
    fn new() -> Self {
        Self::build(None, None, false)
    }

    fn build(fail_after: Option<usize>, prepare_fault: Option<Fault>, changes: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let workspaces = FakeWorkspaces {
            path,
            changes: AtomicBool::new(changes),
            plain_folder: AtomicBool::new(false),
            prepare_fault,
            released: Mutex::default(),
            discards: Mutex::default(),
            discard_calls: AtomicUsize::new(0),
            tracked: Mutex::new(VecDeque::new()),
            record_fault: Mutex::new(None),
        };
        Self {
            dir,
            sink: Arc::new(Recorder { events: Mutex::default(), fail_after }),
            worker: Arc::default(),
            workspaces: Arc::new(workspaces),
            checker: Arc::default(),
            gate: Arc::default(),
            with_gate: false,
            // The tests of the earlier rounds pin exact event sequences and script the checker
            // once per attempt, so they run without a baseline. The baseline has its own tests.
            policy: Policy { baseline: Baseline::Off, ..Policy::default() },
        }
    }

    fn with_gate(mut self, answers: &[&str]) -> Self {
        self.with_gate = true;
        *self.gate.answers.lock().unwrap() = answers.iter().map(|a| Ok(a.to_string())).collect();
        self
    }

    /// Makes the workspace a plain folder, as for a mission with no repo.
    fn plain_folder(self) -> Self {
        self.workspaces.plain_folder.store(true, Ordering::SeqCst);
        self
    }

    /// Scripts what each call to `discard_changes` answers, in order of calling.
    fn script_discards(&self, answers: Vec<Outcome<bool>>) {
        *self.workspaces.discards.lock().unwrap() = answers.into();
    }

    /// How many times `discard_changes` has been called.
    fn discard_calls(&self) -> usize {
        self.workspaces.discard_calls.load(Ordering::SeqCst)
    }

    /// An engine over this harness's fakes that writes to `sink`.
    fn engine(&self, sink: Arc<dyn EventSink>) -> Engine {
        let log = self.dir.path().join("events.jsonl");
        let gate: Option<Arc<dyn HumanGate>> = if self.with_gate { Some(self.gate.clone()) } else { None };
        Engine::new(EngineParts {
            worker: self.worker.clone(),
            workspaces: self.workspaces.clone(),
            checker: self.checker.clone(),
            gate,
            sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
            policy: self.policy.clone(),
            personas: Box::new(|name| (name == "builder").then(|| "You build carefully.".to_string())),
        })
    }

    fn run_with(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        self.engine(self.sink.clone()).run(spec, cancel)
    }

    fn run(&self, spec: &MissionSpec) -> RunSummary {
        self.run_with(spec, &CancelToken::new()).unwrap()
    }

    fn events(&self) -> Vec<Event> {
        self.sink.events.lock().unwrap().clone()
    }

    /// The event kinds in order, each as `type` or `type:phase`.
    fn seq(&self) -> Vec<String> {
        self.events().iter().map(label).collect()
    }

    /// The blockers and warnings of every `ReviewFinished` event, in order.
    fn verdicts(&self) -> Vec<(Vec<String>, Vec<String>)> {
        self.events()
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::ReviewFinished { blockers, warnings, .. } => Some((blockers, warnings)),
                _ => None,
            })
            .collect()
    }
}

fn label(event: &Event) -> String {
    let kind = serde_json::to_value(&event.kind).unwrap();
    let name = kind["type"].as_str().unwrap().to_string();
    match &event.phase {
        Some(phase) => format!("{name}:{phase}"),
        None => name,
    }
}

fn check(name: &str) -> CheckSpec {
    CheckSpec { name: name.into(), argv: vec!["true".into()], timeout_secs: 10 }
}

fn phase(id: &str, kind: PhaseKind, deps: &[&str]) -> PhaseSpec {
    PhaseSpec {
        id: id.into(),
        kind,
        objective: format!("do {id}"),
        persona: None,
        skills: vec![],
        depends: deps.iter().map(|d| PhaseId::from(*d)).collect(),
        runtime: None,
        tier: None,
        checks: if kind == PhaseKind::Work { vec![check("tests")] } else { vec![] },
        max_attempts: None,
        timeout_secs: None,
    }
}

fn work(id: &str, deps: &[&str]) -> PhaseSpec {
    phase(id, PhaseKind::Work, deps)
}

fn review(id: &str, deps: &[&str]) -> PhaseSpec {
    phase(id, PhaseKind::Review, deps)
}

fn mission(phases: Vec<PhaseSpec>) -> MissionSpec {
    MissionSpec { title: "Test mission".into(), repo: None, base: None, allow_unchecked: false, phases }
}

fn build_and_review() -> MissionSpec {
    mission(vec![work("build", &[]), review("review", &["build"])])
}

fn finished_outcomes(events: &[Event]) -> Vec<(String, PhaseOutcome)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::PhaseFinished { outcome } => Some((e.phase.clone().unwrap().to_string(), outcome.clone())),
            _ => None,
        })
        .collect()
}

const CLEAN: &str = r#"{"blockers": [], "warnings": []}"#;
const BLOCKED: &str = r#"{"blockers": ["missing tests"], "warnings": ["style"]}"#;

fn check_failed(name: &str) -> FailReason {
    FailReason::CheckFailed { check: name.into() }
}

fn review_blocked(blockers: &[&str]) -> FailReason {
    FailReason::ReviewBlocked { blockers: blockers.iter().map(|b| b.to_string()).collect() }
}

// ---------------------------------------------------------------- the loop

#[test]
fn two_phases_that_pass_give_an_accepted_run_with_the_exact_event_sequence() {
    let h = Harness::new();
    let summary = h.run(&mission(vec![work("plan", &[]), work("build", &["plan"])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(summary.attempts, 2);
    assert_eq!(summary.cost_usd, Some(1.0));
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:plan",
            "attempt_started:plan",
            "attempt_finished:plan",
            "check_started:plan",
            "check_finished:plan",
            "phase_finished:plan",
            "phase_started:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    assert_eq!(*h.workspaces.released.lock().unwrap(), [false], "released once, without discarding");
    let seqs: Vec<u64> = h.events().iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=15).collect::<Vec<u64>>());
}

#[test]
fn a_recorded_change_is_reported_after_the_attempt_and_before_the_checks() {
    let h = Harness::build(None, None, true);
    h.run(&mission(vec![work("build", &[])]));
    let seq = h.seq();
    let change = seq.iter().position(|s| s == "change_recorded:build").unwrap();
    let attempt_finished = seq.iter().position(|s| s == "attempt_finished:build").unwrap();
    let first_check = seq.iter().position(|s| s == "check_started:build").unwrap();
    assert!(attempt_finished < change && change < first_check, "{seq:?}");
}

#[test]
fn a_failed_check_retries_one_tier_up_and_tells_the_next_attempt_what_failed() {
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(failing("1 test failed: parse_empty")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(summary.attempts, 2);
    let requests = h.worker.requests_for("build");
    assert_eq!(requests.iter().map(|r| r.tier).collect::<Vec<_>>(), [Tier::Work, Tier::Think]);
    assert_eq!(requests.iter().map(|r| r.attempt).collect::<Vec<_>>(), [1, 2]);
    assert!(!requests[0].prompt.contains("What failed last time"));
    assert!(requests[1].prompt.contains("What failed last time"));
    assert!(requests[1].prompt.contains("`tests` failed"));
    assert!(requests[1].prompt.contains("1 test failed: parse_empty"));
    assert_eq!(requests[1].model, "claude-opus-5-5");
    let seq = h.seq();
    assert_eq!(
        &seq[2..12],
        [
            "phase_started:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
        ]
    );
}

#[test]
fn checks_run_in_order_and_stop_at_the_first_failure() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.checks = vec![check("fmt"), check("tests"), check("lint")];
    p.max_attempts = Some(1);
    h.checker.script("tests", vec![Ok(failing("boom"))]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    let started: Vec<String> = h
        .events()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::CheckStarted { check, .. } => Some(check.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(started, ["fmt", "tests"], "lint never ran");
}

#[test]
fn out_of_attempts_without_a_gate_fails_with_the_last_reason() {
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(failing("a")), Ok(failing("b")), Ok(failing("c"))]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.attempts, 3);
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert!(!h.seq().iter().any(|s| s.starts_with("human_")));
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think, Tier::Apex]);
}

#[test]
fn out_of_attempts_with_a_gate_that_says_try_again_gets_a_fresh_round() {
    let h = Harness::new().with_gate(&["try again"]);
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.checker.script("tests", vec![Ok(failing("nope")), Ok(passing())]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let seq = h.seq();
    assert!(seq.contains(&"human_asked:build".to_string()));
    assert!(seq.contains(&"human_answered:build".to_string()));
    let asks = h.gate.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].options, ["try again", "stop"]);
    assert!(asks[0].detail.contains("nope"));
    assert_eq!(h.worker.requests_for("build").iter().map(|r| r.attempt).collect::<Vec<_>>(), [1, 2]);
}

#[test]
fn out_of_attempts_with_a_gate_that_says_stop_rejects_the_phase_by_name() {
    let h = Harness::new().with_gate(&["stop"]);
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.checker.script("tests", vec![Ok(failing("nope"))]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Rejected { by: "joan".into() } }
    );
    assert_eq!(h.worker.requests_for("build").len(), 1);
}

#[test]
fn a_crashed_worker_is_a_failed_attempt_and_skips_the_checks() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.worker.script("build", vec![Step::crash("segfault")]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::WorkerFailed { detail: "segfault".into() } }
    );
    assert!(!h.seq().iter().any(|s| s.starts_with("check_")));
}

#[test]
fn a_timed_out_worker_fails_the_phase_with_timed_out() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.worker.script("build", vec![Step { exit: WorkerExit::TimedOut, ..Step::done() }]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: FailReason::TimedOut });
}

#[test]
fn an_unchecked_work_phase_fails_unless_the_mission_allows_it() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.checks.clear();
    let summary = h.run(&mission(vec![p.clone()]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Unchecked });
    assert!(h.worker.requests_for("build").is_empty(), "no worker was run");

    let h = Harness::new();
    let mut spec = mission(vec![p]);
    spec.allow_unchecked = true;
    assert_eq!(h.run(&spec).outcome, RunOutcome::Accepted);
}

// ---------------------------------------------------------------- standing rules

#[test]
fn every_work_prompt_carries_the_standing_rules_naming_the_workspace_folder() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.max_attempts = Some(2);
    h.checker.script("tests", vec![Ok(failing("nope")), Ok(passing())]);
    h.run(&mission(vec![p]));
    let folder = h.dir.path().display().to_string();
    for request in h.worker.requests_for("build") {
        let (_, rules) = request.prompt.split_once("## Standing rules").expect("the rules are in every attempt");
        assert!(rules.contains(&format!("`{folder}`")), "the workspace folder is named: {rules}");
        assert!(rules.contains("change nothing outside it"), "{rules}");
        assert!(rules.contains("Do not commit, push, switch branches, open pull requests or change git config."));
        assert!(rules.contains("Run the acceptance checks before you finish"));
        assert!(rules.contains("Nobody can answer questions."));
        assert!(rules.contains("End with a short summary"));
    }
}

#[test]
fn a_rework_and_a_retried_review_carry_the_standing_rules_too() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    h.run(&build_and_review());
    for request in h.worker.requests.lock().unwrap().iter() {
        assert!(request.prompt.contains("## Standing rules"), "{} attempt {}", request.phase, request.attempt);
    }
    let reviews = h.worker.requests_for("review");
    assert!(reviews[0].prompt.contains("Change no file"));
    assert!(reviews[0].prompt.contains("run no command that changes anything"));
    assert!(!reviews[0].prompt.contains("End with a short summary"), "reviews end with their verdict instead");
}

// ---------------------------------------------------------------- a mission with no repo

#[test]
fn a_mission_with_no_repo_keeps_its_folder_and_says_where_the_files_are() {
    let h = Harness::new().plain_folder();
    std::fs::write(h.dir.path().join("hello.txt"), "hi").unwrap();
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(h.workspaces.released.lock().unwrap().is_empty(), "release was never called");
    assert!(h.dir.path().join("hello.txt").exists());

    let seq = h.seq();
    assert_eq!(&seq[seq.len() - 3..], ["phase_finished:build", "note", "run_finished"]);
    let note = &h.events()[seq.len() - 2];
    let EventKind::Note { level, message } = &note.kind else { panic!("not a note: {note:?}") };
    assert_eq!(*level, Level::Info);
    assert!(message.contains(&h.dir.path().display().to_string()), "{message}");
    assert!(message.contains("no repository"), "{message}");
}

#[test]
fn a_failed_mission_with_no_repo_keeps_its_folder_too() {
    let h = Harness::new().plain_folder();
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.checker.script("tests", vec![Ok(failing("nope"))]);
    let summary = h.run(&mission(vec![p]));
    assert!(matches!(summary.outcome, RunOutcome::Failed { .. }));
    assert!(h.workspaces.released.lock().unwrap().is_empty());
    assert!(h.seq().contains(&"note".to_string()));
}

#[test]
fn a_cancelled_mission_with_no_repo_keeps_its_folder_too() {
    let h = Harness::new().plain_folder();
    h.worker.script("build", vec![Step::cancelling()]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert!(h.workspaces.released.lock().unwrap().is_empty());
}

#[test]
fn a_mission_with_no_repo_whose_log_fails_still_does_not_release_the_folder() {
    let h = Harness::build(Some(5), None, false).plain_folder();
    let result = h.run_with(&mission(vec![work("a", &[])]), &CancelToken::new());
    assert_eq!(result.unwrap_err(), Fault::io("disk full"));
    assert!(h.workspaces.released.lock().unwrap().is_empty());
}

#[test]
fn a_mission_with_a_repo_still_releases_its_workspace_and_says_nothing_about_a_folder() {
    let h = Harness::new();
    h.run(&mission(vec![work("build", &[])]));
    assert_eq!(*h.workspaces.released.lock().unwrap(), [false]);
    assert!(!h.seq().contains(&"note".to_string()));
}

// ---------------------------------------------------------------- reviews

#[test]
fn a_review_with_no_blockers_passes_and_runs_read_only() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(
        &h.seq()[8..],
        [
            "phase_started:review",
            "attempt_started:review",
            "attempt_finished:review",
            "review_finished:review",
            "phase_finished:review",
            "run_finished",
        ]
    );
    let requests = h.worker.requests_for("review");
    assert!(!requests[0].may_write);
    assert!(!requests[0].prompt.contains("review.json"), "no prompt offers a verdict file");
    assert!(requests[0].prompt.contains("END your final message with one JSON object"));
    assert!(requests[0].prompt.contains("git diff base123"));
    assert!(requests[0].prompt.contains("What earlier phases did"));
    assert!(!h.dir.path().join(".nk/review.json").exists(), "the verdict is cleaned up");
}

#[test]
fn no_review_prompt_offers_a_verdict_file_not_even_on_a_retry() {
    let h = Harness::new();
    // First run: no verdict anywhere, so the retry prompt says why. Second run: a good verdict.
    h.worker.script("review", vec![Step::done(), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let requests = h.worker.requests_for("review");
    assert_eq!(requests.len(), 2);
    assert!(requests[1].prompt.contains("previous verdict could not be used"));
    for request in &requests {
        for gone in ["review.json", ".nk", "verdict file"] {
            assert!(!request.prompt.contains(gone), "attempt {} mentions {gone:?}: {}", request.attempt, request.prompt);
        }
    }
}

#[test]
fn a_retry_after_a_reviewer_changed_files_does_not_offer_a_verdict_file_either() {
    let h = Harness::new();
    h.script_discards(vec![Ok(false), Ok(true), Ok(false)]);
    h.worker.script("review", vec![Step::says(CLEAN), Step::says(CLEAN)]);
    h.run(&build_and_review());
    for request in h.worker.requests_for("review") {
        assert!(!request.prompt.contains("review.json"), "{}", request.prompt);
    }
}

#[test]
fn a_broken_verdict_file_is_ignored_and_never_named_in_the_retry_prompt() {
    let h = Harness::new();
    h.worker.script("review", vec![Step { verdict: Some("{".into()), ..Step::done() }, Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(!h.worker.requests_for("review")[1].prompt.contains("review.json"), "a file is not looked at, so it is not reported");
}

#[test]
fn review_blockers_send_the_work_back_once_on_the_same_tier_and_a_clean_second_review_passes() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(summary.attempts, 4);
    assert_eq!(
        &h.seq()[8..],
        [
            "phase_started:review",
            "attempt_started:review",
            "attempt_finished:review",
            "review_finished:review",
            "phase_started:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
            "attempt_started:review",
            "attempt_finished:review",
            "review_finished:review",
            "phase_finished:review",
            "run_finished",
        ]
    );
    let rework = &h.worker.requests_for("build")[1];
    assert_eq!(rework.attempt, 2, "attempt numbers keep counting for the phase");
    assert_eq!(rework.tier, Tier::Work, "the first rework stays on the tier the work passed on");
    assert_eq!(h.worker.requests_for("build")[0].tier, Tier::Work);
    assert!(rework.prompt.contains("missing tests"));
    assert!(rework.may_write);
}

#[test]
fn the_first_rework_stays_on_the_tier_the_work_passed_on_even_when_that_was_a_climbed_tier() {
    let h = Harness::new();
    // The work passes only on its second attempt, which is on Think. The rework then starts on Think.
    h.checker.script("tests", vec![Ok(failing("first try")), Ok(passing()), Ok(passing())]);
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think, Tier::Think]);
}

#[test]
fn only_a_later_rework_round_for_the_same_review_goes_one_tier_up() {
    let mut h = Harness::new();
    h.policy.review_rounds = 2;
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    // First run, rework round 1 (same tier), rework round 2 (one tier up).
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Work, Tier::Think]);
    // The reviewer itself does not climb between rounds.
    assert_eq!(h.worker.tiers_for("review"), [Tier::Work, Tier::Work, Tier::Work]);
}

#[test]
fn failed_attempts_inside_a_rework_still_climb() {
    let h = Harness::new();
    // build passes; the rework's first attempt fails its check, its second passes.
    h.checker.script("tests", vec![Ok(passing()), Ok(failing("rework broke it")), Ok(passing())]);
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Work, Tier::Think]);
    let retry = &h.worker.requests_for("build")[2];
    assert!(retry.prompt.contains("rework broke it"));
    assert!(retry.prompt.contains("missing tests"), "the blockers stay in the prompt of every rework attempt");
}

#[test]
fn blockers_never_fixed_with_a_gate_that_accepts_pass_with_a_warning_note() {
    let mut h = Harness::new().with_gate(&["accept anyway"]);
    h.policy.review_rounds = 1;
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let seq = h.seq();
    let tail = &seq[seq.len() - 5..];
    assert_eq!(
        tail,
        ["human_asked:review", "human_answered:review", "note:review", "phase_finished:review", "run_finished"]
    );
    let asks = h.gate.asks.lock().unwrap().clone();
    assert_eq!(asks[0].options, ["accept anyway", "stop"]);
    assert!(asks[0].detail.contains("missing tests"));
    let warned = h.events().iter().any(|e| matches!(&e.kind, EventKind::Note { level: Level::Warn, .. }));
    assert!(warned);
}

#[test]
fn blockers_never_fixed_with_a_gate_that_stops_fail_the_review_as_rejected() {
    let mut h = Harness::new().with_gate(&["stop"]);
    h.policy.review_rounds = 1;
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED)]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: FailReason::Rejected { by: "joan".into() } }
    );
}

#[test]
fn blockers_never_fixed_with_no_gate_fail_closed_as_review_blocked() {
    let mut h = Harness::new();
    h.policy.review_rounds = 2;
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(BLOCKED)]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["missing tests"]) }
    );
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Work, Tier::Think], "the first run plus two reworks");
    assert_eq!(h.worker.requests_for("review").len(), 3);
}

#[test]
fn a_review_nobody_can_read_is_retried_once_then_fails_as_unreadable() {
    let h = Harness::new();
    // The reviewer finishes but gives no verdict anywhere, then writes a broken file.
    h.worker.script("review", vec![Step::done(), Step::verdict("not json")]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable });
    let requests = h.worker.requests_for("review");
    assert_eq!(requests.len(), 2);
    assert!(requests[1].prompt.contains("previous verdict could not be used"));
    assert!(!h.seq().iter().any(|s| s.starts_with("review_finished")));
}

#[test]
fn a_verdict_without_a_blockers_list_is_unreadable_not_a_pass() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict("{}"), Step::verdict(r#"{"warnings": []}"#)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable });
}

#[test]
fn an_unreadable_first_review_is_forgiven_when_the_retry_writes_a_good_verdict() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::done(), Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
}

#[test]
fn a_crashed_reviewer_fails_the_review_instead_of_passing_it() {
    let h = Harness::new();
    // Even a verdict on disk or in the message is not trusted from a reviewer that crashed.
    let crash = || Step { verdict: Some(CLEAN.into()), text: CLEAN.into(), ..Step::crash("died") };
    h.worker.script("review", vec![crash(), crash()]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: FailReason::WorkerFailed { detail: "died".into() } }
    );
}

#[test]
fn a_stale_verdict_from_before_is_deleted_and_never_read() {
    let h = Harness::new();
    std::fs::create_dir_all(h.dir.path().join(".nk")).unwrap();
    std::fs::write(h.dir.path().join(".nk/review.json"), CLEAN).unwrap();
    // The reviewer gives no verdict, so only the stale clean file could pass it.
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable });
}

#[test]
fn a_verdict_given_only_in_the_final_message_is_read() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::says("Nothing blocks this.\n\n{\"blockers\": [], \"warnings\": [\"rename x\"]}")]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.verdicts(), [(vec![], vec!["rename x".to_string()])]);
    assert_eq!(h.worker.requests_for("review").len(), 1, "no retry was needed");
}

#[test]
fn a_verdict_in_a_code_fence_after_prose_is_read_and_its_blockers_count() {
    let mut h = Harness::new();
    h.policy.review_rounds = 0;
    let message = "I went through the diff and {some braces} appear in prose.\n\n\
                   My verdict:\n\n```json\n{\"blockers\": [\"no tests\"], \"warnings\": []}\n```\n";
    h.worker.script("review", vec![Step::says(message)]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["no tests"]) }
    );
    assert_eq!(h.verdicts(), [(vec!["no tests".to_string()], vec![])]);
}

/// A `.nk/review.json` that test code planted says pass, the reviewer's final message has a blocker: blocked.
#[test]
fn when_the_file_and_the_final_message_disagree_the_final_message_wins() {
    let mut h = Harness::new();
    h.policy.review_rounds = 0;
    h.worker.script("review", vec![Step { verdict: Some(CLEAN.into()), text: BLOCKED.into(), ..Step::done() }]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["missing tests"]) },
        "a planted file that says pass passed a review whose reviewer found a blocker"
    );

    // The file says blocked, the message says clean: clean (the file is not a verdict in either direction).
    let mut h = Harness::new();
    h.policy.review_rounds = 0;
    h.worker.script("review", vec![Step { verdict: Some(BLOCKED.into()), text: CLEAN.into(), ..Step::done() }]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
}

/// A file that says pass is no verdict at all when the message has none.
#[test]
fn a_planted_file_that_says_pass_cannot_stand_in_for_a_verdict_the_reviewer_did_not_give() {
    let h = Harness::new();
    let planted = || Step { verdict: Some(CLEAN.into()), text: "I could not finish.".into(), ..Step::done() };
    h.worker.script("review", vec![planted(), planted()]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable });
}

/// A workspace whose git pointer was changed ends the phase on the first attempt, with the reason, and no worker
/// runs on that workspace again.
#[test]
fn a_workspace_whose_git_pointer_was_changed_fails_the_phase_at_once_and_is_not_retried() {
    let h = Harness::new();
    let refusal = "the workspace's git pointer was changed during the attempt; nothing was recorded (.git was rewritten)";
    *h.workspaces.record_fault.lock().unwrap() = Some(Fault::invalid(refusal));
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Internal { detail: refusal.into() } }
    );
    assert_eq!(h.worker.requests_for("build").len(), 1, "a second attempt ran on a refused workspace");
    assert!(h.worker.requests_for("review").is_empty());
    assert_eq!(summary.attempts, 1);
}

/// The refusal ends the phase even when the worker also crashed (the crash must not hide it).
#[test]
fn a_changed_pointer_ends_the_phase_even_when_the_worker_crashed_too() {
    let h = Harness::new();
    let refusal = "the workspace's git pointer was changed during the attempt; nothing was recorded (commondir was rewritten)";
    *h.workspaces.record_fault.lock().unwrap() = Some(Fault::invalid(refusal));
    h.worker.script("build", vec![Step::crash("died")]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Internal { detail: refusal.into() } }
    );
    assert_eq!(h.worker.requests_for("build").len(), 1);
}

#[test]
fn a_broken_file_falls_back_to_the_final_message() {
    let h = Harness::new();
    h.worker.script("review", vec![Step { verdict: Some("{".into()), text: CLEAN.into(), ..Step::done() }]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
}

#[test]
fn a_final_message_with_an_unrelated_json_object_and_no_verdict_is_unreadable() {
    let h = Harness::new();
    let message = "Reviewed 3 files: {\"files\": 3, \"ok\": true}. Looks fine to me.";
    h.worker.script("review", vec![Step::says(message), Step::says(message)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable });
    assert_eq!(h.worker.requests_for("review").len(), 2, "one retry, then fail");
    assert!(h.verdicts().is_empty());
}

#[test]
fn a_verdict_followed_by_an_unrelated_json_object_is_still_found() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::says("{\"blockers\": []}\n{\"summary\": \"all good\"}")]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
}

#[test]
fn a_rework_that_cannot_pass_its_checks_fails_the_work_phase_and_the_review() {
    let mut h = Harness::new();
    h.policy.max_attempts = 1;
    h.worker.script("review", vec![Step::verdict(BLOCKED)]);
    h.checker.script("tests", vec![Ok(passing()), Ok(failing("still broken"))]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert_eq!(
        finished_outcomes(&h.events()),
        [
            ("build".to_string(), PhaseOutcome::Passed),
            ("build".to_string(), PhaseOutcome::Failed { why: check_failed("tests") }),
            (
                "review".to_string(),
                PhaseOutcome::Failed { why: FailReason::DependencyFailed { phase: "build".into() } }
            ),
        ]
    );
}

// ---------------------------------------------------------------- skipping, cancel, faults

#[test]
fn a_phase_whose_dependency_failed_is_skipped_while_independent_phases_still_run() {
    let h = Harness::new();
    let mut a = work("a", &[]);
    a.max_attempts = Some(1);
    h.checker.script("tests", vec![Ok(failing("broken"))]);
    let summary = h.run(&mission(vec![a, work("b", &["a"]), work("c", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("a".into()), why: check_failed("tests") });
    let seq = h.seq();
    assert!(seq.contains(&"phase_skipped:b".to_string()));
    assert!(!seq.contains(&"phase_started:b".to_string()));
    assert!(seq.contains(&"phase_finished:c".to_string()));
    let skipped = h.events().into_iter().find(|e| matches!(e.kind, EventKind::PhaseSkipped { .. })).unwrap();
    assert_eq!(skipped.kind, EventKind::PhaseSkipped { why: FailReason::DependencyFailed { phase: "a".into() } });
    assert!(h.worker.requests_for("b").is_empty());
}

#[test]
fn cancelling_mid_phase_finishes_the_phase_and_the_run_as_cancelled() {
    let h = Harness::new();
    h.worker.script("a", vec![Step::cancelling()]);
    let summary = h.run(&mission(vec![work("a", &[]), work("b", &["a"])]));
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:a",
            "attempt_started:a",
            "attempt_finished:a",
            "phase_finished:a",
            "run_finished",
        ]
    );
    assert_eq!(finished_outcomes(&h.events()), [("a".to_string(), PhaseOutcome::Failed { why: FailReason::Cancelled })]);
    assert_eq!(*h.workspaces.released.lock().unwrap(), [false]);
}

#[test]
fn a_run_cancelled_before_it_starts_never_makes_a_workspace() {
    let h = Harness::new();
    let cancel = CancelToken::new();
    cancel.cancel();
    let summary = h.run_with(&mission(vec![work("a", &[])]), &cancel).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert_eq!(h.seq(), ["run_started", "run_finished"]);
    assert!(h.workspaces.released.lock().unwrap().is_empty());
}

#[test]
fn a_run_stopped_by_name_says_who_once_just_before_its_end() {
    let h = Harness::new();
    h.worker.script("a", vec![Step::stopped_by("@joan in Nanika")]);
    let summary = h.run(&mission(vec![work("a", &[]), work("b", &["a"])]));
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:a",
            "attempt_started:a",
            "attempt_finished:a",
            "phase_finished:a",
            "cancel_requested",
            "run_finished",
        ]
    );
    let named: Vec<String> = h
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::CancelRequested { by } => Some(by),
            _ => None,
        })
        .collect();
    assert_eq!(named, ["@joan in Nanika"]);
}

#[test]
fn a_run_stopped_by_name_before_it_starts_says_who_and_a_plain_cancel_names_nobody() {
    let h = Harness::new();
    let cancel = CancelToken::new();
    cancel.cancel_by("@joan in Nanika");
    let summary = h.run_with(&mission(vec![work("a", &[])]), &cancel).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert_eq!(h.seq(), ["run_started", "cancel_requested", "run_finished"]);

    // The loop's own stop cancels the token above the run's, with no name: the run is
    // cancelled and names nobody.
    let h = Harness::new();
    let above = CancelToken::new();
    let run_token = above.child();
    above.cancel();
    let summary = h.run_with(&mission(vec![work("a", &[])]), &run_token).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert_eq!(h.seq(), ["run_started", "run_finished"]);
}

#[test]
fn a_gate_cancelled_while_asking_cancels_the_run() {
    let h = Harness::new().with_gate(&[]);
    h.gate.answers.lock().unwrap().push_back(Err(Fault::new(FaultKind::Cancelled, "cancelled")));
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.checker.script("tests", vec![Ok(failing("nope"))]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
}

#[test]
fn a_gate_that_fails_is_treated_as_no_gate_and_the_phase_fails() {
    let h = Harness::new().with_gate(&[]);
    h.gate.answers.lock().unwrap().push_back(Err(Fault::io("crew is down")));
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.checker.script("tests", vec![Ok(failing("nope"))]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    let error = h.events().iter().any(|e| matches!(&e.kind, EventKind::Note { level: Level::Error, .. }));
    assert!(error);
}

#[test]
fn a_fault_from_the_worker_becomes_an_error_note_and_a_failed_attempt() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.worker.script("build", vec![Step::fault(Fault::io("claude would not start"))]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed {
            phase: Some("build".into()),
            why: FailReason::WorkerFailed { detail: "claude would not start".into() }
        }
    );
    assert_eq!(summary.cost_usd, None, "an attempt with no report has no known cost");
    assert_eq!(
        &h.seq()[2..],
        [
            "phase_started:build",
            "attempt_started:build",
            "note:build",
            "attempt_finished:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    let error = h.events().iter().any(|e| matches!(&e.kind, EventKind::Note { level: Level::Error, .. }));
    assert!(error);
}

#[test]
fn a_fault_from_the_checker_is_a_failed_check_not_a_green_one() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.checker.script("tests", vec![Err(Fault::invalid("empty argv"))]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    let finished = h.events().into_iter().find_map(|e| match e.kind {
        EventKind::CheckFinished { passed, output_tail, .. } => Some((passed, output_tail)),
        _ => None,
    });
    assert_eq!(finished, Some((false, "empty argv".to_string())));
}

#[test]
fn a_fault_preparing_the_workspace_fails_the_run_without_running_anything() {
    let h = Harness::build(None, Some(Fault::invalid("not a git repository")), false);
    let summary = h.run(&mission(vec![work("a", &[])]));
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: None, why: FailReason::Internal { detail: "not a git repository".into() } }
    );
    assert_eq!(h.seq(), ["run_started", "note", "run_finished"]);
    assert!(h.worker.requests.lock().unwrap().is_empty());
}

#[test]
fn a_failing_sink_stops_the_run_and_returns_its_fault() {
    let h = Harness::build(Some(5), None, false);
    let result = h.run_with(&mission(vec![work("a", &[])]), &CancelToken::new());
    assert_eq!(result.unwrap_err(), Fault::io("disk full"));
    assert_eq!(*h.workspaces.released.lock().unwrap(), [false], "the workspace is still released");
}

#[test]
fn cost_is_summed_over_every_attempt_and_is_none_when_any_attempt_reports_none() {
    let h = Harness::new();
    h.worker.script("a", vec![Step { cost: Some(0.25), ..Step::done() }]);
    h.worker.script("b", vec![Step { cost: Some(1.5), ..Step::done() }]);
    let summary = h.run(&mission(vec![work("a", &[]), work("b", &["a"])]));
    assert_eq!(summary.cost_usd, Some(1.75));
    assert_eq!(summary.attempts, 2);

    let h = Harness::new();
    h.worker.script("a", vec![Step { cost: Some(0.25), ..Step::done() }]);
    h.worker.script("b", vec![Step { cost: None, ..Step::done() }]);
    let summary = h.run(&mission(vec![work("a", &[]), work("b", &["a"])]));
    assert_eq!(summary.cost_usd, None);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
}

#[test]
fn the_summary_carries_the_log_path_and_the_prompts_carry_persona_and_earlier_work() {
    let h = Harness::new();
    h.worker.script("plan", vec![Step::says("the plan is X")]);
    let mut b = work("build", &["plan"]);
    b.persona = Some("builder".into());
    let summary = h.run(&mission(vec![work("plan", &[]), b]));
    assert_eq!(summary.log_path, h.dir.path().join("events.jsonl"));
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("You build carefully."));
    assert!(prompt.contains("the plan is X"));
    assert!(prompt.contains("# Mission: Test mission"));
}

#[test]
fn phase_settings_override_the_policy_defaults() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.runtime = Some(Runtime::Codex);
    p.tier = Some(Tier::Think);
    p.timeout_secs = Some(42);
    h.run(&mission(vec![p]));
    let request = &h.worker.requests_for("build")[0];
    assert_eq!(request.runtime, Runtime::Codex);
    assert_eq!(request.tier, Tier::Think);
    assert_eq!(request.timeout, Duration::from_secs(42));
    assert_eq!(request.model, Policy::default().model(Runtime::Codex, Tier::Think));
}

#[test]
fn run_ids_differ_between_runs_of_one_engine() {
    let h = Harness::new();
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker: h.checker.clone(),
        gate: None,
        sinks: Box::new(|_| Err(Fault::io("unused"))),
        policy: Policy::default(),
        personas: Box::new(|_| None),
    });
    assert_ne!(engine.next_run_id(), engine.next_run_id());
}

// ---------------------------------------------------------------- prompts and verdicts

fn input(phase: &PhaseSpec) -> PromptInput<'_> {
    PromptInput {
        mission_title: "Ship it",
        phase,
        persona: None,
        earlier: &[],
        last_failure: None,
        blockers: &[],
        base_commit: "",
        workdir: Path::new("/work/space"),
        baseline: &[],
        unevidenced: &[],
        review_rules: None,
    }
}

#[test]
fn a_bare_work_prompt_has_the_title_the_objective_the_checks_and_the_rules_only() {
    let p = work("build", &[]);
    let text = build_prompt(&input(&p));
    assert!(text.starts_with("# Mission: Ship it"));
    assert!(text.contains("## Your phase: build\n\ndo build"));
    assert!(text.contains("- tests: `true`"));
    assert!(text.contains("## Standing rules"));
    for absent in ["## Your role", "What earlier phases did", "What failed last time", "blockers", ".nk/review.json"] {
        assert!(!text.contains(absent), "unexpected section {absent}");
    }
}

#[test]
fn a_prompt_carries_persona_skills_earlier_work_failure_and_blockers() {
    let mut p = work("build", &["plan"]);
    p.skills = vec!["golang-cli".into(), "impeccable".into()];
    let earlier = vec![(PhaseId::from("plan"), "x".repeat(5000))];
    let blockers = vec!["no tests".to_string()];
    let text = build_prompt(&PromptInput {
        persona: Some("  You are a careful engineer.  "),
        earlier: &earlier,
        last_failure: Some("Check `tests` failed"),
        blockers: &blockers,
        ..input(&p)
    });
    assert!(text.contains("## Your role\n\nYou are a careful engineer.\n"));
    assert!(text.contains("Skills to use: golang-cli, impeccable"));
    assert!(text.contains("### plan"));
    assert!(text.contains("[cut]"), "earlier text is cut");
    assert!(text.len() < 4000, "5000 characters of earlier text were cut down: {}", text.len());
    assert!(text.contains("## What failed last time\n\nCheck `tests` failed"));
    assert!(text.contains("## Review blockers you must fix"));
    assert!(text.contains("- no tests"));
}

#[test]
fn a_review_prompt_asks_for_the_verdict_at_the_end_of_the_message_and_offers_no_file() {
    let p = review("review", &["build"]);
    let text = build_prompt(&PromptInput { base_commit: "abc123", ..input(&p) });
    assert!(text.contains("END your final message with one JSON object, and nothing after it:"));
    assert!(text.contains("\"blockers\""));
    assert!(text.contains("\"warnings\""));
    assert!(text.contains("git diff abc123"));
    assert!(text.contains("Do not change any file."));
    for gone in ["review.json", ".nk", "may also write", "the file is used", "except your verdict"] {
        assert!(!text.contains(gone), "a review prompt must not mention {gone:?}: {text}");
    }
    assert!(!text.contains("Acceptance checks"));
}

#[test]
fn cutting_text_respects_character_boundaries() {
    use crate::prompt::cut;
    assert_eq!(cut("héllo", 10), "héllo");
    assert_eq!(cut("héllo", 2), "hé… [cut]");
    assert_eq!(cut("日本語のテキスト", 3), "日本語… [cut]");
}

#[test]
fn verdict_files_parse_and_bad_ones_say_why() {
    let ok = parse_review_verdict(r#"{"blockers": ["a"], "warnings": ["b"]}"#).unwrap();
    assert_eq!(ok, ReviewVerdict { blockers: vec!["a".into()], warnings: vec!["b".into()] });
    let no_warnings = parse_review_verdict(r#"{"blockers": []}"#).unwrap();
    assert_eq!(no_warnings, ReviewVerdict::default());
    for bad in ["", "  \n", "{}", "[]", "not json", r#"{"blockers": "none"}"#, r#"{"blockers": [1]}"#] {
        assert!(parse_review_verdict(bad).is_err(), "{bad:?} must not read as a verdict");
    }
}

fn verdict(blockers: &[&str], warnings: &[&str]) -> ReviewVerdict {
    ReviewVerdict {
        blockers: blockers.iter().map(|b| b.to_string()).collect(),
        warnings: warnings.iter().map(|w| w.to_string()).collect(),
    }
}

#[test]
fn a_verdict_is_found_alone_after_prose_and_inside_a_fence() {
    assert_eq!(find_verdict_in_text(r#"{"blockers": ["a"]}"#), Ok(verdict(&["a"], &[])));
    assert_eq!(
        find_verdict_in_text("Looks good.\n\n{\"blockers\": [], \"warnings\": [\"w\"]}\n"),
        Ok(verdict(&[], &["w"]))
    );
    let fenced = "Verdict:\n```json\n{\n  \"blockers\": [\"x\", \"y\"],\n  \"warnings\": []\n}\n```\nThanks.";
    assert_eq!(find_verdict_in_text(fenced), Ok(verdict(&["x", "y"], &[])));
}

#[test]
fn the_last_verdict_object_wins_over_earlier_drafts() {
    let text = "Draft: {\"blockers\": []}\n\nOn reflection: {\"blockers\": [\"real problem\"]}";
    assert_eq!(find_verdict_in_text(text), Ok(verdict(&["real problem"], &[])));
}

#[test]
fn stray_braces_and_unrelated_objects_are_skipped() {
    let text = "Use {braces} like {this: not json} and {\"files\": 2}. {\"blockers\": [\"b\"]} {\"done\": true} }{";
    assert_eq!(find_verdict_in_text(text), Ok(verdict(&["b"], &[])));
}

#[test]
fn text_without_a_top_level_verdict_has_no_verdict() {
    for text in [
        "",
        "all fine",
        "{\"files\": 3}",
        "{\"blockers\": \"none\"}",
        "{\"blockers\": null}",
        "{\"result\": {\"blockers\": []}}",
        "{\"blockers\": [",
    ] {
        assert!(find_verdict_in_text(text).is_err(), "{text:?} must not read as a verdict");
    }
}

#[test]
fn a_malformed_last_verdict_is_an_error_not_a_fallback_to_an_earlier_draft() {
    let text = "{\"blockers\": []} then {\"blockers\": [1, 2]}";
    let err = find_verdict_in_text(text).unwrap_err();
    assert!(err.contains("malformed"), "{err}");
}

#[test]
fn review_rounds_zero_ends_at_first_blocked_review() {
    let mut h = Harness::new();
    h.policy.review_rounds = 0;
    h.worker.script("review", vec![Step::verdict(BLOCKED)]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["missing tests"]) }
    );
    assert_eq!(h.worker.requests_for("build").len(), 1, "no rework");
    assert_eq!(h.worker.requests_for("review").len(), 1, "no second review");
}

#[test]
fn review_rounds_default_still_sends_back_twice() {
    let h = Harness::new();
    assert_eq!(h.policy.review_rounds, 2);
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(BLOCKED)]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["missing tests"]) }
    );
    assert_eq!(h.worker.requests_for("build").len(), 3, "the first run plus two reworks");
    assert_eq!(h.worker.requests_for("review").len(), 3);
}
