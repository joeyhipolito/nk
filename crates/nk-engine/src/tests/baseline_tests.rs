//! Tests for the baseline: running a work phase's checks before its first attempt, what the
//! worker, the log and the reviewer are told about the result, and resuming a run that died
//! in the middle of it. The other test files run without a baseline; these switch it on.

use super::*;

// ---------------------------------------------------------------- helpers

/// A harness whose engine has the given baseline setting.
fn with(baseline: Baseline) -> Harness {
    let mut h = Harness::new();
    h.policy.baseline = baseline;
    h
}

/// A work phase with one check per name, in that order.
fn work_checked(id: &str, deps: &[&str], names: &[&str]) -> PhaseSpec {
    let mut p = work(id, deps);
    p.checks = names.iter().map(|n| check(n)).collect();
    p
}

/// One `BaselineFinished` event, flattened for comparing.
#[derive(Debug, PartialEq)]
struct Seen {
    check: String,
    passed: bool,
    output: String,
    attempt: Option<u32>,
    phase: Option<String>,
}

/// Every `BaselineFinished` in the events.
fn baseline_events(events: &[Event]) -> Vec<Seen> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::BaselineFinished { check, passed, output_tail, .. } => Some(Seen {
                check: check.clone(),
                passed: *passed,
                output: output_tail.clone(),
                attempt: e.attempt,
                phase: e.phase.as_ref().map(|p| p.to_string()),
            }),
            _ => None,
        })
        .collect()
}

/// Every note, as level and message.
fn notes(events: &[Event]) -> Vec<(Level, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Note { level, message } => Some((*level, message.clone())),
            _ => None,
        })
        .collect()
}

/// A checker that cancels the run's token while running the check called `cancel_on`.
struct CancellingChecker {
    cancel_on: &'static str,
}

impl Checker for CancellingChecker {
    fn run(&self, check: &CheckSpec, _workdir: &Path, cancel: &CancelToken) -> Outcome<CheckResult> {
        if check.name == self.cancel_on {
            cancel.cancel();
        }
        Ok(passing())
    }
}

/// An engine over the harness's fakes except for the checker.
fn engine_with_checker(h: &Harness, checker: Arc<dyn Checker>) -> Engine {
    let sink: Arc<dyn EventSink> = h.sink.clone();
    let log = h.dir.path().join("events.jsonl");
    Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker,
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    })
}

/// Runs `spec` on a harness made by `setup`, killed right after the `nth` (from 0) event labelled
/// `label`: the sink refuses every event after it, leaving a real partial log. A dry run of the
/// same setup, uninterrupted, finds where that event is. Note that the part being run when the
/// sink refuses has already happened: a check that was about to be written has been run.
fn die_after(spec: &MissionSpec, setup: impl Fn(Harness) -> Harness, label: &str, nth: usize) -> Harness {
    let dry = setup(Harness::new());
    dry.run(spec);
    let at = dry.seq().iter().enumerate().filter(|(_, s)| s.as_str() == label).map(|(i, _)| i).nth(nth);
    let at = at.unwrap_or_else(|| panic!("no event {label} #{nth} in {:?}", dry.seq()));
    let h = setup(Harness::build(Some(at + 1), None, false));
    let died = h.run_with(spec, &CancelToken::new()).unwrap_err();
    assert_eq!(died, Fault::io("disk full"));
    assert_eq!(h.events().len(), at + 1, "the run stopped right after {label}");
    h.workspaces.released.lock().unwrap().clear();
    h
}

/// What `resume` returned and the events it added to the dead run's log.
struct Resumed {
    result: Outcome<RunSummary>,
    new: Vec<Event>,
}

impl Resumed {
    fn outcome(&self) -> RunOutcome {
        self.result.as_ref().unwrap().outcome.clone()
    }
}

fn resume(h: &Harness) -> Resumed {
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let engine = h.engine(sink.clone());
    let result = engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    let all = sink.events.lock().unwrap().clone();
    Resumed { result, new: all[old.len()..].to_vec() }
}

fn labels(events: &[Event]) -> Vec<String> {
    events.iter().map(label).collect()
}

/// A setup for `die_after`: Record, with `tests` failing at the baseline and then passing.
fn record_failing_then_passing(h: Harness) -> Harness {
    let mut h = h;
    h.policy.baseline = Baseline::Record;
    h.checker.script("tests", vec![Ok(failing("nope")), Ok(passing())]);
    h
}

