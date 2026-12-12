//! A check run before the work is asked for as such, and a check after an attempt is not.

use super::*;

/// A checker that writes down which way it was asked, and answers every check the same.
struct Tells {
    asked: Mutex<Vec<&'static str>>,
}

impl Checker for Tells {
    fn run(&self, _: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
        self.asked.lock().unwrap().push("run");
        Ok(passing())
    }

    fn run_with(&self, _: &CheckSpec, _: &Path, _: &CancelToken, _: &[(&str, &str)], _: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        self.asked.lock().unwrap().push("after");
        Ok(passing())
    }

    fn run_before_work(&self, _: &CheckSpec, _: &Path, _: &CancelToken, _: &[(&str, &str)], _: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        self.asked.lock().unwrap().push("before");
        Ok(failing("not yet"))
    }
}

fn run_with_tells(baseline: Baseline) -> (Vec<&'static str>, RunOutcome) {
    let mut h = Harness::new();
    h.policy.baseline = baseline;
    let sink: Arc<dyn EventSink> = h.sink.clone();
    let log = h.dir.path().join("events.jsonl");
    let tells = Arc::new(Tells { asked: Mutex::new(Vec::new()) });
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker: tells.clone(),
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    let mut one = work("build", &[]);
    one.max_attempts = Some(1);
    let outcome = engine.run(&mission(vec![one]), &CancelToken::new()).unwrap().outcome;
    let asked = tells.asked.lock().unwrap().clone();
    (asked, outcome)
}

/// Core change 15: the baseline check is asked for through `run_before_work`; the check after the attempt through `run_with`, as it always was.
#[test]
fn a_baseline_check_is_asked_before_the_work_and_the_check_after_an_attempt_is_not() {
    let (asked, outcome) = run_with_tells(Baseline::Record);
    assert_eq!(asked, ["before", "after"], "the baseline once, then the attempt's check");
    assert_eq!(outcome, RunOutcome::Accepted);
}

/// With no baseline taken, nothing is asked as "before the work".
#[test]
fn with_no_baseline_nothing_is_asked_before_the_work() {
    let (asked, _) = run_with_tells(Baseline::Off);
    assert_eq!(asked, ["after"]);
}

/// B1 of the review: under `Baseline::Require` the result before the work decides whether the phase may run, so it is asked for as a
/// check after the work is.
#[test]
fn under_require_the_check_before_the_work_is_asked_for_as_a_check_after_the_work_is() {
    // The checker answers a check that is asked "before" with a fail and any other with a pass: under `Require` the baseline is asked for
    // the usual way, so it passes, the phase has no evidence and the run is refused (no attempt follows); with `Record` it was a fail.
    let (asked, outcome) = run_with_tells(Baseline::Require);
    assert_eq!(asked, ["after"], "the baseline is asked for as a check after the work is, and never as `before`");
    assert!(matches!(outcome, RunOutcome::Failed { .. }), "{outcome:?}");
}
