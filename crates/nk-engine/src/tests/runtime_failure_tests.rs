//! A worker that could not start is the runtime's fault, not the model's.
//!
//! Run `run_01a1e72c72b7-00b0bf00`: every attempt of a Codex phase crashed within seconds with no
//! tokens spent, and the ladder climbed work, think, apex on the same dead runtime before it asked
//! "out of attempts". An attempt that ends before the worker produced anything (no text, no tool
//! call, no tokens) must not climb: the phase stops there and asks once.

use super::*;

const SWITCH_TO_CLAUDE: &str = "use Claude workers for this run";
const SWITCH_TO_CODEX: &str = "use Codex workers for this run";

/// A worker that died before it did anything: no text, no tokens, no cost reported.
fn no_start(detail: &str) -> Step {
    Step { exit: WorkerExit::Crashed { exit_code: Some(1), detail: detail.into() }, cost: None, text: String::new(), ..Step::done() }
}

fn on(id: &str, runtime: Runtime, deps: &[&str]) -> PhaseSpec {
    PhaseSpec { runtime: Some(runtime), ..work(id, deps) }
}

/// A harness whose policy says which runtimes are installed.
fn harness(installed: &[Runtime], answers: &[&str]) -> Harness {
    let mut h = Harness::new();
    h.policy.installed = installed.to_vec();
    h.with_gate(answers)
}

fn runtimes_for(h: &Harness, phase: &str) -> Vec<Runtime> {
    h.worker.requests_for(phase).iter().map(|r| r.runtime).collect()
}

fn asked(h: &Harness) -> Vec<HumanAsk> {
    h.gate.asks.lock().unwrap().clone()
}

const BOTH: [Runtime; 2] = [Runtime::Claude, Runtime::Codex];

#[test]
fn an_attempt_that_produced_nothing_does_not_climb_and_the_phase_asks_once() {
    let h = harness(&BOTH, &["stop"]);
    h.worker.script("build", vec![no_start("the output ended without a final result (exit code 1); stderr: sandbox-exec: execvp() failed\nError: thread/start failed")]);
    let summary = h.run(&mission(vec![on("build", Runtime::Codex, &[])]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Rejected { by: "joan".into() } });
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work], "no second attempt, so no climb");
    let asks = asked(&h);
    assert_eq!(asks.len(), 1, "asked once: {asks:?}");
    assert_eq!(asks[0].title, "The Codex worker could not start");
    assert_eq!(asks[0].options, [SWITCH_TO_CLAUDE, "try again", "stop"]);
    assert!(asks[0].detail.starts_with("the output ended without a final result (exit code 1); stderr: sandbox-exec: execvp() failed"), "{}", asks[0].detail);
    assert!(!asks[0].detail.contains("Error: thread/start failed"), "only the first line of the reason: {}", asks[0].detail);
    assert!(asks[0].detail.contains("`build`"), "it says which phase waits: {}", asks[0].detail);
}

#[test]
fn the_other_runtime_is_offered_only_when_it_is_there() {
    let h = harness(&[Runtime::Codex], &["stop"]);
    h.worker.script("build", vec![no_start("died")]);
    h.run(&mission(vec![on("build", Runtime::Codex, &[])]));
    assert_eq!(asked(&h)[0].options, ["try again", "stop"], "Claude is not installed: nothing to switch to");

    let h = harness(&[], &["stop"]);
    h.worker.script("build", vec![no_start("died")]);
    h.run(&mission(vec![on("build", Runtime::Codex, &[])]));
    assert_eq!(asked(&h)[0].options, ["try again", "stop"]);
}

#[test]
fn the_same_the_other_way_round_for_a_claude_worker() {
    let h = harness(&BOTH, &["stop"]);
    h.worker.script("build", vec![no_start("claude would not start")]);
    h.run(&mission(vec![work("build", &[])]));
    let asks = asked(&h);
    assert_eq!(asks[0].title, "The Claude worker could not start");
    assert_eq!(asks[0].options, [SWITCH_TO_CODEX, "try again", "stop"]);
    // The question is one the engine can name for a client that says more of it.
    let about = question_about(&asks[0]);
    assert_eq!(about.map(|q| (q.kind, q.about)), Some((QuestionKind::WorkerStart, "attempts")));
}