// ---------------------------------------------------------------- the setting

#[test]
fn the_default_policy_records_a_baseline() {
    assert_eq!(Policy::default().baseline, Baseline::Record);
    assert_eq!(Baseline::default(), Baseline::Record);
}

// ---------------------------------------------------------------- a check that fails before and passes after

#[test]
fn a_check_that_fails_before_the_work_and_passes_after_is_evidence_and_draws_no_note() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Ok(failing("not yet")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:build",
            "baseline_finished:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    let seen = baseline_events(&h.events());
    let expected =
        Seen { check: "tests".into(), passed: false, output: "not yet".into(), attempt: None, phase: Some("build".into()) };
    assert_eq!(seen, [expected]);
    assert!(notes(&h.events()).is_empty(), "nothing to warn about: {:?}", notes(&h.events()));
    let seqs: Vec<u64> = h.events().iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=10).collect::<Vec<u64>>());
}

#[test]
fn the_baseline_uses_no_attempt_and_no_money() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Ok(failing("not yet")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.attempts, 1, "the baseline is not an attempt");
    assert_eq!(summary.cost_usd, Some(0.5), "only the worker's run cost anything");
    assert_eq!(h.worker.requests_for("build").len(), 1);
    assert_eq!(h.worker.requests_for("build")[0].attempt, 1, "the first attempt is still number 1");
}

#[test]
fn the_first_attempt_is_told_which_checks_fail_now_and_which_already_pass() {
    let h = with(Baseline::Record);
    let p = work_checked("build", &[], &["fmt", "tests"]);
    h.checker.script("fmt", vec![Ok(passing()), Ok(passing())]);
    h.checker.script("tests", vec![Ok(failing("1 test failed: parse_empty")), Ok(passing())]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("## Where the checks stand now"), "{prompt}");
    assert!(prompt.contains("- fmt: already passing"), "{prompt}");
    assert!(prompt.contains("- tests: failing now. Its output ended:\n1 test failed: parse_empty"), "{prompt}");
    assert!(prompt.contains("Make the failing ones pass and keep the passing ones passing."), "{prompt}");
    assert!(!prompt.contains("cannot tell you when you are done"), "{prompt}");
}

#[test]
fn later_attempts_keep_what_failed_last_time_and_are_not_told_the_baseline_again() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Ok(failing("base")), Ok(failing("again")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let requests = h.worker.requests_for("build");
    assert_eq!(requests.len(), 2);
    assert!(requests[0].prompt.contains("## Where the checks stand now"));
    assert!(!requests[0].prompt.contains("What failed last time"));
    assert!(!requests[1].prompt.contains("Where the checks stand now"), "{}", requests[1].prompt);
    assert!(requests[1].prompt.contains("## What failed last time"));
    assert!(requests[1].prompt.contains("`tests` failed (it exited 1)"));
    assert!(requests[1].prompt.contains("again"));
}

// ---------------------------------------------------------------- every check runs

#[test]
fn every_baseline_check_runs_in_order_even_when_the_first_one_fails() {
    let h = with(Baseline::Record);
    let p = work_checked("build", &[], &["fmt", "tests", "lint"]);
    h.checker.script("fmt", vec![Ok(failing("misformatted")), Ok(passing())]);
    h.checker.script("tests", vec![Ok(passing()), Ok(passing())]);
    h.checker.script("lint", vec![Ok(failing("warnings")), Ok(passing())]);
    h.run(&mission(vec![p]));
    let seen = baseline_events(&h.events());
    let summary: Vec<(&str, bool)> = seen.iter().map(|s| (s.check.as_str(), s.passed)).collect();
    assert_eq!(summary, [("fmt", false), ("tests", true), ("lint", false)]);
    assert!(seen.iter().all(|s| s.attempt.is_none()), "no attempt number: {seen:?}");
    assert_eq!(
        &h.seq()[2..7],
        [
            "phase_started:build",
            "baseline_finished:build",
            "baseline_finished:build",
            "baseline_finished:build",
            "attempt_started:build"
        ]
    );
    // Mixed results are evidence enough: no warning.
    assert!(notes(&h.events()).is_empty());
}

