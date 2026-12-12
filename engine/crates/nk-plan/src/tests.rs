//! Tests of `plan_mission` with a scripted worker and a recording sink.

use super::*;
use nk_core::{AttemptResult, Event};
use std::collections::VecDeque;
use std::sync::Mutex;

/// What the fake worker does on one run.
enum Step {
    /// Completes with this final text, reporting 10/5 tokens and $0.50.
    Reply(String),
    /// Completes, but reports no cost.
    ReplyNoCost(String),
    Crash,
    TimeOut,
    /// Sets the cancel token and reports a cancelled run.
    CancelNow,
    /// The worker itself fails.
    Fail(Fault),
}

struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<WorkRequest>>,
}

impl Scripted {
    fn new(steps: Vec<Step>) -> Self {
        Self { steps: Mutex::new(steps.into()), seen: Mutex::new(Vec::new()) }
    }
    fn requests(&self) -> Vec<WorkRequest> {
        self.seen.lock().unwrap().clone()
    }
}

fn result(exit: WorkerExit, text: &str, cost: Option<f64>) -> AttemptResult {
    AttemptResult {
        exit,
        usage: Usage { provider: "fake".into(), model: "fake-model".into(), input_tokens: 10, output_tokens: 5, cost_usd: cost, ..Usage::default() },
        session: None,
        final_text: text.to_string(),
    }
}

impl Worker for Scripted {
    fn run(&self, request: &WorkRequest, _sink: &dyn EventSink, cancel: &CancelToken) -> Outcome<AttemptResult> {
        self.seen.lock().unwrap().push(request.clone());
        let step = self.steps.lock().unwrap().pop_front().ok_or_else(|| Fault::internal("script ran out"))?;
        match step {
            Step::Reply(text) => Ok(result(WorkerExit::Completed, &text, Some(0.5))),
            Step::ReplyNoCost(text) => Ok(result(WorkerExit::Completed, &text, None)),
            Step::Crash => Ok(result(WorkerExit::Crashed { exit_code: Some(2), detail: "boom".into() }, "", None)),
            Step::TimeOut => Ok(result(WorkerExit::TimedOut, "", None)),
            Step::CancelNow => {
                cancel.cancel();
                Ok(result(WorkerExit::Cancelled, "", None))
            }
            Step::Fail(fault) => Err(fault),
        }
    }
}

#[derive(Default)]
struct Recording {
    events: Mutex<Vec<(Option<PhaseId>, Option<u32>, EventKind)>>,
}

impl EventSink for Recording {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut events = self.events.lock().unwrap();
        events.push((phase.cloned(), attempt, kind.clone()));
        Ok(Event { seq: events.len() as u64, at_ms: 0, run: RunId::new(0, 0), phase: phase.cloned(), attempt, kind })
    }
}

impl Recording {
    fn notes(&self) -> Vec<(Level, String)> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, _, kind)| match kind {
                EventKind::Note { level, message } => Some((*level, message.clone())),
                _ => None,
            })
            .collect()
    }
}

struct BrokenSink;
impl EventSink for BrokenSink {
    fn emit(&self, _: Option<&PhaseId>, _: Option<u32>, _: EventKind) -> Outcome<Event> {
        Err(Fault::io("disk full"))
    }
}

const MISSION: &str = "\
---
title: Reject bad strings
---
PHASE: build | OBJECTIVE: The parser rejects an unterminated string with an error naming the line | PERSONA: senior-backend-engineer | CHECK: cargo test -p parser
PHASE: review | OBJECTIVE: Review the parser change for correctness and missing tests | PERSONA: staff-code-reviewer | DEPENDS: build | KIND: review
";

fn fenced(mission: &str) -> String {
    format!("```markdown\n{mission}```")
}

fn request() -> PlanRequest {
    let mut request = PlanRequest::new("Make the parser reject unterminated strings");
    request.personas = vec!["senior-backend-engineer".into(), "staff-code-reviewer".into()];
    request
}

fn run_plan(request: &PlanRequest, steps: Vec<Step>) -> (Outcome<Plan>, Scripted, Recording) {
    let worker = Scripted::new(steps);
    let sink = Recording::default();
    let outcome = plan_mission(request, &worker, &sink, &CancelToken::new());
    (outcome, worker, sink)
}