#[test]
fn use_claude_workers_switches_this_phase_and_every_phase_after_it_without_climbing() {
    let h = harness(&BOTH, &[SWITCH_TO_CLAUDE]);
    h.worker.script("a", vec![no_start("died"), Step::done()]);
    let summary = h.run(&mission(vec![on("a", Runtime::Codex, &[]), on("b", Runtime::Codex, &["a"])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(runtimes_for(&h, "a"), [Runtime::Codex, Runtime::Claude]);
    assert_eq!(h.worker.tiers_for("a"), [Tier::Work, Tier::Work], "the second attempt is on the same tier");
    assert_eq!(runtimes_for(&h, "b"), [Runtime::Claude], "the rest of the run switched, though the plan pinned Codex");
    assert_eq!(asked(&h).len(), 1);
    // The attempt events say which runtime each attempt ran on.
    let started: Vec<Runtime> = h.events().iter().filter_map(|e| match &e.kind {
        EventKind::AttemptStarted { runtime, .. } => Some(*runtime),
        _ => None,
    }).collect();
    assert_eq!(started, [Runtime::Codex, Runtime::Claude, Runtime::Claude]);
    // The person's choice is in the log, once, in words.
    let said = h.events().iter().any(|e| matches!(&e.kind, EventKind::Note { message, .. } if message.contains("joan") && message.contains("Claude workers")));
    assert!(said, "{:?}", h.seq());
}

#[test]
fn try_again_starts_the_same_worker_once_more_on_the_same_tier_and_the_runtime_stays() {
    let h = harness(&BOTH, &["try again"]);
    h.worker.script("a", vec![no_start("died"), Step::done()]);
    let summary = h.run(&mission(vec![on("a", Runtime::Codex, &[]), on("b", Runtime::Codex, &["a"])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(runtimes_for(&h, "a"), [Runtime::Codex, Runtime::Codex]);
    assert_eq!(h.worker.tiers_for("a"), [Tier::Work, Tier::Work]);
    assert_eq!(runtimes_for(&h, "b"), [Runtime::Codex]);
}

#[test]
fn an_attempt_that_could_not_start_does_not_use_up_the_phases_attempts() {
    // Two attempts allowed: one that could not start, then one more; the person asked for it, so it is not the last.
    let h = harness(&BOTH, &["try again"]);
    let mut p = on("a", Runtime::Codex, &[]);
    p.max_attempts = Some(1);
    h.worker.script("a", vec![no_start("died"), Step::done()]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Accepted, "{:?}", h.seq());
}

#[test]
fn with_nobody_to_ask_the_phase_stops_at_the_first_attempt_that_could_not_start() {
    let h = Harness::new();
    h.worker.script("build", vec![no_start("claude would not start"), Step::done()]);
    let summary = h.run(&mission(vec![on("build", Runtime::Codex, &[])]));
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::WorkerFailed { detail: "claude would not start".into() } }
    );
    assert_eq!(h.worker.requests_for("build").len(), 1, "a worker that is certain to die again is not started again");
}

#[test]
fn a_worker_that_faults_before_it_runs_could_not_start_either() {
    let h = harness(&BOTH, &["stop"]);
    h.worker.script("build", vec![Step::fault(Fault::io("cannot start codex: No such file or directory"))]);
    h.run(&mission(vec![on("build", Runtime::Codex, &[])]));
    let asks = asked(&h);
    assert_eq!(asks[0].title, "The Codex worker could not start");
    assert!(asks[0].detail.starts_with("cannot start codex: No such file or directory"), "{}", asks[0].detail);
}

/// A worker that does something (a tool call) and then dies with nothing in its result.
struct SpeaksThenDies {
    tiers: Mutex<Vec<Tier>>,
}

impl Worker for SpeaksThenDies {
    fn run(&self, request: &WorkRequest, sink: &dyn EventSink, _cancel: &CancelToken) -> Outcome<AttemptResult> {
        self.tiers.lock().unwrap().push(request.tier);
        let call = EventKind::ToolCall { call_id: "1".into(), tool: "Bash".into(), summary: "ls".into() };
        sink.emit(Some(&request.phase), Some(request.attempt), call)?;
        let exit = WorkerExit::Crashed { exit_code: Some(1), detail: "killed".into() };
        Ok(AttemptResult { exit, usage: Usage::default(), session: None, final_text: String::new() })
    }
}

#[test]
fn an_attempt_that_produced_anything_still_climbs_as_before() {
    // A tool call and nothing else in its result.
    let h = harness(&BOTH, &[]);
    let worker = Arc::new(SpeaksThenDies { tiers: Mutex::default() });
    let log = h.dir.path().join("events.jsonl");
    let sink = h.sink.clone();
    let engine = Engine::new(EngineParts {
        worker: worker.clone(),
        workspaces: h.workspaces.clone(),
        checker: h.checker.clone(),
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    let mut p = on("build", Runtime::Codex, &[]);
    p.max_attempts = Some(2);
    engine.run(&mission(vec![p]), &CancelToken::new()).unwrap();
    assert_eq!(*worker.tiers.lock().unwrap(), [Tier::Work, Tier::Think], "it did something, so the next attempt climbs");
    assert!(asked(&h).is_empty(), "no start question for a worker that started");

    // Text in the result, tokens in the usage, a cost: each is something produced.
    for step in [
        Step { text: "I tried".into(), cost: None, ..Step::crash("died") },
        Step { cost: Some(0.01), text: String::new(), ..Step::crash("died") },
    ] {
        let h = harness(&BOTH, &[]);
        let mut p = on("build", Runtime::Codex, &[]);
        p.max_attempts = Some(2);
        h.worker.script("build", vec![step, Step::done()]);
        let summary = h.run(&mission(vec![p]));
        assert_eq!(summary.outcome, RunOutcome::Accepted);
        assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think]);
        assert!(asked(&h).is_empty());
    }
}

#[test]
fn a_timeout_is_not_a_worker_that_could_not_start() {
    let h = harness(&BOTH, &[]);
    let mut p = on("build", Runtime::Codex, &[]);
    p.max_attempts = Some(2);
    h.worker.script("build", vec![Step { exit: WorkerExit::TimedOut, cost: None, text: String::new(), ..Step::done() }, Step::done()]);
    h.run(&mission(vec![p]));
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think]);
    assert!(asked(&h).is_empty());
}

#[test]
fn a_reviewer_that_could_not_start_asks_too_and_does_not_climb() {
    let h = harness(&BOTH, &["try again"]);
    let mut r = review("review", &["build"]);
    r.runtime = Some(Runtime::Codex);
    h.worker.script("review", vec![no_start("died"), Step::says(CLEAN)]);
    let summary = h.run(&mission(vec![work("build", &[]), r]));
    assert_eq!(summary.outcome, RunOutcome::Accepted, "{:?}", h.seq());
    assert_eq!(h.worker.tiers_for("review"), [Tier::Work, Tier::Work]);
    assert_eq!(asked(&h)[0].title, "The Codex worker could not start");

    let h = harness(&BOTH, &[SWITCH_TO_CLAUDE]);
    let mut r = review("review", &["build"]);
    r.runtime = Some(Runtime::Codex);
    h.worker.script("review", vec![no_start("died"), Step::says(CLEAN)]);
    let summary = h.run(&mission(vec![work("build", &[]), r]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(runtimes_for(&h, "review"), [Runtime::Codex, Runtime::Claude]);
}

// ------------------------------------------------------------------ carried on after a rest

/// A gate that answers once, then asks the token to rest (the run is left at its next boundary with the answer recorded);
/// or, with no answer, does not wait at all (the question stays open).
struct Resting {
    answer: Option<&'static str>,
    asks: Mutex<Vec<HumanAsk>>,
}

impl HumanGate for Resting {
    fn ask(&self, _run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
        self.asks.lock().unwrap().push(ask.clone());
        cancel.rest();
        match self.answer {
            Some(answer) => Ok(HumanAnswer { ask_id: ask.ask_id.clone(), answer: answer.into(), by: "joan".into() }),
            None => Err(Fault::new(FaultKind::Cancelled, "the run rests on its question")),
        }
    }
}

fn rest_engine(h: &Harness, gate: Arc<dyn HumanGate>) -> Engine {
    ask_rest_tests::engine_with(h, h.sink.clone(), gate)
}

#[test]
fn a_run_that_rested_on_the_question_asks_it_again_with_its_answers_and_carries_on_as_if_answered_at_once() {
    let mut h = Harness::new();
    h.policy.installed = BOTH.to_vec();
    h.worker.script("build", vec![no_start("died"), Step::done()]);
    let spec = mission(vec![on("build", Runtime::Codex, &[])]);
    let gate = Arc::new(Resting { answer: None, asks: Mutex::default() });
    let first = rest_engine(&h, gate.clone()).run(&spec, &CancelToken::new()).unwrap();
    assert_eq!(first.outcome, RunOutcome::Cancelled, "at rest");
    assert_eq!(gate.asks.lock().unwrap().len(), 1);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work]);

    let h = h.with_gate(&[SWITCH_TO_CLAUDE]);
    let (result, events) = ask_rest_tests::carry_on(&h);
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    let asks = asked(&h);
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].title, "The Codex worker could not start", "asked again as the question it was");
    assert_eq!(asks[0].options, [SWITCH_TO_CLAUDE, "try again", "stop"], "with all its answers");
    assert_eq!(runtimes_for(&h, "build"), [Runtime::Codex, Runtime::Claude]);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Work], "the carried-on attempt did not climb");
    assert!(events.iter().any(|e| matches!(e.kind, EventKind::RunFinished { outcome: RunOutcome::Accepted })));
}

