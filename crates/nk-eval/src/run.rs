//! Running a case: one fresh repo per trial, the mission, then the graders.

use crate::case::{Case, Expect};
use crate::evidence::{phase_evidence, read_log};
use crate::git::git_os;
use crate::tokens::{Tokens, tokens_of};
use nk_core::{
    CancelToken, CheckSpec, Checker, EventKind, FailReason, Fault, MissionRunner, Outcome, RunId, RunOutcome, RunSummary,
};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// How one grader judged one trial.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraderResult {
    /// The grader's name from `case.json`.
    pub name: String,
    /// True when the grader command exited 0.
    pub passed: bool,
    /// The exit code, or `None` when it was killed or never ran.
    pub exit_code: Option<i32>,
    /// The end of its output, or the reason it could not run.
    pub output_tail: String,
}

/// Everything recorded about one trial of a case.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrialResult {
    /// 1 for the first trial.
    pub trial: u32,
    /// How the run ended. `None` when the runner itself failed (see `error`).
    pub outcome: Option<RunOutcome>,
    /// Set when the runner returned a fault instead of a summary.
    pub error: Option<String>,
    /// One entry per grader. Empty when the runner failed, because there was nothing to grade.
    pub graders: Vec<GraderResult>,
    /// True only when the run was accepted and every grader passed.
    pub passed: bool,
    /// Wall-clock time of the run in milliseconds.
    pub duration_ms: u64,
    /// Money the run spent. `None` when any attempt had no cost, or the run never finished.
    pub cost_usd: Option<f64>,
    /// Worker attempts the run used.
    pub attempts: u32,
    /// The run's event log, when the runner got far enough to have one.
    pub log_path: Option<PathBuf>,
    /// Work phases of the run that passed and were proved: a check failed before the work (the
    /// engine's baseline) and passed after it. Zero when the log has no baseline.
    #[serde(default)]
    pub proved_phases: u32,
    /// Work phases that passed with a baseline in which no check went from failing to
    /// passing: every check had already passed, so they show nothing about the work.
    #[serde(default)]
    pub not_proved_phases: u32,
    /// Tokens of every attempt the run finished, from the run's own events. `None` ("unknown") when the
    /// events hold no token count, never 0.
    #[serde(default)]
    pub tokens: Option<Tokens>,
    /// Why a trial that ran failed although its graders may have passed: the run did not end the way the case expects.
    /// `None` when the trial passed or only a grader failed.
    #[serde(default)]
    pub reason: Option<String>,
}

/// All trials of one case.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseResult {
    /// The case's name.
    pub name: String,
    /// One entry per trial, in order.
    pub trials: Vec<TrialResult>,
}

/// Runs `case` `trials` times, one after another, and records each trial.
///
/// Every trial rebuilds the starting repo in a new temporary folder, points a copy of the
/// mission at it, runs it through `runner`, then runs the graders with `checker` on a
/// fresh checkout of the branch the run produced. A trial passes only when the run was
/// accepted *and* every grader passed. A runner fault is recorded as a failed trial; a
/// fault while building the repo means the eval itself is broken and is returned.
pub fn run_case(
    case: &Case,
    runner: &dyn MissionRunner,
    checker: &dyn Checker,
    trials: u32,
) -> Outcome<CaseResult> {
    case.validate()?;
    if trials == 0 {
        return Err(Fault::invalid(format!("eval case {} asked to run zero trials", case.name)));
    }
    let cancel = CancelToken::new();
    let mut results = Vec::new();
    for n in 1..=trials {
        results.push(run_trial(case, n, runner, checker, &cancel)?);
    }
    Ok(CaseResult { name: case.name.clone(), trials: results })
}

