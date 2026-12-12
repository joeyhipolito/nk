//! Reading run folders into plain facts about each run.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nk_core::{
    AttemptResult, Event, EventKind, FailReason, Fault, Outcome, PhaseKind, PhaseOutcome, RunOutcome, Runtime, Tier,
    WorkerExit,
};
use nk_log::{EVENTS_FILE, PhaseState, PhaseStatus, RunState, TokenTotals, read_events};
use serde::{Deserialize, Serialize};

use crate::evidence::{Evidence, evidence_of};

/// How a run stands, for counting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Every phase passed its checks and reviews.
    Accepted,
    Failed,
    /// Stopped on request. A cancelled run says nothing about how well the engine works.
    Cancelled,
    /// No `RunFinished` yet. A run whose process died also looks like this.
    Running,
    /// The log could not be read; see `RunFacts::unreadable`.
    Unreadable,
}

/// One attempt at a phase.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptFacts {
    pub number: u32,
    pub runtime: Option<Runtime>,
    pub model: Option<String>,
    pub tier: Option<Tier>,
    pub duration_ms: Option<u64>,
    /// `None` when the attempt reported no cost or never finished. Never zero by guess.
    pub cost_usd: Option<f64>,
    /// The worker completed and every check that ran passed.
    pub ok: bool,
}

/// One phase of a run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PhaseFacts {
    pub id: String,
    /// `None` when the phase never started (skipped, or the run ended first).
    pub kind: Option<PhaseKind>,
    pub persona: Option<String>,
    pub status: PhaseStatus,
    /// Attempts that started, including rework after a review found blockers.
    pub attempts: u32,
    /// Tiers used, each once, in the order first used.
    pub tiers: Vec<Tier>,
    /// Models used, each once, in the order first used.
    pub models: Vec<String>,
    /// Checks that failed, counted over every attempt.
    pub checks_failed: u32,
    /// Review verdicts given (zero for a work phase).
    pub review_rounds: u32,
    /// Some verdict of this review listed a blocker.
    pub found_blockers: bool,
    /// The phase passed and its first attempt was already acceptable.
    pub passed_first_attempt: bool,
    pub attempt_list: Vec<AttemptFacts>,
    /// What the baseline (the checks run before the work) showed. A log with no baseline, as
    /// every older run has, reads as `Unknown`.
    #[serde(default)]
    pub evidence: Evidence,
}

/// Everything the statistics need to know about one run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunFacts {
    pub run: String,
    /// The run's folder.
    pub dir: PathBuf,
    pub title: Option<String>,
    pub repo: Option<PathBuf>,
    pub status: RunStatus,
    /// Why the log could not be read, when `status` is `Unreadable`.
    pub unreadable: Option<String>,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    /// When the latest event happened.
    pub last_event_ms: Option<u64>,
    /// Finish minus start, for a finished run.
    pub duration_ms: Option<u64>,
    /// The kind of the failure that ended a failed run (see [`failure_kind`]).
    pub failure: Option<String>,
    /// The phase that failed first, for a failed run.
    pub failed_phase: Option<String>,
    /// Total cost. `None` when any attempt reported none, or never finished.
    pub cost_usd: Option<f64>,
    pub attempts: u32,
    /// Tokens of the attempts that finished, by kind.
    pub tokens: TokenTotals,
    /// Time the run spent waiting for a person to answer. A question still open counts up
    /// to the end of the run, or to the last event of a run that has not finished.
    pub human_wait_ms: u64,
    /// The engine gave up on a phase because it failed the same way twice.
    pub stopped_on_repeat: bool,
    pub over_budget: bool,
    /// The findings a review of a fix left open in this run's work, counted (each text once). Left out of the JSON when zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub open_in_work: u32,
    /// The findings left open in code the run did not change.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub open_elsewhere: u32,
    /// The branch the mission said the run starts from (its spec's `base`). A run is a follow-up of the run `nk/<id>` names
    /// when it starts from that run's branch. Left out of the JSON when the mission names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub phases: Vec<PhaseFacts>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl RunFacts {
    /// All the findings left open, in the run's work and in code it did not change.
    pub fn open_findings(&self) -> u32 {
        self.open_in_work + self.open_elsewhere
    }

    /// The run this one is a follow-up of, by name, when its mission starts from that run's branch `nk/<id>`.
    pub fn follow_up_of(&self) -> Option<&str> {
        self.base.as_deref()?.strip_prefix("nk/").filter(|id| !id.is_empty() && *id != self.run)
    }
}

