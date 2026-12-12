//! A triage call's prompt never holds the `terse` or `lean-code` rule. The rules are added by `nk-engine` to the standing
//! rules of a mission's workers; the triage call (this crate) builds its prompt from the message alone, and nothing of the cost
//! switches reaches it.

use nk_core::{AttemptResult, CancelToken, EventSink, Outcome, Usage, WorkRequest, Worker, WorkerExit};
use nk_triage::{TriageRequest, classify};
use std::sync::Mutex;

struct Recording(Mutex<Vec<WorkRequest>>);

impl Worker for Recording {
    fn run(&self, request: &WorkRequest, _sink: &dyn EventSink, _cancel: &CancelToken) -> Outcome<AttemptResult> {
        if let Ok(mut seen) = self.0.lock() {
            seen.push(request.clone());
        }
        Ok(AttemptResult { exit: WorkerExit::Completed, usage: Usage::default(), session: None, final_text: r#"{"kind":"work","size":"small"}"#.into() })
    }
}

#[test]
fn the_triage_prompt_holds_neither_the_terse_rule_nor_the_lean_code_rule() {
    let worker = Recording(Mutex::new(Vec::new()));
    let mut request = TriageRequest::new("@nk please rename foo to bar");
    request.has_repo = true;
    let _ = classify(&request, &worker, &CancelToken::new());
    let seen = worker.0.lock().map(|s| s.clone()).unwrap_or_default();
    assert_eq!(seen.len(), 1);
    for rule in ["short plain sentences", "do not restate the task", "least code that makes the acceptance checks pass", "## Standing rules"] {
        assert!(!seen[0].prompt.contains(rule), "{rule:?} is in a triage prompt:\n{}", seen[0].prompt);
    }
    assert!(!seen[0].may_write);
}