#[test]
fn a_baseline_check_that_cannot_run_counts_as_failing_with_the_faults_message_and_a_note() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Err(Fault::invalid("empty argv")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let seen = baseline_events(&h.events());
    assert!(!seen[0].passed);
    assert_eq!(seen[0].output, "empty argv");
    let all = notes(&h.events());
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].0, Level::Error);
    assert!(all[0].1.contains("baseline check tests could not run: empty argv"), "{}", all[0].1);
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("- tests: failing now. Its output ended:\nempty argv"), "{prompt}");
}

#[test]
fn a_long_baseline_output_is_cut_in_the_prompt_the_way_a_failure_is_cut() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Ok(failing(&"y".repeat(10_000))), Ok(passing())]);
    h.run(&mission(vec![work("build", &[])]));
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("… [cut]"), "the output is cut");
    assert!(prompt.contains(&"y".repeat(4500)));
    assert!(!prompt.contains(&"y".repeat(4501)), "no more than a failure keeps");
    // The log keeps the checker's tail as it was reported.
    assert_eq!(baseline_events(&h.events())[0].output.len(), 10_000);
}

// ---------------------------------------------------------------- the checks already pass

#[test]
fn all_checks_passing_before_the_work_is_accepted_under_record_with_a_warning_and_other_wording() {
    let h = with(Baseline::Record);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:build",
            "baseline_finished:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "note:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    let all = notes(&h.events());
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].0, Level::Warn);
    assert!(all[0].1.contains("every one of its checks already passed before the work"), "{}", all[0].1);
    assert!(all[0].1.contains("do not show that anything was done"), "{}", all[0].1);

    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("the checks cannot tell you when you are done"), "{prompt}");
    assert!(prompt.contains("Follow the objective, and do not stop just because they pass."), "{prompt}");
    assert!(!prompt.contains("keep the passing ones passing"), "{prompt}");
}

#[test]
fn the_reviewer_is_told_which_work_was_accepted_without_evidence() {
    let h = with(Baseline::Record);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let prompt = &h.worker.requests_for("review")[0].prompt;
    assert!(prompt.contains("## Work accepted without evidence"), "{prompt}");
    assert!(prompt.contains("Every check of `build` already passed before any work was done"), "{prompt}");
    assert!(prompt.contains("Judge that work from the change itself"), "{prompt}");
    assert!(prompt.contains("`git diff base123` shows it"), "{prompt}");
}

#[test]
fn a_reviewer_is_told_nothing_extra_when_the_work_had_evidence() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Ok(failing("not yet")), Ok(passing())]);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    h.run(&build_and_review());
    assert!(!h.worker.requests_for("review")[0].prompt.contains("without evidence"));
}

#[test]
fn only_the_unevidenced_phases_a_review_depends_on_are_named() {
    let h = with(Baseline::Record);
    h.checker.script("a", vec![Ok(failing("not yet")), Ok(passing())]);
    // `a` had evidence, `b` did not, and `c` is not something the review depends on.
    let spec = mission(vec![
        work_checked("a", &[], &["a"]),
        work_checked("b", &[], &["b"]),
        work_checked("c", &[], &["c"]),
        review("review", &["a", "b"]),
    ]);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    h.run(&spec);
    let prompt = &h.worker.requests_for("review")[0].prompt;
    assert!(prompt.contains("Every check of `b` already passed"), "{prompt}");
    assert!(!prompt.contains("`a`"), "{prompt}");
    assert!(!prompt.contains("`c`"), "{prompt}");
}

#[test]
fn require_fails_a_phase_whose_checks_all_pass_before_the_work_without_starting_a_worker() {
    let h = with(Baseline::Require);
    let summary = h.run(&mission(vec![work("build", &[])]));
    let no_evidence = FailReason::NoEvidence { checks: vec!["tests".to_string()] };
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: no_evidence.clone() });
    assert!(h.worker.requests.lock().unwrap().is_empty(), "the worker is never called");
    assert_eq!(summary.attempts, 0);
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:build",
            "baseline_finished:build",
            "note:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    let all = notes(&h.events());
    assert_eq!(all[0].0, Level::Error);
    assert!(
        all[0].1.contains("Add a check that fails until the work is done, or do not require evidence."),
        "{}",
        all[0].1
    );
    assert_eq!(finished_outcomes(&h.events()), [("build".to_string(), PhaseOutcome::Failed { why: no_evidence })]);
}