/// The name of a failure reason, as used in `RunFacts::failure` and the summary.
pub fn failure_kind(why: &FailReason) -> &'static str {
    match why {
        FailReason::CheckFailed { .. } => "check_failed",
        FailReason::ReviewBlocked { .. } => "review_blocked",
        FailReason::ReviewUnreadable => "review_unreadable",
        FailReason::WorkerFailed { .. } => "worker_failed",
        FailReason::TimedOut => "timed_out",
        FailReason::Cancelled => "cancelled",
        FailReason::Rejected { .. } => "rejected",
        FailReason::DependencyFailed { .. } => "dependency_failed",
        FailReason::Unchecked => "unchecked",
        FailReason::Internal { .. } => "internal",
        FailReason::OverBudget { .. } => "over_budget",
        FailReason::NoEvidence { .. } => "no_evidence",
    }
}

/// Reads every run folder under `runs_dir`.
///
/// Each sub-folder gives one [`RunFacts`], sorted by start time (runs with no start time
/// last, by folder name). A folder whose log is missing, empty or damaged becomes an entry
/// with status `Unreadable` and the reason; it never fails the scan. Files and folders whose
/// names start with `.` are skipped. A `runs_dir` that does not exist has no runs, so the
/// result is empty; one that cannot be listed is an `Io` fault. Nothing is written.
pub fn scan(runs_dir: impl AsRef<Path>) -> Outcome<Vec<RunFacts>> {
    let runs_dir = runs_dir.as_ref();
    let entries = match fs::read_dir(runs_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Fault::io(format!("cannot list the runs folder {}: {e}", runs_dir.display()))),
    };
    let mut all = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Fault::io(format!("cannot list the runs folder {}: {e}", runs_dir.display())))?;
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !dir.is_dir() {
            continue;
        }
        all.push(read_run(&dir, &name));
    }
    all.sort_by(|a, b| {
        (a.started_at_ms.is_none(), a.started_at_ms, &a.run).cmp(&(b.started_at_ms.is_none(), b.started_at_ms, &b.run))
    });
    Ok(all)
}

fn read_run(dir: &Path, name: &str) -> RunFacts {
    let log = dir.join(EVENTS_FILE);
    if !log.is_file() {
        return unreadable(dir, name, format!("no {EVENTS_FILE} in the run folder"));
    }
    match read_events(&log) {
        Ok(events) if events.is_empty() => unreadable(dir, name, "the log has no events".to_string()),
        Ok(events) => facts_from_events(dir, &events),
        Err(fault) => unreadable(dir, name, fault.message),
    }
}

fn unreadable(dir: &Path, name: &str, reason: String) -> RunFacts {
    RunFacts {
        run: name.to_string(),
        dir: dir.to_path_buf(),
        title: None,
        repo: None,
        status: RunStatus::Unreadable,
        unreadable: Some(reason),
        started_at_ms: None,
        finished_at_ms: None,
        last_event_ms: None,
        duration_ms: None,
        failure: None,
        failed_phase: None,
        cost_usd: None,
        attempts: 0,
        tokens: TokenTotals::default(),
        human_wait_ms: 0,
        stopped_on_repeat: false,
        over_budget: false,
        open_in_work: 0,
        open_elsewhere: 0,
        base: None,
        phases: Vec::new(),
    }
}