fn run_trial(
    case: &Case,
    trial: u32,
    runner: &dyn MissionRunner,
    checker: &dyn Checker,
    cancel: &CancelToken,
) -> Outcome<TrialResult> {
    let sandbox = tempfile::tempdir().map_err(|e| Fault::io(format!("create trial folder: {e}")))?;
    let repo = sandbox.path().join("repo");
    case.repo.materialize(&repo)?;

    let mut spec = case.mission.clone();
    spec.repo = Some(repo.clone());
    spec.base = None;

    let started = Instant::now();
    let ran = runner.run(&spec, cancel);
    let wall_ms = started.elapsed().as_millis() as u64;
    let summary = match ran {
        Ok(summary) => summary,
        Err(fault) => {
            return Ok(TrialResult {
                trial,
                outcome: None,
                error: Some(fault.to_string()),
                graders: Vec::new(),
                passed: false,
                duration_ms: wall_ms,
                cost_usd: None,
                attempts: 0,
                log_path: None,
                proved_phases: 0,
                not_proved_phases: 0,
                tokens: None,
                reason: None,
            });
        }
    };

    let graders = grade(case, &repo, &summary, checker, cancel);
    let reason = unmet_expectation(case.expect, &summary.outcome);
    let passed = reason.is_none() && graders.iter().all(|g| g.passed);
    let events = read_log(&summary.log_path);
    let evidence = phase_evidence(&events);
    let tokens = tokens_of(&events);
    Ok(TrialResult {
        trial,
        outcome: Some(summary.outcome),
        error: None,
        graders,
        passed,
        duration_ms: summary.duration_ms,
        cost_usd: summary.cost_usd,
        attempts: summary.attempts,
        log_path: Some(summary.log_path),
        proved_phases: evidence.proved,
        not_proved_phases: evidence.not_proved,
        tokens,
        reason,
    })
}

/// Why `outcome` is not what the case expects, or `None` when it is. A review that could not be resolved is matched on the
/// engine's own failure reason, never on text.
fn unmet_expectation(expect: Expect, outcome: &RunOutcome) -> Option<String> {
    match (expect, outcome) {
        (Expect::Accepted, RunOutcome::Accepted) => None,
        (Expect::Accepted, other) => Some(format!("the run did not end accepted: {other:?}")),
        (Expect::ReviewBlocked, RunOutcome::Failed { why: FailReason::ReviewBlocked { .. }, .. }) => None,
        (Expect::ReviewBlocked, RunOutcome::Accepted) => Some("expected a review to block, but the run was accepted".to_string()),
        (Expect::ReviewBlocked, other) => Some(format!("expected a review to block, but the run ended {other:?}")),
    }
}

/// Runs every grader on a fresh checkout of the run's branch. A grader never stops the
/// others; a grader that cannot run counts as failed, with the reason in its output.
fn grade(
    case: &Case,
    repo: &Path,
    summary: &RunSummary,
    checker: &dyn Checker,
    cancel: &CancelToken,
) -> Vec<GraderResult> {
    let branch = run_branch(&summary.log_path, &summary.run);
    let checkout = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(e) => return fail_all(&case.graders, &format!("could not create a folder to grade in: {e}")),
    };
    let work = checkout.path().join("work");
    if let Err(fault) = clone_branch(repo, &branch, &work) {
        return fail_all(&case.graders, &format!("could not check out branch {branch}: {fault}"));
    }
    case.graders
        .iter()
        .map(|grader| match checker.run(grader, &work, cancel) {
            Ok(r) => GraderResult {
                name: grader.name.clone(),
                passed: r.passed,
                exit_code: r.exit_code,
                output_tail: r.output_tail,
            },
            Err(fault) => failed_grader(grader, &fault.to_string()),
        })
        .collect()
}

fn failed_grader(grader: &CheckSpec, why: &str) -> GraderResult {
    GraderResult { name: grader.name.clone(), passed: false, exit_code: None, output_tail: why.to_string() }
}

fn fail_all(graders: &[CheckSpec], why: &str) -> Vec<GraderResult> {
    graders.iter().map(|g| failed_grader(g, why)).collect()
}

/// A fresh single-branch clone of `branch` from `repo`, into `dest`.
fn clone_branch(repo: &Path, branch: &str, dest: &Path) -> Outcome<()> {
    git_os(
        None,
        &[
            OsStr::new("clone"),
            OsStr::new("-q"),
            OsStr::new("--no-hardlinks"),
            OsStr::new("--single-branch"),
            OsStr::new("--branch"),
            OsStr::new(branch),
            OsStr::new("--"),
            repo.as_os_str(),
            dest.as_os_str(),
        ],
    )
    .map(|_| ())
}