#[test]
fn require_names_every_check_of_the_phase_and_skips_what_depends_on_it() {
    let h = with(Baseline::Require);
    // `build` has two checks that already pass. `other` is independent and has a check that fails
    // until the work is done, so it has evidence to give and still runs.
    let spec = mission(vec![
        work_checked("build", &[], &["fmt", "tests"]),
        work_checked("docs", &["build"], &["docs-check"]),
        work_checked("other", &[], &["other-check"]),
    ]);
    h.checker.script("other-check", vec![Ok(failing("not yet")), Ok(passing())]);
    let summary = h.run(&spec);
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed {
            phase: Some("build".into()),
            why: FailReason::NoEvidence { checks: vec!["fmt".to_string(), "tests".to_string()] }
        }
    );
    let seq = h.seq();
    assert!(seq.contains(&"phase_skipped:docs".to_string()), "{seq:?}");
    assert!(h.worker.requests_for("build").is_empty());
    assert!(h.worker.requests_for("docs").is_empty());
    assert_eq!(h.worker.requests_for("other").len(), 1, "an independent phase with evidence still runs");
}

#[test]
fn require_lets_a_phase_run_when_any_check_fails_before_the_work() {
    let h = with(Baseline::Require);
    let p = work_checked("build", &[], &["fmt", "tests"]);
    h.checker.script("fmt", vec![Ok(passing()), Ok(passing())]);
    h.checker.script("tests", vec![Ok(failing("not yet")), Ok(passing())]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(notes(&h.events()).is_empty());
}

// ---------------------------------------------------------------- off, and nothing to check with

#[test]
fn off_runs_no_baseline_and_says_nothing_about_one() {
    let h = with(Baseline::Off);
    h.checker.script("tests", vec![Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(baseline_events(&h.events()).is_empty());
    assert!(!h.seq().iter().any(|s| s.starts_with("baseline_")), "{:?}", h.seq());
    assert!(notes(&h.events()).is_empty(), "no evidence warning either");
    assert!(!h.worker.requests_for("build")[0].prompt.contains("Where the checks stand"));
}

#[test]
fn off_does_not_tell_the_reviewer_anything_about_evidence() {
    let h = with(Baseline::Off);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    h.run(&build_and_review());
    assert!(!h.worker.requests_for("review")[0].prompt.contains("without evidence"));
}

#[test]
fn a_phase_with_no_checks_has_no_baseline_even_under_require() {
    let h = with(Baseline::Require);
    let mut p = work("build", &[]);
    p.checks.clear();
    let mut spec = mission(vec![p]);
    spec.allow_unchecked = true;
    let summary = h.run(&spec);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(baseline_events(&h.events()).is_empty());
    assert!(!h.worker.requests_for("build")[0].prompt.contains("Where the checks stand"));
}

#[test]
fn a_review_phase_has_no_baseline() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Ok(failing("not yet")), Ok(passing())]);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    h.run(&build_and_review());
    let phases: Vec<Option<String>> = baseline_events(&h.events()).into_iter().map(|b| b.phase).collect();
    assert_eq!(phases, [Some("build".to_string())]);
}

// ---------------------------------------------------------------- clean-up after the baseline

#[test]
fn what_the_baseline_checks_left_behind_is_thrown_away_before_the_worker_starts() {
    let h = with(Baseline::Record);
    h.script_discards(vec![Ok(true)]);
    h.checker.script("tests", vec![Ok(failing("not yet")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.discard_calls(), 2, "once after the baseline, once after the attempt's checks");
    assert_eq!(&h.seq()[2..6], ["phase_started:build", "baseline_finished:build", "note:build", "attempt_started:build"]);
    let note = h.events().into_iter().find(|e| matches!(e.kind, EventKind::Note { .. })).unwrap();
    assert_eq!(note.attempt, None);
    assert_eq!(
        note.kind,
        EventKind::Note { level: Level::Info, message: "files left behind by the checks were thrown away".to_string() }
    );
}

#[test]
fn nothing_to_throw_away_after_the_baseline_means_no_note() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Ok(failing("not yet")), Ok(passing())]);
    h.run(&mission(vec![work("build", &[])]));
    assert_eq!(h.discard_calls(), 2);
    assert!(notes(&h.events()).is_empty());
}

