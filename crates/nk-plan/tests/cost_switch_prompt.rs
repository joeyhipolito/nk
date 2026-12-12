//! The planner's prompt never holds the `terse` or `lean-code` rule. The rules are added by `nk-engine` to the standing
//! rules of a mission's workers; the planner (this crate) builds its prompt from the request alone, and nothing of the cost switches
//! reaches it. `nk-cli`'s `tests/cost_switch_prompt.rs` runs a real `nk plan` with both switches on to the same end.

use nk_core::{
    AttemptResult, CancelToken, Event, EventKind, EventSink, Outcome, PhaseId, RunId, Usage, WorkRequest, Worker, WorkerExit,
};
use nk_plan::{PlanRequest, plan_mission};
use std::sync::Mutex;

struct Recording(Mutex<Vec<WorkRequest>>);

impl Worker for Recording {
    fn run(&self, request: &WorkRequest, _sink: &dyn EventSink, _cancel: &CancelToken) -> Outcome<AttemptResult> {
        if let Ok(mut seen) = self.0.lock() {
            seen.push(request.clone());
        }
        Ok(AttemptResult { exit: WorkerExit::Completed, usage: Usage::default(), session: None, final_text: "no mission here".into() })
    }
}

struct Quiet;

impl EventSink for Quiet {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        Ok(Event { seq: 1, at_ms: 0, run: RunId::from("run_plan"), phase: phase.cloned(), attempt, kind })
    }
}

#[test]
fn the_planners_prompt_holds_neither_the_terse_rule_nor_the_lean_code_rule() {
    let worker = Recording(Mutex::new(Vec::new()));
    // The reply is no mission, so every try is a rejected one: the retry prompts are checked too.
    let _ = plan_mission(&PlanRequest::new("add a file named built.txt"), &worker, &Quiet, &CancelToken::new());
    let seen = worker.0.lock().map(|s| s.clone()).unwrap_or_default();
    assert!(!seen.is_empty(), "the planner was asked");
    for request in &seen {
        for rule in ["short plain sentences", "do not restate the task", "least code that makes the acceptance checks pass", "## Standing rules"] {
            assert!(!request.prompt.contains(rule), "{rule:?} is in a planner's prompt:\n{}", request.prompt);
        }
        assert!(!request.may_write, "the planner reads only");
    }
}
