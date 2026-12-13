//! Every check the engine runs is told the commit the work started from
//! (`NK_BASE`), and the worker is told that the checks see it by that name.

use super::*;
use crate::prompt::{PromptInput, build_prompt};

/// A checker that writes down, for every check it runs, the value of `NK_BASE` it was given and
/// how many times the worker had been started by then. It passes everything.
struct Recording {
    worker: Arc<ScriptWorker>,
    seen: Mutex<Vec<(String, Option<String>, usize)>>,
}

impl Checker for Recording {
    fn run(&self, check: &CheckSpec, _workdir: &Path, _cancel: &CancelToken) -> Outcome<CheckResult> {
        // The plain method is what a checker that does not know `run_with` falls back to.
        self.seen.lock().unwrap().push((check.name.clone(), None, self.worker.requests.lock().unwrap().len()));
        Ok(passing())
    }
    fn run_with(
        &self,
        check: &CheckSpec,
        _workdir: &Path,
        _cancel: &CancelToken,
        vars: &[(&str, &str)],
        _started: &dyn Fn(u32, u64, u64) -> Outcome<()>,
    ) -> Outcome<CheckResult> {
        let base = vars.iter().find(|(name, _)| *name == "NK_BASE").map(|(_, value)| (*value).to_string());
        self.seen.lock().unwrap().push((check.name.clone(), base, self.worker.requests.lock().unwrap().len()));
        Ok(passing())
    }
}

fn run_recording(h: &Harness, spec: &MissionSpec) -> Vec<(String, Option<String>, usize)> {
    let checker = Arc::new(Recording { worker: h.worker.clone(), seen: Mutex::new(Vec::new()) });
    let sink: Arc<dyn EventSink> = h.sink.clone();
    let log = h.dir.path().join("events.jsonl");
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker: checker.clone(),
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    engine.run(spec, &CancelToken::new()).unwrap();
    checker.seen.lock().unwrap().clone()
}

#[test]
fn the_checks_before_any_work_and_after_an_attempt_are_given_the_commit_the_work_started_from() {
    let mut h = Harness::new();
    h.policy.baseline = Baseline::Record;
    h.workspaces.changes.store(true, Ordering::SeqCst);
    let seen = run_recording(&h, &mission(vec![work("build", &[])]));
    assert_eq!(seen.len(), 2, "one before the work, one after the attempt: {seen:?}");
    let (before, after) = (&seen[0], &seen[1]);
    assert_eq!(before.1.as_deref(), Some("base123"), "the baseline check is told the base commit");
    assert_eq!(before.2, 0, "the first check ran before any worker was started");
    assert_eq!(after.1.as_deref(), Some("base123"), "the check after the attempt is told it too");
    assert_eq!(after.2, 1, "the second check ran after the attempt");
}

#[test]
fn every_attempt_of_a_phase_gets_the_same_base_commit_not_the_last_commit() {
    let h = Harness::new();
    h.workspaces.changes.store(true, Ordering::SeqCst);
    h.worker.script("build", vec![Step::done(), Step::done()]);
    // Fail the first attempt's check (the plain fake cannot, so use a checker that fails once).
    struct FailsOnce(Mutex<Vec<Option<String>>>);
    impl Checker for FailsOnce {
        fn run(&self, _: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
            Ok(passing())
        }
        fn run_with(&self, _: &CheckSpec, _: &Path, _: &CancelToken, vars: &[(&str, &str)], _: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
            let mut seen = self.0.lock().unwrap();
            seen.push(vars.iter().find(|(n, _)| *n == "NK_BASE").map(|(_, v)| (*v).to_string()));
            Ok(if seen.len() == 1 { failing("nope") } else { passing() })
        }
    }
    let checker = Arc::new(FailsOnce(Mutex::new(Vec::new())));
    let sink: Arc<dyn EventSink> = h.sink.clone();
    let log = h.dir.path().join("events.jsonl");
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker: checker.clone(),
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    engine.run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();
    let seen = checker.0.lock().unwrap().clone();
    assert_eq!(seen, vec![Some("base123".to_string()), Some("base123".to_string())], "two attempts, both told the base");
}

#[test]
fn a_checker_that_only_knows_the_plain_method_still_runs_under_the_engine() {
    // `FakeChecker` implements `run` alone: the default `run_with` drops the variables and
    // reaches it through `run_marked`, so every earlier test keeps working.
    let mut h = Harness::new();
    h.policy.baseline = Baseline::Record;
    h.workspaces.changes.store(true, Ordering::SeqCst);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
}

#[test]
fn a_run_given_its_id_by_the_caller_runs_under_that_id_and_no_id_is_given_out_twice() {
    let h = Harness::new();
    h.workspaces.changes.store(true, Ordering::SeqCst);
    let engine = h.engine(h.sink.clone());
    let given = engine.new_run_id().expect("the engine can be given an id");
    let summary = engine.run_as(&mission(vec![work("build", &[])]), &given, &CancelToken::new()).unwrap();
    // (The harness's sink stamps its own id on what it records; the engine gives the id it was handed to
    // the sink factory and to the summary, and the summary is what a caller reads.)
    assert_eq!(summary.run, given, "the run is the one the caller named");
    assert!(!h.events().is_empty(), "and it ran");
    assert_ne!(engine.new_run_id().unwrap(), given, "an id is not given out twice");
    // With no id given the engine still makes its own.
    let other = engine.run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();
    assert_ne!(other.run, given);
}

#[test]
fn the_worker_is_told_the_commit_and_the_name_the_checks_see_it_by() {
    let h = Harness::new();
    h.workspaces.changes.store(true, Ordering::SeqCst);
    h.run(&mission(vec![work("build", &[])]));
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(
        prompt.contains("The work started from commit base123. The checks see it as $NK_BASE; in your own shell, write the commit itself."),
        "{prompt}"
    );
    let at = |needle: &str| prompt.find(needle).unwrap();
    assert!(at("## Acceptance checks") < at("The work started from commit"), "the line sits with the checks");
}

fn input_for<'a>(phase: &'a PhaseSpec, base: &'a str) -> PromptInput<'a> {
    PromptInput {
        mission_title: "m",
        phase,
        persona: None,
        earlier: &[],
        last_failure: None,
        blockers: &[],
        base_commit: base,
        workdir: Path::new("/w"),
        baseline: &[],
        unevidenced: &[],
        review_rules: None,
    }
}

#[test]
fn a_phase_with_no_checks_or_a_workspace_with_no_commit_gets_no_such_line() {
    let mut unchecked = work("build", &[]);
    unchecked.checks.clear();
    assert!(!build_prompt(&input_for(&unchecked, "abc123")).contains("$NK_BASE"));
    let checked = work("build", &[]);
    assert!(!build_prompt(&input_for(&checked, "")).contains("$NK_BASE"), "a folder with no repository has no commit to name");
}

#[test]
fn a_reviewers_prompt_does_not_carry_the_line_about_the_checks() {
    let reviewer = review("look", &["build"]);
    assert!(!build_prompt(&input_for(&reviewer, "abc123")).contains("$NK_BASE"));
}