#[test]
fn a_baseline_clean_up_that_fails_fails_the_phase_as_internal_and_no_worker_starts() {
    let h = with(Baseline::Record);
    h.script_discards(vec![Err(Fault::io("cannot clean"))]);
    h.checker.script("tests", vec![Ok(failing("not yet"))]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Internal { detail: "cannot clean".into() } }
    );
    assert!(
        h.worker.requests.lock().unwrap().is_empty(),
        "the worker never started on a tree that is not what was committed"
    );
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:build",
            "baseline_finished:build",
            "note:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    let all = notes(&h.events());
    assert_eq!(all[0].0, Level::Error);
    assert!(all[0].1.contains("cannot clean"), "{}", all[0].1);
}

// ---------------------------------------------------------------- cancel

#[test]
fn a_cancel_during_the_baseline_ends_the_phase_and_the_run_as_cancelled() {
    let h = with(Baseline::Record);
    let p = work_checked("build", &[], &["fmt", "tests"]);
    let spec = mission(vec![p, work("docs", &["build"])]);
    let cancel = CancelToken::new();
    let engine = engine_with_checker(&h, Arc::new(CancellingChecker { cancel_on: "fmt" }));
    let summary = engine.run(&spec, &cancel).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:build",
            "baseline_finished:build",
            "phase_finished:build",
            "run_finished"
        ]
    );
    let checks: Vec<String> = baseline_events(&h.events()).into_iter().map(|b| b.check).collect();
    assert_eq!(checks, ["fmt"], "the second check never ran");
    assert_eq!(
        finished_outcomes(&h.events()),
        [("build".to_string(), PhaseOutcome::Failed { why: FailReason::Cancelled })]
    );
    assert!(h.worker.requests.lock().unwrap().is_empty(), "no attempt was made");
    assert_eq!(h.discard_calls(), 1, "what the one check left behind is still thrown away");
}

// ---------------------------------------------------------------- reworks