#[test]
fn a_valid_first_reply_is_one_try_with_no_concerns() {
    let (outcome, worker, sink) = run_plan(&request(), vec![Step::Reply(fenced(MISSION))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 1);
    assert_eq!(plan.spec.title, "Reject bad strings");
    assert_eq!(plan.spec.phases.len(), 2);
    assert_eq!(plan.text, MISSION);
    assert_eq!(nk_spec::parse_mission(&plan.text, Path::new("x.md")).unwrap(), plan.spec);
    assert_eq!(plan.concerns, Vec::<String>::new());
    assert_eq!(plan.usage.input_tokens, 10);
    assert_eq!(plan.usage.cost_usd, Some(0.5));
    assert_eq!(worker.requests().len(), 1);
    assert_eq!(sink.notes().len(), 1);
}

#[test]
fn the_worker_is_run_read_only_with_the_request_settings() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = request();
    req.repo = Some(dir.path().to_path_buf());
    req.runtime = Runtime::Codex;
    req.model = "gpt-x".into();
    req.tier = Tier::Apex;
    let mission = format!("---\ntitle: T\nrepo: {}\n---\n{}", dir.path().display(), MISSION.split_once("---\n").unwrap().1.split_once("---\n").unwrap().1);
    let (outcome, worker, _) = run_plan(&req, vec![Step::Reply(fenced(&mission))]);
    outcome.unwrap();
    let sent = &worker.requests()[0];
    assert!(!sent.may_write);
    assert_eq!(sent.workdir, std::path::absolute(dir.path()).unwrap());
    assert_eq!((sent.runtime, sent.model.as_str(), sent.tier), (Runtime::Codex, "gpt-x", Tier::Apex));
    assert_eq!(sent.attempt, 1);
    assert!(sent.resume_session.is_none());
    assert!(sent.prompt.contains("Make the parser reject unterminated strings"));
}

#[test]
fn with_no_repo_the_worker_gets_an_empty_folder_that_is_cleaned_up() {
    let (outcome, worker, _) = run_plan(&request(), vec![Step::Reply(fenced(MISSION))]);
    outcome.unwrap();
    let dir = worker.requests()[0].workdir.clone();
    assert!(dir.file_name().unwrap().to_string_lossy().starts_with("nk-plan-"));
    assert!(!dir.exists(), "{} was left behind", dir.display());
}

#[test]
fn an_invalid_reply_is_retried_with_the_parsers_message_then_fixed() {
    let bad = "PHASE: build | OBJECTIVE: Do the thing properly and completely now please | DEPENDS: ghost | CHECK: cargo test\n";
    let (outcome, worker, sink) = run_plan(&request(), vec![Step::Reply(fenced(bad)), Step::Reply(fenced(MISSION))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 2);
    assert_eq!(plan.usage.input_tokens, 20);
    assert_eq!(plan.usage.cost_usd, Some(1.0));
    let requests = worker.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].attempt, 2);
    assert!(requests[1].prompt.contains("ghost"), "the parser's message should be repeated");
    assert!(requests[1].prompt.contains("DEPENDS: ghost"), "the bad reply should be repeated");
    assert!(!requests[0].prompt.contains("previous reply"));
    let notes = sink.notes();
    assert_eq!(notes[0].0, Level::Warn);
    assert!(notes[0].1.contains("try 1 of 3"), "{notes:?}");
}

#[test]
fn a_mission_that_never_becomes_valid_fails_with_the_last_error_and_text() {
    let bad = "PHASE: build | OBJECTIVE: Do the thing properly and completely now please | CHECK: cargo test | TIER: huge\n";
    let steps = (0..3).map(|_| Step::Reply(fenced(bad))).collect();
    let (outcome, worker, _) = run_plan(&request(), steps);
    let fault = outcome.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("no valid mission after 3 tries"), "{}", fault.message);
    assert!(fault.message.contains("TIER"), "{}", fault.message);
    assert!(fault.message.contains("TIER: huge"), "the reply text should be carried: {}", fault.message);
    assert_eq!(worker.requests().len(), 3);
}

#[test]
fn max_tries_limits_the_runs_and_zero_still_runs_once() {
    let mut req = request();
    req.max_tries = 1;
    let (outcome, worker, _) = run_plan(&req, vec![Step::Reply("no fence here".into())]);
    assert!(outcome.unwrap_err().message.contains("no valid mission after 1 try"));
    assert_eq!(worker.requests().len(), 1);
    req.max_tries = 0;
    let (outcome, worker, _) = run_plan(&req, vec![Step::Reply(fenced(MISSION))]);
    assert_eq!(outcome.unwrap().tries, 1);
    assert_eq!(worker.requests().len(), 1);
}

#[test]
fn prose_around_the_fence_is_ignored() {
    let reply = format!("I looked at the repo. The parser lives in one crate.\n\n{}\n\nLet me know if you want changes.", fenced(MISSION));
    let (outcome, _, _) = run_plan(&request(), vec![Step::Reply(reply)]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 1);
    assert_eq!(plan.text, MISSION);
}