/// The branch a run worked on: the one its `WorkspaceReady` event names, or else the
/// engine's `nk/<run-id>` convention when the log cannot be read.
fn run_branch(log: &Path, run: &RunId) -> String {
    read_log(log)
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::WorkspaceReady { branch, .. } if !branch.is_empty() => Some(branch),
            _ => None,
        })
        .next_back()
        .unwrap_or_else(|| format!("nk/{run}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use nk_core::{Event, FaultKind};

    #[test]
    fn a_case_that_passes_every_trial_scores_all_trials_pass() {
        let env = Env::new(&[("seed.txt", "start")], &[grader_contains("has-ok", "out.txt", "ok")]);
        let runner = FakeRunner::new(vec![Step::accepted(&[("out.txt", "ok")]); 3]);
        let result = run_case(&env.case, &runner, &ShChecker, 3).unwrap();
        assert_eq!(result.trials.len(), 3);
        assert!(result.trials.iter().all(|t| t.passed), "{result:?}");
        assert_eq!(result.trials[2].trial, 3);
        assert_eq!(result.trials[0].attempts, 2);
        assert_eq!(result.trials[0].cost_usd, Some(0.5));
        assert!(result.trials[0].log_path.is_some());
    }

    #[test]
    fn run_results_fold_into_a_report_with_the_right_pass_rate() {
        let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
        let runner = FakeRunner::new(vec![
            Step::accepted(&[("out.txt", "ok")]),
            Step::accepted(&[("out.txt", "no")]),
        ]);
        let result = run_case(&env.case, &runner, &ShChecker, 2).unwrap();
        let report = crate::Report::from_results(vec![result], 1);
        assert_eq!(report.overall.passed_trials, 1);
        assert!(!report.overall.all_trials_pass);
        assert_eq!(report.overall.mean_cost_usd, Some(0.5));
    }

    #[test]
    fn a_case_that_passes_some_trials_records_each_one_separately() {
        let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
        let runner = FakeRunner::new(vec![
            Step::accepted(&[("out.txt", "ok")]),
            Step::accepted(&[("out.txt", "wrong")]),
            Step::accepted(&[("out.txt", "ok")]),
        ]);
        let result = run_case(&env.case, &runner, &ShChecker, 3).unwrap();
        let passed: Vec<bool> = result.trials.iter().map(|t| t.passed).collect();
        assert_eq!(passed, [true, false, true]);
    }

    #[test]
    fn a_failed_mission_fails_the_trial_even_when_its_files_would_pass_the_graders() {
        let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
        let failed = RunOutcome::Failed { phase: Some("build".into()), why: nk_core::FailReason::TimedOut };
        let runner = FakeRunner::new(vec![Step::ending(&[("out.txt", "ok")], failed.clone())]);
        let result = run_case(&env.case, &runner, &ShChecker, 1).unwrap();
        let trial = &result.trials[0];
        assert!(!trial.passed);
        assert_eq!(trial.outcome, Some(failed));
        assert!(trial.graders[0].passed, "graders still run and report on a failed run");
    }

    fn blocked() -> RunOutcome {
        RunOutcome::Failed {
            phase: Some("review".into()),
            why: nk_core::FailReason::ReviewBlocked { blockers: vec!["missing tests".into()] },
        }
    }

    #[test]
    fn expect_review_blocked_passes_on_blocked_review() {
        let mut env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
        env.case.expect = Expect::ReviewBlocked;
        let runner = FakeRunner::new(vec![Step::ending(&[("out.txt", "ok")], blocked())]);
        let trial = &run_case(&env.case, &runner, &ShChecker, 1).unwrap().trials[0];
        assert!(trial.passed, "{trial:?}");
        assert!(trial.graders[0].passed, "graders ran on the run's branch");
        assert_eq!(trial.reason, None);

        // A grader that fails still fails the trial.
        let runner = FakeRunner::new(vec![Step::ending(&[("out.txt", "no")], blocked())]);
        assert!(!run_case(&env.case, &runner, &ShChecker, 1).unwrap().trials[0].passed);
    }

    #[test]
    fn expect_review_blocked_fails_when_accepted() {
        let mut env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
        env.case.expect = Expect::ReviewBlocked;
        let runner = FakeRunner::new(vec![Step::accepted(&[("out.txt", "ok")])]);
        let trial = &run_case(&env.case, &runner, &ShChecker, 1).unwrap().trials[0];
        assert!(!trial.passed);
        assert!(trial.reason.as_deref().unwrap().contains("accepted"), "{trial:?}");
    }

    #[test]
    fn expect_review_blocked_fails_on_work_phase_failure() {
        let mut env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
        env.case.expect = Expect::ReviewBlocked;
        for why in [
            nk_core::FailReason::TimedOut,
            nk_core::FailReason::ReviewUnreadable,
            nk_core::FailReason::Cancelled,
        ] {
            let ended = RunOutcome::Failed { phase: Some("build".into()), why };
            let runner = FakeRunner::new(vec![Step::ending(&[("out.txt", "ok")], ended)]);
            let trial = &run_case(&env.case, &runner, &ShChecker, 1).unwrap().trials[0];
            assert!(!trial.passed);
            assert!(trial.reason.is_some(), "{trial:?}");
        }
    }

    #[test]
    fn a_grader_that_fails_overrules_an_accepted_run() {
        let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok"), grader_contains("has-extra", "e.txt", "e")]);
        let runner = FakeRunner::new(vec![Step::accepted(&[("out.txt", "ok")])]);
        let result = run_case(&env.case, &runner, &ShChecker, 1).unwrap();
        let trial = &result.trials[0];
        assert_eq!(trial.outcome, Some(RunOutcome::Accepted));
        assert!(!trial.passed);
        let verdicts: Vec<(&str, bool)> = trial.graders.iter().map(|g| (g.name.as_str(), g.passed)).collect();
        assert_eq!(verdicts, [("has-ok", true), ("has-extra", false)], "one failure must not hide the others");
    }

    #[test]
    fn a_runner_fault_is_a_failed_trial_and_the_next_trial_still_runs() {
        let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
        let runner = FakeRunner::new(vec![
            Step::fault(Fault::new(FaultKind::Io, "disk on fire")),
            Step::accepted(&[("out.txt", "ok")]),
        ]);
        let result = run_case(&env.case, &runner, &ShChecker, 2).unwrap();
        assert!(!result.trials[0].passed);
        assert_eq!(result.trials[0].outcome, None);
        assert_eq!(result.trials[0].error.as_deref(), Some("disk on fire"));
        assert!(result.trials[0].graders.is_empty());
        assert!(result.trials[1].passed);
    }

    #[test]
    fn every_trial_starts_from_a_clean_copy_of_the_repo() {
        let env = Env::new(&[("seed.txt", "start")], &[grader_command("no-leftover", "test ! -e leftover")]);
        let runner = FakeRunner::new(vec![
            Step::accepted(&[("leftover", "x")]),
            Step::accepted(&[("other", "y")]),
        ]);
        let result = run_case(&env.case, &runner, &ShChecker, 2).unwrap();
        let passed: Vec<bool> = result.trials.iter().map(|t| t.passed).collect();
        assert_eq!(passed, [false, true], "trial 2 must not see trial 1's file");
    }

    #[test]
    fn the_mission_is_pointed_at_the_copy_and_never_sees_the_graders() {
        let env = Env::new(&[("seed.txt", "start")], &[grader_command("secret-grader", "true")]);
        let runner = FakeRunner::new(vec![Step::accepted(&[("out.txt", "ok")])]);
        run_case(&env.case, &runner, &ShChecker, 1).unwrap();
        let seen = runner.seen_specs();
        assert_eq!(seen.len(), 1);
        let repo = seen[0].repo.clone().unwrap();
        assert_ne!(Some(repo.as_path()), env.source_dir());
        assert_eq!(seen[0].base, None, "a stale base from the mission file must not survive");
        assert!(!format!("{:?}", seen[0]).contains("secret-grader"));
    }

    #[test]
    fn graders_see_the_run_branch_not_the_base_commit() {
        // The runner's branch holds out.txt; the base commit does not.
        let env = Env::new(&[("seed.txt", "start")], &[grader_command("seed-and-out", "test -e seed.txt && test -e out.txt")]);
        let runner = FakeRunner::new(vec![Step::accepted(&[("out.txt", "ok")])]);
        let result = run_case(&env.case, &runner, &ShChecker, 1).unwrap();
        assert!(result.trials[0].passed, "{result:?}");
    }

    #[test]
    fn a_run_with_no_branch_fails_its_graders_with_the_reason() {
        let env = Env::new(&[], &[grader_command("anything", "true")]);
        let runner = FakeRunner::new(vec![Step::accepted(&[("out.txt", "ok")]).without_branch()]);
        let result = run_case(&env.case, &runner, &ShChecker, 1).unwrap();
        let grader = &result.trials[0].graders[0];
        assert!(!grader.passed);
        assert!(grader.output_tail.contains("could not check out branch"), "{}", grader.output_tail);
        assert!(!result.trials[0].passed);
    }

    #[test]
    fn the_branch_is_read_from_the_log_and_falls_back_to_the_naming_rule() {
        let dir = tempfile::tempdir().unwrap();
        let run = RunId::new(5, 1);
        let log = dir.path().join("events.jsonl");
        let ready = Event {
            seq: 1,
            at_ms: 1,
            run: run.clone(),
            phase: None,
            attempt: None,
            kind: EventKind::WorkspaceReady { path: "/w".into(), branch: "custom/branch".into(), base_commit: "c".into() },
        };
        std::fs::write(&log, format!("{}\n{{\"torn", serde_json::to_string(&ready).unwrap())).unwrap();
        assert_eq!(run_branch(&log, &run), "custom/branch");
        assert_eq!(run_branch(&dir.path().join("missing.jsonl"), &run), format!("nk/{run}"));
    }

    #[test]
    fn asking_for_zero_trials_or_a_case_with_no_graders_is_refused() {
        let mut env = Env::new(&[], &[grader_command("g", "true")]);
        let runner = FakeRunner::new(vec![]);
        assert!(run_case(&env.case, &runner, &ShChecker, 0).is_err());
        env.case.graders.clear();
        assert!(run_case(&env.case, &runner, &ShChecker, 1).is_err());
    }

    #[test]
    fn a_missing_repo_source_is_an_error_not_a_failed_trial() {
        let mut env = Env::new(&[], &[grader_command("g", "true")]);
        env.case.repo = crate::case::RepoSource::Folder(env.root.path().join("does-not-exist"));
        let runner = FakeRunner::new(vec![Step::accepted(&[])]);
        let err = run_case(&env.case, &runner, &ShChecker, 1).unwrap_err();
        assert_eq!(err.kind, FaultKind::Invalid);
    }

    #[test]
    fn each_trial_records_how_many_of_its_phases_were_proved_and_not_proved() {
        let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
        let proved_and_not = Step::accepted(&[("out.txt", "ok")])
            .with_work_phase("build", &[("tests", false, true)])
            .with_work_phase("docs", &[("exists", true, true)])
            .with_work_phase("lint", &[("lint", true, true)]);
        let runner = FakeRunner::new(vec![proved_and_not, Step::accepted(&[("out.txt", "ok")])]);
        let result = run_case(&env.case, &runner, &ShChecker, 2).unwrap();
        let (first, second) = (&result.trials[0], &result.trials[1]);
        assert_eq!((first.proved_phases, first.not_proved_phases), (1, 2));
        assert_eq!((second.proved_phases, second.not_proved_phases), (0, 0), "a log with no baseline counts nothing");
        assert!(first.passed, "evidence is recorded, it never changes whether a trial passed");
    }

    #[test]
    fn a_trial_whose_runner_failed_has_no_evidence() {
        let env = Env::new(&[], &[grader_command("g", "true")]);
        let runner = FakeRunner::new(vec![Step::fault(Fault::new(FaultKind::Io, "boom"))]);
        let result = run_case(&env.case, &runner, &ShChecker, 1).unwrap();
        assert_eq!((result.trials[0].proved_phases, result.trials[0].not_proved_phases), (0, 0));
    }
}