#[test]
fn no_baseline_runs_before_a_rework_that_a_review_sent_back() {
    let h = with(Baseline::Record);
    h.checker.script("tests", vec![Ok(failing("not yet")), Ok(passing()), Ok(passing())]);
    h.worker.script("review", vec![Step::says(BLOCKED), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(baseline_events(&h.events()).len(), 1, "only the first time");
    let builds = h.worker.requests_for("build");
    assert_eq!(builds.len(), 2);
    assert!(builds[0].prompt.contains("Where the checks stand now"));
    assert!(!builds[1].prompt.contains("Where the checks stand now"), "{}", builds[1].prompt);
    assert!(builds[1].prompt.contains("missing tests"), "the rework still gets the blockers");
    // The rework passing again must not add a warning that the first pass did not earn.
    assert!(notes(&h.events()).is_empty(), "{:?}", notes(&h.events()));
}

#[test]
fn a_rework_of_work_accepted_without_evidence_does_not_warn_a_second_time() {
    let h = with(Baseline::Record);
    h.worker.script("review", vec![Step::says(BLOCKED), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let warnings: Vec<_> = notes(&h.events()).into_iter().filter(|(level, _)| *level == Level::Warn).collect();
    assert_eq!(warnings.len(), 1, "one warning for the one acceptance: {warnings:?}");
    assert_eq!(baseline_events(&h.events()).len(), 1);
}

// ---------------------------------------------------------------- resume

#[test]
fn a_resumed_run_with_a_complete_baseline_does_not_run_it_again_and_uses_the_stored_results() {
    let spec = mission(vec![work("build", &[])]);
    // It died right after the one baseline check was written, before anything else.
    let h = die_after(&spec, record_failing_then_passing, "baseline_finished:build", 0);
    h.workspaces.changes.store(true, Ordering::SeqCst);
    let discards_before = h.discard_calls();
    let r = resume(&h);
    assert_eq!(r.outcome(), RunOutcome::Accepted);
    assert!(!labels(&r.new).iter().any(|l| l.starts_with("baseline_")), "no second baseline: {:?}", labels(&r.new));
    // The stored result, not a fresh run of the checker, is what the worker is told.
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("- tests: failing now. Its output ended:\nnope"), "{prompt}");
    assert!(prompt.contains("## Where the checks stand now"));
    assert!(!prompt.contains("interrupted"), "nothing but the baseline was interrupted: {prompt}");
    // The leftovers of the interrupted checks were thrown away, not committed as work.
    let committed_before_an_attempt =
        r.new.iter().any(|e| matches!(e.kind, EventKind::ChangeRecorded { .. }) && e.attempt.is_none());
    assert!(!committed_before_an_attempt, "{:?}", labels(&r.new));
    assert_eq!(h.discard_calls() - discards_before, 2, "after the stored baseline, and after the attempt's checks");
    assert_eq!(r.new[0].kind, EventKind::Note { level: Level::Warn, message: "resumed after interruption".to_string() });
}

#[test]
fn a_resumed_run_with_a_partial_baseline_runs_only_the_checks_that_have_no_result_yet() {
    let p = work_checked("build", &[], &["fmt", "tests"]);
    let spec = mission(vec![p]);
    let setup = |h: Harness| {
        let mut h = h;
        h.policy.baseline = Baseline::Record;
        // If `fmt` were run again it would be seen in the new events. `tests` is run once by the
        // dead run (it runs the next check before it finds the log refuses to write its result),
        // once by the resumed baseline, and once by the attempt.
        h.checker.script("fmt", vec![Ok(passing()), Ok(passing()), Ok(passing())]);
        h.checker.script("tests", vec![Ok(failing("lost with the dead run")), Ok(failing("late")), Ok(passing())]);
        h
    };
    let h = die_after(&spec, setup, "baseline_finished:build", 0);
    let r = resume(&h);
    assert_eq!(r.outcome(), RunOutcome::Accepted);
    let ran: Vec<(String, bool)> = baseline_events(&r.new).into_iter().map(|b| (b.check, b.passed)).collect();
    assert_eq!(ran, [("tests".to_string(), false)], "only the check without a result ran");
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("- fmt: already passing"), "{prompt}");
    assert!(prompt.contains("- tests: failing now. Its output ended:\nlate"), "{prompt}");
    assert!(!prompt.contains("lost with the dead run"), "{prompt}");
}

#[test]
fn a_resumed_run_that_had_all_checks_passing_at_the_baseline_warns_and_tells_the_reviewer() {
    let spec = build_and_review();
    let setup = |h: Harness| {
        let mut h = h;
        h.policy.baseline = Baseline::Record;
        h.worker.script("review", vec![Step::says(CLEAN)]);
        h
    };
    let h = die_after(&spec, setup, "baseline_finished:build", 0);
    let r = resume(&h);
    assert_eq!(r.outcome(), RunOutcome::Accepted);
    assert!(
        notes(&r.new).iter().any(|(level, m)| *level == Level::Warn && m.contains("already passed before the work")),
        "{:?}",
        notes(&r.new)
    );
    let prompt = &h.worker.requests_for("review")[0].prompt;
    assert!(prompt.contains("Every check of `build` already passed before any work was done"), "{prompt}");
}

#[test]
fn a_phase_accepted_without_evidence_before_the_interruption_is_still_named_to_the_reviewer() {
    let spec = build_and_review();
    let setup = |h: Harness| {
        let mut h = h;
        h.policy.baseline = Baseline::Record;
        h.worker.script("review", vec![Step::says(CLEAN)]);
        h
    };
    let h = die_after(&spec, setup, "phase_finished:build", 0);
    let r = resume(&h);
    assert_eq!(r.outcome(), RunOutcome::Accepted);
    assert!(!labels(&r.new).iter().any(|l| l.starts_with("baseline_")), "{:?}", labels(&r.new));
    let prompt = &h.worker.requests_for("review")[0].prompt;
    assert!(prompt.contains("Every check of `build` already passed before any work was done"), "{prompt}");
}

#[test]
fn a_resumed_run_under_require_fails_a_complete_all_passing_baseline_without_starting_a_worker() {
    let spec = mission(vec![work("build", &[])]);
    let setup = |h: Harness| {
        let mut h = h;
        h.policy.baseline = Baseline::Require;
        h
    };
    let h = die_after(&spec, setup, "baseline_finished:build", 0);
    let r = resume(&h);
    assert_eq!(
        r.outcome(),
        RunOutcome::Failed {
            phase: Some("build".into()),
            why: FailReason::NoEvidence { checks: vec!["tests".to_string()] }
        }
    );
    assert!(h.worker.requests.lock().unwrap().is_empty(), "no worker was ever called");
}

#[test]
fn a_resumed_run_with_the_baseline_off_runs_no_baseline_and_changes_nothing_else() {
    let spec = mission(vec![work("build", &[])]);
    let h = die_after(&spec, |h| h, "attempt_started:build", 0);
    let r = resume(&h);
    assert_eq!(r.outcome(), RunOutcome::Accepted);
    assert!(baseline_events(&r.new).is_empty());
    assert!(h.worker.requests_for("build")[1].prompt.contains("interrupted"), "the old wording is kept");
}

#[test]
fn a_resumed_phase_that_already_started_attempts_is_not_given_a_fresh_baseline() {
    let spec = mission(vec![work("build", &[])]);
    // The dead run had a baseline (Record) and an attempt under way; the resumed engine also records.
    let h = die_after(&spec, record_failing_then_passing, "attempt_started:build", 0);
    let r = resume(&h);
    assert_eq!(r.outcome(), RunOutcome::Accepted);
    assert!(baseline_events(&r.new).is_empty(), "{:?}", labels(&r.new));
    let prompt = &h.worker.requests_for("build")[1].prompt;
    assert!(prompt.contains("interrupted"), "{prompt}");
    assert!(!prompt.contains("Where the checks stand now"), "only a phase's very first attempt is told: {prompt}");
}

// ---------------------------------------------------------------- proof

/// How many scripted results the fake checker still holds for `check`.
fn left_for(h: &Harness, check: &str) -> usize {
    h.checker.script.lock().unwrap().get(check).map_or(0, |q| q.len())
}

#[test]
fn proof_baseline_stops_at_first_failing_check() {
    let h = with(Baseline::Proof);
    h.checker.script("one", vec![Ok(passing()), Ok(passing())]);
    h.checker.script("two", vec![Ok(failing("red")), Ok(passing())]);
    // One result only: were the baseline to run `three`, the attempt's check would find the queue empty.
    h.checker.script("three", vec![Ok(passing()), Ok(passing())]);
    let spec = mission(vec![work_checked("build", &[], &["one", "two", "three"])]);
    let summary = h.run(&spec);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let seen: Vec<(String, bool)> = baseline_events(&h.events()).into_iter().map(|b| (b.check, b.passed)).collect();
    assert_eq!(seen, [("one".to_string(), true), ("two".to_string(), false)]);
    assert_eq!(left_for(&h, "three"), 1, "`three` ran once, after the work, and not before it");
    let seq = h.seq();
    let first_attempt = seq.iter().position(|l| l == "attempt_started:build").unwrap();
    assert_eq!(seq.iter().take(first_attempt).filter(|l| l.starts_with("baseline_finished")).count(), 2, "{seq:?}");
    assert_eq!(seq.iter().skip(first_attempt).filter(|l| l.starts_with("check_finished")).count(), 3, "{seq:?}");
}

#[test]
fn proof_baseline_runs_all_when_all_pass() {
    let h = with(Baseline::Proof);
    let spec = mission(vec![work_checked("build", &[], &["one", "two", "three"])]);
    let summary = h.run(&spec);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(baseline_events(&h.events()).len(), 3);
    let warnings: Vec<_> = notes(&h.events()).into_iter().filter(|(level, _)| *level == Level::Warn).collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].1.contains("every one of its checks already passed before the work"), "{warnings:?}");
}