/// The facts of one run from its events (which must be whole and in order, as
/// `read_events` gives them). `dir` is only recorded. With no events the entry is
/// `Unreadable`.
pub fn facts_from_events(dir: &Path, events: &[Event]) -> RunFacts {
    let name = || dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let Some(first) = events.first() else {
        return unreadable(dir, &name(), "the log has no events".to_string());
    };
    let state = RunState::fold(events);
    let personas = personas_of(events);
    let started_at_ms = state.started_at_ms.or(Some(first.at_ms));
    let status = match &state.outcome {
        Some(RunOutcome::Accepted) => RunStatus::Accepted,
        Some(RunOutcome::Failed { .. }) => RunStatus::Failed,
        Some(RunOutcome::Cancelled) => RunStatus::Cancelled,
        None => RunStatus::Running,
    };
    let (failure, failed_phase) = match &state.outcome {
        Some(RunOutcome::Failed { phase, why }) => (Some(failure_kind(why).to_string()), phase.as_ref().map(|p| p.to_string())),
        _ => (None, None),
    };
    let phases: Vec<PhaseFacts> = state.phases.iter().map(|p| phase_facts(p, &personas, events)).collect();
    let unfinished = state.phases.iter().flat_map(|p| &p.attempts).any(|a| a.result.is_none());
    let cost_usd = if unfinished { None } else { state.cost_usd };
    let end = state.finished_at_ms.or(state.last_event_ms).unwrap_or(first.at_ms);
    let human_wait_ms = state
        .questions
        .iter()
        .map(|q| q.answered_at_ms.unwrap_or(end).saturating_sub(q.asked_at_ms))
        .sum();
    let stopped_on_repeat = state.notes.iter().any(|n| n.message.contains("the failure repeated exactly"));
    let over_budget = matches!(&state.outcome, Some(RunOutcome::Failed { why: FailReason::OverBudget { .. }, .. }))
        || events.iter().any(|e| {
            matches!(&e.kind, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: FailReason::OverBudget { .. } } })
                || matches!(&e.kind, EventKind::HumanAsked { ask } if ask.title.ends_with("has reached the budget"))
        });
    RunFacts {
        run: state.run.as_ref().map(|r| r.to_string()).unwrap_or_else(name),
        dir: dir.to_path_buf(),
        title: state.title.clone(),
        repo: state.repo.clone(),
        status,
        unreadable: None,
        started_at_ms,
        finished_at_ms: state.finished_at_ms,
        last_event_ms: state.last_event_ms,
        duration_ms: state.finished_at_ms.zip(started_at_ms).map(|(f, s)| f.saturating_sub(s)),
        failure,
        failed_phase,
        cost_usd,
        attempts: state.attempts,
        tokens: state.tokens.clone(),
        human_wait_ms,
        stopped_on_repeat,
        over_budget,
        open_in_work: state.open_in_work.len() as u32,
        open_elsewhere: state.open_elsewhere.len() as u32,
        base: events.iter().find_map(|e| match &e.kind {
            EventKind::RunStarted { spec, .. } => Some(spec.base.clone()),
            _ => None,
        })
        .flatten(),
        phases,
    }
}