#[test]
fn with_two_fences_the_last_one_wins() {
    let first = MISSION.replace("Reject bad strings", "First draft");
    let reply = format!("Draft:\n{}\nBetter:\n{}", fenced(&first), fenced(MISSION));
    let (outcome, _, _) = run_plan(&request(), vec![Step::Reply(reply)]);
    assert_eq!(outcome.unwrap().spec.title, "Reject bad strings");
}

#[test]
fn a_reply_cut_off_inside_the_fence_is_retried() {
    let cut = format!("```markdown\n{}", &MISSION[..60]);
    let (outcome, worker, _) = run_plan(&request(), vec![Step::Reply(cut), Step::Reply(fenced(MISSION))]);
    assert_eq!(outcome.unwrap().tries, 2);
    assert!(worker.requests()[1].prompt.contains("never closed"));
}

#[test]
fn a_crash_is_retried_and_a_crash_every_time_is_an_io_fault() {
    let (outcome, _, _) = run_plan(&request(), vec![Step::Crash, Step::Reply(fenced(MISSION))]);
    assert_eq!(outcome.unwrap().tries, 2);
    let (outcome, _, _) = run_plan(&request(), vec![Step::Crash, Step::Crash, Step::Crash]);
    let fault = outcome.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Io);
    assert!(fault.message.contains("boom"), "{}", fault.message);
}

#[test]
fn a_timeout_stops_at_once() {
    let (outcome, worker, _) = run_plan(&request(), vec![Step::TimeOut, Step::Reply(fenced(MISSION))]);
    assert_eq!(outcome.unwrap_err().kind, FaultKind::Timeout);
    assert_eq!(worker.requests().len(), 1);
}

#[test]
fn cancelling_during_a_run_stops_planning() {
    let (outcome, worker, _) = run_plan(&request(), vec![Step::CancelNow, Step::Reply(fenced(MISSION))]);
    assert_eq!(outcome.unwrap_err().kind, FaultKind::Cancelled);
    assert_eq!(worker.requests().len(), 1);
}

#[test]
fn an_already_cancelled_token_never_starts_the_worker() {
    let worker = Scripted::new(vec![Step::Reply(fenced(MISSION))]);
    let cancel = CancelToken::new();
    cancel.cancel();
    let outcome = plan_mission(&request(), &worker, &Recording::default(), &cancel);
    assert_eq!(outcome.unwrap_err().kind, FaultKind::Cancelled);
    assert!(worker.requests().is_empty());
}

#[test]
fn a_cancel_between_tries_stops_before_the_next_run() {
    // The first reply is invalid; the token is cancelled by the sink while the note is written.
    struct CancelOnNote(CancelToken);
    impl EventSink for CancelOnNote {
        fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
            self.0.cancel();
            Ok(Event { seq: 1, at_ms: 0, run: RunId::new(0, 0), phase: phase.cloned(), attempt, kind })
        }
    }
    let cancel = CancelToken::new();
    let worker = Scripted::new(vec![Step::Reply("nothing useful".into()), Step::Reply(fenced(MISSION))]);
    let outcome = plan_mission(&request(), &worker, &CancelOnNote(cancel.clone()), &cancel);
    assert_eq!(outcome.unwrap_err().kind, FaultKind::Cancelled);
    assert_eq!(worker.requests().len(), 1);
}

#[test]
fn a_worker_fault_and_a_sink_fault_are_returned_as_they_are() {
    let (outcome, _, _) = run_plan(&request(), vec![Step::Fail(Fault::io("cannot start claude"))]);
    assert_eq!(outcome.unwrap_err(), Fault::io("cannot start claude"));
    let worker = Scripted::new(vec![Step::Reply(fenced(MISSION))]);
    let outcome = plan_mission(&request(), &worker, &BrokenSink, &CancelToken::new());
    assert_eq!(outcome.unwrap_err(), Fault::io("disk full"));
}