#[test]
fn proof_baseline_resume_skips_when_a_fail_is_held() {
    let spec = mission(vec![work_checked("build", &[], &["one", "two"])]);
    let setup = |h: Harness| {
        let mut h = h;
        h.policy.baseline = Baseline::Proof;
        h.checker.script("one", vec![Ok(failing("red")), Ok(passing())]);
        h
    };
    let h = die_after(&spec, setup, "baseline_finished:build", 0);
    let r = resume(&h);
    assert_eq!(r.outcome(), RunOutcome::Accepted);
    assert!(!labels(&r.new).iter().any(|l| l.starts_with("baseline_")), "{:?}", labels(&r.new));
    let before_attempt = labels(&r.new).iter().take_while(|l| *l != "attempt_started:build").filter(|l| l.starts_with("check_")).count();
    assert_eq!(before_attempt, 0, "no check ran before the work: {:?}", labels(&r.new));
}

#[test]
fn proof_baseline_prompt_names_unrun_checks() {
    let h = with(Baseline::Proof);
    h.checker.script("two", vec![Ok(failing("red")), Ok(passing())]);
    let spec = mission(vec![work_checked("build", &[], &["one", "two", "three"])]);
    h.run(&spec);
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("- two: failing now."), "{prompt}");
    assert!(prompt.contains("Not run before the work: three. They were not run"), "{prompt}");
    assert!(!prompt.contains("- three: already passing") && !prompt.contains("- three: failing now"), "{prompt}");
}