/// Each phase's persona, from the mission spec in `RunStarted`.
fn personas_of(events: &[Event]) -> Vec<(String, String)> {
    events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::RunStarted { spec, .. } => Some(
                spec.phases
                    .iter()
                    .filter_map(|p| p.persona.clone().map(|persona| (p.id.to_string(), persona)))
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default()
}

fn phase_facts(phase: &PhaseState, personas: &[(String, String)], events: &[Event]) -> PhaseFacts {
    let attempt_list: Vec<AttemptFacts> = phase
        .attempts
        .iter()
        .map(|a| AttemptFacts {
            number: a.number,
            runtime: a.runtime,
            model: a.model.clone(),
            tier: a.tier,
            duration_ms: a.finished_at_ms.zip(a.started_at_ms).map(|(f, s)| f.saturating_sub(s)),
            cost_usd: a.result.as_ref().and_then(|r| r.usage.cost_usd),
            ok: attempt_ok(a.result.as_ref(), a.checks.iter().map(|c| c.passed)),
        })
        .collect();
    let mut tiers: Vec<Tier> = Vec::new();
    let mut models: Vec<String> = Vec::new();
    for a in &attempt_list {
        if let Some(t) = a.tier
            && !tiers.contains(&t)
        {
            tiers.push(t);
        }
        if let Some(m) = &a.model
            && !models.contains(m)
        {
            models.push(m.clone());
        }
    }
    let checks_failed = phase.attempts.iter().flat_map(|a| &a.checks).filter(|c| c.passed == Some(false)).count() as u32;
    PhaseFacts {
        id: phase.id.to_string(),
        kind: phase.kind,
        persona: personas.iter().find(|(id, _)| id == phase.id.as_str()).map(|(_, p)| p.clone()),
        status: phase.status,
        attempts: phase.attempts.len() as u32,
        tiers,
        models,
        checks_failed,
        review_rounds: phase.reviews.len() as u32,
        found_blockers: phase.reviews.iter().any(|r| !r.blockers.is_empty()),
        passed_first_attempt: phase.status == PhaseStatus::Passed && attempt_list.first().is_some_and(|a| a.ok),
        attempt_list,
        evidence: evidence_of(&phase.id, phase.kind, events),
    }
}

/// An attempt is acceptable when its worker completed and no check that ran failed.
fn attempt_ok(result: Option<&AttemptResult>, checks: impl Iterator<Item = Option<bool>>) -> bool {
    let completed = result.is_some_and(|r| r.exit == WorkerExit::Completed);
    completed && checks.into_iter().all(|passed| passed == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;

    #[test]
    fn an_accepted_run_gives_its_facts() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(1, 1_000_000);
        s.start(
            "Add parser",
            Some("/r/app"),
            &[("build", PhaseKind::Work, Some("senior-backend-engineer")), ("review", PhaseKind::Review, Some("staff-code-reviewer"))],
        );
        s.work_ok("build", "sonnet", Tier::Work, Some(0.5), 60_000, 1_000, 200);
        s.review_pass("review", "opus", Tier::Think, Some(0.25), 30_000);
        s.finish(RunOutcome::Accepted);
        s.write(dir.path());

        let facts = scan(dir.path()).unwrap();
        assert_eq!(facts.len(), 1);
        let f = &facts[0];
        assert_eq!(f.run, s.run_id());
        assert_eq!(f.title.as_deref(), Some("Add parser"));
        assert_eq!(f.repo, Some(PathBuf::from("/r/app")));
        assert_eq!(f.status, RunStatus::Accepted);
        assert_eq!(f.started_at_ms, Some(1_000_000));
        assert_eq!(f.duration_ms, Some(90_000));
        assert_eq!(f.cost_usd, Some(0.75));
        assert_eq!(f.attempts, 2);
        assert_eq!((f.tokens.input, f.tokens.output), (2_000, 400));
        assert_eq!((f.failure.clone(), f.failed_phase.clone()), (None, None));
        let build = &f.phases[0];
        assert_eq!(build.kind, Some(PhaseKind::Work));
        assert_eq!(build.persona.as_deref(), Some("senior-backend-engineer"));
        assert_eq!((build.attempts, build.checks_failed, build.review_rounds), (1, 0, 0));
        assert!(build.passed_first_attempt);
        assert_eq!(build.tiers, vec![Tier::Work]);
        assert_eq!(build.models, vec!["sonnet".to_string()]);
        let review = &f.phases[1];
        assert_eq!((review.kind, review.review_rounds, review.found_blockers), (Some(PhaseKind::Review), 1, false));
    }

    #[test]
    fn a_retry_on_a_higher_tier_after_a_failed_check_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(2, 5_000);
        s.start("Fix bug", None, &[("fix", PhaseKind::Work, None)]);
        s.work_failed_check("fix", 1, "sonnet", Tier::Work, Some(0.1), "tests");
        s.work_ok_attempt("fix", 2, "opus", Tier::Think, Some(0.3), 10_000);
        s.pass_phase("fix");
        s.finish(RunOutcome::Accepted);
        s.write(dir.path());

        let f = &scan(dir.path()).unwrap()[0];
        let p = &f.phases[0];
        assert_eq!((p.attempts, p.checks_failed), (2, 1));
        assert!(!p.passed_first_attempt, "the first attempt failed a check");
        assert_eq!(p.tiers, vec![Tier::Work, Tier::Think]);
        assert_eq!(p.models, vec!["sonnet".to_string(), "opus".to_string()]);
        assert_eq!(f.cost_usd, Some(0.4));
        assert_eq!(f.repo, None);
    }

    #[test]
    fn a_failed_run_names_its_failure_and_phase() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(3, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.work_failed_check("a", 1, "sonnet", Tier::Work, Some(0.1), "tests");
        s.fail_phase("a", FailReason::CheckFailed { check: "tests".into() });
        s.finish(RunOutcome::Failed { phase: Some("a".into()), why: FailReason::CheckFailed { check: "tests".into() } });
        s.write(dir.path());

        let f = &scan(dir.path()).unwrap()[0];
        assert_eq!(f.status, RunStatus::Failed);
        assert_eq!(f.failure.as_deref(), Some("check_failed"));
        assert_eq!(f.failed_phase.as_deref(), Some("a"));
    }

    #[test]
    fn one_attempt_with_no_cost_makes_the_run_cost_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(4, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None), ("b", PhaseKind::Work, None)]);
        s.work_ok("a", "sonnet", Tier::Work, Some(0.5), 1_000, 10, 10);
        s.work_ok("b", "sonnet", Tier::Work, None, 1_000, 10, 10);
        s.finish(RunOutcome::Accepted);
        s.write(dir.path());

        assert_eq!(scan(dir.path()).unwrap()[0].cost_usd, None);
    }

    #[test]
    fn an_attempt_that_never_finished_makes_the_cost_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(5, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.attempt_started("a", 1, "sonnet", Tier::Work);
        s.write(dir.path());

        let f = &scan(dir.path()).unwrap()[0];
        assert_eq!((f.status, f.cost_usd, f.duration_ms), (RunStatus::Running, None, None));
    }

    #[test]
    fn time_waiting_for_a_person_is_added_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(6, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.ask("a", "q1", "Try again?");
        s.advance(120_000);
        s.answer("a", "q1", "try again");
        s.ask("a", "q2", "Phase a has reached the budget");
        s.advance(30_000);
        s.answer("a", "q2", "stop");
        s.finish(RunOutcome::Cancelled);
        s.write(dir.path());

        let f = &scan(dir.path()).unwrap()[0];
        assert_eq!(f.human_wait_ms, 150_000);
        assert_eq!(f.status, RunStatus::Cancelled);
        assert!(f.over_budget, "a budget question means the run went over");
    }

    #[test]
    fn a_question_nobody_answered_counts_up_to_the_run_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(7, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.ask("a", "q1", "Try again?");
        s.advance(45_000);
        s.finish(RunOutcome::Cancelled);
        s.write(dir.path());

        assert_eq!(scan(dir.path()).unwrap()[0].human_wait_ms, 45_000);
    }

    #[test]
    fn stopping_early_on_a_repeated_failure_is_noticed_from_the_engines_note() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(8, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.work_failed_check("a", 1, "sonnet", Tier::Work, Some(0.1), "tests");
        s.note(
            Some("a"),
            Level::Warn,
            "stopped early because the failure repeated exactly, so more attempts would not help. tests failed twice",
        );
        s.fail_phase("a", FailReason::CheckFailed { check: "tests".into() });
        s.finish(RunOutcome::Failed { phase: Some("a".into()), why: FailReason::CheckFailed { check: "tests".into() } });
        s.write(dir.path());

        let f = &scan(dir.path()).unwrap()[0];
        assert!(f.stopped_on_repeat);
        assert!(!f.over_budget);
    }

    #[test]
    fn a_run_that_failed_over_budget_is_marked() {
        let dir = tempfile::tempdir().unwrap();
        let why = FailReason::OverBudget { limit_cents: 100, spent_cents: 120 };
        let mut s = Script::new(9, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.fail_phase("a", why.clone());
        s.finish(RunOutcome::Failed { phase: Some("a".into()), why });
        s.write(dir.path());

        let f = &scan(dir.path()).unwrap()[0];
        assert!(f.over_budget);
        assert_eq!(f.failure.as_deref(), Some("over_budget"));
    }

    #[test]
    fn a_review_that_found_blockers_and_was_run_twice_has_two_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(10, 5_000);
        s.start("x", None, &[("w", PhaseKind::Work, None), ("r", PhaseKind::Review, None)]);
        s.work_ok("w", "sonnet", Tier::Work, Some(0.1), 1_000, 10, 10);
        s.review_blocked("r", "opus", Tier::Think, Some(0.1), &["missing test"]);
        s.work_ok_attempt("w", 2, "sonnet", Tier::Work, Some(0.1), 1_000);
        s.review_pass("r", "opus", Tier::Think, Some(0.1), 1_000);
        s.finish(RunOutcome::Accepted);
        s.write(dir.path());

        let f = &scan(dir.path()).unwrap()[0];
        let r = f.phases.iter().find(|p| p.id == "r").unwrap();
        assert_eq!((r.review_rounds, r.found_blockers), (2, true));
        assert_eq!(f.phases.iter().find(|p| p.id == "w").unwrap().attempts, 2);
    }

    #[test]
    fn an_unreadable_log_becomes_an_entry_and_the_rest_still_scan() {
        let dir = tempfile::tempdir().unwrap();
        let mut good = Script::new(11, 5_000);
        good.start("ok", None, &[("a", PhaseKind::Work, None)]);
        good.finish(RunOutcome::Accepted);
        good.write(dir.path());
        let bad = dir.path().join("run_bad");
        std::fs::create_dir(&bad).unwrap();
        std::fs::write(bad.join(EVENTS_FILE), "this is not json\n{\"also\":\"bad\"}\n").unwrap();

        let facts = scan(dir.path()).unwrap();
        assert_eq!(facts.len(), 2);
        let bad_facts = facts.iter().find(|f| f.run == "run_bad").unwrap();
        assert_eq!(bad_facts.status, RunStatus::Unreadable);
        assert!(bad_facts.unreadable.as_deref().unwrap().contains("line 1"), "{:?}", bad_facts.unreadable);
        assert_eq!(facts.iter().filter(|f| f.status == RunStatus::Accepted).count(), 1);
        assert_eq!(facts.last().unwrap().run, "run_bad", "runs with no start time come last");
    }

    #[test]
    fn a_log_with_a_gap_is_unreadable_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(12, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.finish(RunOutcome::Accepted);
        let path = s.write(dir.path());
        // Drop the first line, so the log starts at seq 2.
        let text = std::fs::read_to_string(&path).unwrap();
        let rest: Vec<&str> = text.lines().skip(1).collect();
        std::fs::write(&path, rest.join("\n") + "\n").unwrap();

        let f = &scan(dir.path()).unwrap()[0];
        assert_eq!(f.status, RunStatus::Unreadable);
        assert!(f.unreadable.as_deref().unwrap().contains("seq"), "{:?}", f.unreadable);
    }

    #[test]
    fn a_folder_with_no_log_or_an_empty_log_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("run_nolog")).unwrap();
        std::fs::create_dir(dir.path().join("run_empty")).unwrap();
        std::fs::write(dir.path().join("run_empty").join(EVENTS_FILE), "").unwrap();

        let facts = scan(dir.path()).unwrap();
        assert_eq!(facts.len(), 2);
        assert!(facts.iter().all(|f| f.status == RunStatus::Unreadable));
        let nolog = facts.iter().find(|f| f.run == "run_nolog").unwrap();
        assert!(nolog.unreadable.as_deref().unwrap().contains("events.jsonl"));
        let empty = facts.iter().find(|f| f.run == "run_empty").unwrap();
        assert!(empty.unreadable.as_deref().unwrap().contains("no events"));
    }

    #[test]
    fn an_empty_runs_folder_and_a_missing_one_have_no_runs() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(scan(dir.path()).unwrap(), Vec::new());
        assert_eq!(scan(dir.path().join("nope")).unwrap(), Vec::new());
    }

    #[test]
    fn stray_files_and_hidden_folders_are_not_runs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hi").unwrap();
        std::fs::create_dir(dir.path().join(".cache")).unwrap();
        assert_eq!(scan(dir.path()).unwrap().len(), 0);
    }

    #[test]
    fn scanning_changes_nothing_in_the_run_folders() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(13, 5_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.finish(RunOutcome::Accepted);
        let path = s.write(dir.path());
        let before = (std::fs::read(&path).unwrap(), snapshot_names(dir.path()));
        scan(dir.path()).unwrap();
        assert_eq!((std::fs::read(&path).unwrap(), snapshot_names(dir.path())), before);
    }

    #[test]
    fn runs_come_back_in_start_order() {
        let dir = tempfile::tempdir().unwrap();
        for (n, start) in [(21, 9_000u64), (22, 1_000), (23, 5_000)] {
            let mut s = Script::new(n, start);
            s.start("x", None, &[("a", PhaseKind::Work, None)]);
            s.finish(RunOutcome::Accepted);
            s.write(dir.path());
        }
        let starts: Vec<u64> = scan(dir.path()).unwrap().iter().map(|f| f.started_at_ms.unwrap()).collect();
        assert_eq!(starts, vec![1_000, 5_000, 9_000]);
    }

    #[test]
    fn failure_kinds_have_stable_names() {
        assert_eq!(failure_kind(&FailReason::ReviewUnreadable), "review_unreadable");
        assert_eq!(failure_kind(&FailReason::DependencyFailed { phase: "p".into() }), "dependency_failed");
        assert_eq!(failure_kind(&FailReason::Rejected { by: "j".into() }), "rejected");
    }

    #[test]
    fn an_older_log_with_no_baseline_has_unknown_evidence_in_every_phase() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, 1_000, None, 1_000, Some(0.1), true);
        let f = &scan(dir.path()).unwrap()[0];
        assert!(f.phases.iter().all(|p| p.evidence == Evidence::default()));
    }
}