#[test]
fn a_switch_that_was_answered_before_the_run_rested_holds_after_it_is_carried_on() {
    let mut h = Harness::new();
    h.policy.installed = BOTH.to_vec();
    h.worker.script("a", vec![no_start("died"), Step::done()]);
    let spec = mission(vec![on("a", Runtime::Codex, &[]), on("b", Runtime::Codex, &["a"])]);
    let gate = Arc::new(Resting { answer: Some(SWITCH_TO_CLAUDE), asks: Mutex::default() });
    let first = rest_engine(&h, gate).run(&spec, &CancelToken::new()).unwrap();
    assert_eq!(first.outcome, RunOutcome::Cancelled, "the rest is taken at the boundary after the answer");
    assert_eq!(h.worker.requests_for("a").len(), 1, "nothing started after the answer");

    let h = h.with_gate(&[]);
    let (result, _) = ask_rest_tests::carry_on(&h);
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(runtimes_for(&h, "a"), [Runtime::Codex, Runtime::Claude], "the answer in the log is applied");
    assert_eq!(runtimes_for(&h, "b"), [Runtime::Claude]);
    assert!(asked(&h).is_empty(), "nothing is asked again");
}

#[test]
fn an_attempt_that_changed_a_file_in_the_workspace_started_even_if_it_produced_nothing_else() {
    let h = harness(&BOTH, &[]);
    h.workspaces.changes.store(true, Ordering::SeqCst);
    let mut p = on("build", Runtime::Codex, &[]);
    p.max_attempts = Some(2);
    h.worker.script("build", vec![no_start("killed"), Step::done()]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think], "it left changes, so it did start and the next attempt climbs");
    assert!(asked(&h).is_empty());
}