#[test]
fn a_missing_cost_makes_the_total_cost_unknown() {
    let (outcome, _, _) = run_plan(&request(), vec![Step::Reply("oops".into()), Step::ReplyNoCost(fenced(MISSION))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.usage.cost_usd, None);
    assert_eq!(plan.usage.input_tokens, 20);
    assert_eq!(plan.usage.provider, "fake");
}

#[test]
fn an_empty_goal_and_a_missing_repo_are_invalid_before_any_run() {
    let worker = Scripted::new(vec![]);
    let sink = Recording::default();
    let empty = plan_mission(&PlanRequest::new("  \n"), &worker, &sink, &CancelToken::new());
    assert_eq!(empty.unwrap_err().kind, FaultKind::Invalid);
    let mut req = request();
    req.repo = Some(PathBuf::from("/definitely/not/a/folder/nk-plan-test"));
    let missing = plan_mission(&req, &worker, &sink, &CancelToken::new());
    assert!(missing.unwrap_err().message.contains("not a folder"));
    assert!(worker.requests().is_empty());
}

#[test]
fn the_requested_repo_wins_over_what_the_planner_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = request();
    req.repo = Some(dir.path().to_path_buf());
    let wanted = std::path::absolute(dir.path()).unwrap();
    // Planner left `repo:` out.
    let (outcome, _, _) = run_plan(&req, vec![Step::Reply(fenced(MISSION))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.spec.repo.as_deref(), Some(wanted.as_path()));
    assert_eq!(nk_spec::parse_mission(&plan.text, Path::new("x.md")).unwrap(), plan.spec);
    // Planner invented another one.
    let other = MISSION.replace("title: Reject bad strings", "title: Reject bad strings\nrepo: /somewhere/else");
    let (outcome, _, _) = run_plan(&req, vec![Step::Reply(fenced(&other))]);
    assert_eq!(outcome.unwrap().spec.repo.as_deref(), Some(wanted.as_path()));
    // No repo requested but the planner wrote one: dropped.
    let (outcome, _, _) = run_plan(&request(), vec![Step::Reply(fenced(&other))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.spec.repo, None);
    assert!(!plan.text.contains("/somewhere/else"));
}

#[test]
fn concerns_come_back_with_the_plan() {
    let weak = "\
---
title: Weak plan
---
PHASE: build | OBJECTIVE: Fix it | CHECK: true
";
    let (outcome, _, _) = run_plan(&request(), vec![Step::Reply(fenced(weak))]);
    let plan = outcome.unwrap();
    assert!(plan.concerns.iter().any(|c| c.contains("always passes")), "{:?}", plan.concerns);
    assert!(plan.concerns.iter().any(|c| c.contains("only 2 words")), "{:?}", plan.concerns);
}

// ------------------------------------------------------------------- personas

#[test]
fn an_unknown_persona_rejects_the_try_and_the_next_prompt_names_it_and_the_allowed_ones() {
    let wizard = MISSION.replace("senior-backend-engineer", "wizard");
    let (outcome, worker, sink) = run_plan(&request(), vec![Step::Reply(fenced(&wizard)), Step::Reply(fenced(MISSION))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 2);
    assert_eq!(plan.spec.phases[0].persona.as_deref(), Some("senior-backend-engineer"));
    let retry = &worker.requests()[1].prompt;
    assert!(retry.contains("unknown persona `wizard` (phase `build`)"), "{retry}");
    assert!(retry.contains("the allowed personas are: senior-backend-engineer, staff-code-reviewer"), "{retry}");
    assert!(retry.contains("PERSONA: wizard"), "the rejected reply should be repeated");
    let notes = sink.notes();
    assert_eq!(notes[0].0, Level::Warn);
    assert!(notes[0].1.contains("unknown persona `wizard`"), "{notes:?}");
}

#[test]
fn every_unknown_persona_is_named_and_a_persona_that_is_never_fixed_fails_like_any_invalid_mission() {
    let bad = MISSION.replace("senior-backend-engineer", "wizard").replace("staff-code-reviewer", "gremlin");
    let steps = (0..3).map(|_| Step::Reply(fenced(&bad))).collect();
    let (outcome, worker, _) = run_plan(&request(), steps);
    let fault = outcome.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("`wizard` (phase `build`), `gremlin` (phase `review`)"), "{}", fault.message);
    assert!(fault.message.contains("no valid mission after 3 tries"), "{}", fault.message);
    assert_eq!(worker.requests().len(), 3);
}

#[test]
fn any_persona_is_accepted_when_none_are_listed() {
    let wizard = MISSION.replace("senior-backend-engineer", "wizard");
    let (outcome, worker, _) = run_plan(&PlanRequest::new("Make the parser reject bad strings"), vec![Step::Reply(fenced(&wizard))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 1);
    assert_eq!(plan.spec.phases[0].persona.as_deref(), Some("wizard"));
    assert_eq!(worker.requests().len(), 1);
}

#[test]
fn a_phase_with_no_persona_is_fine_when_personas_are_listed() {
    let none = MISSION.replace(" | PERSONA: senior-backend-engineer", "");
    let (outcome, _, _) = run_plan(&request(), vec![Step::Reply(fenced(&none))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 1);
    assert_eq!(plan.spec.phases[0].persona, None);
}

#[test]
fn the_persona_check_reads_names_exactly() {
    // Case differs, so it is not the listed persona.
    let shouting = MISSION.replace("senior-backend-engineer", "Senior-Backend-Engineer");
    let mut req = request();
    req.max_tries = 1;
    let (outcome, _, _) = run_plan(&req, vec![Step::Reply(fenced(&shouting))]);
    assert!(outcome.unwrap_err().message.contains("unknown persona `Senior-Backend-Engineer`"));
}
