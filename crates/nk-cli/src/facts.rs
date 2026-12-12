//! Two facts about a run that `nk status` and `nk timeline` both show, kept in one place so
//! the two views cannot disagree: how each check stood before the work (the baseline the
//! engine writes to the log), and how a review's warnings are worded.

use crate::fmt;
use nk_core::{Event, EventKind, PhaseId};

/// The sentence shown under a phase that was accepted although every check already passed
/// before any work was done.
pub(crate) const PROVED_NOTHING: &str = "its checks proved nothing: every one already passed before the work";

/// How each check of each phase stood before the work, from the log's `BaselineFinished`
/// events. When a phase has more than one result for a check (it ran again), the first one
/// counts: it is the state before any work at all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Baselines {
    results: Vec<(PhaseId, String, bool)>,
    /// The phases that were started again after the first time (a rework after a review's blockers): each is here once.
    reworked: Vec<PhaseId>,
}

impl Baselines {
    /// The baseline results found in `events`.
    pub(crate) fn from_events(events: &[Event]) -> Baselines {
        let mut results: Vec<(PhaseId, String, bool)> = Vec::new();
        let (mut started, mut reworked): (Vec<PhaseId>, Vec<PhaseId>) = (Vec::new(), Vec::new());
        for event in events {
            let Some(phase) = &event.phase else { continue };
            match &event.kind {
                EventKind::BaselineFinished { check, passed, .. } if !results.iter().any(|(p, c, _)| p == phase && c == check) => {
                    results.push((phase.clone(), check.clone(), *passed));
                }
                EventKind::PhaseStarted { .. } if started.contains(phase) => {
                    if !reworked.contains(phase) {
                        reworked.push(phase.clone());
                    }
                }
                EventKind::PhaseStarted { .. } => started.push(phase.clone()),
                _ => {}
            }
        }
        Baselines { results, reworked }
    }

    /// Whether `phase` was started again after its first start: its last attempt is a rework.
    pub(crate) fn is_reworked(&self, phase: &PhaseId) -> bool {
        self.reworked.contains(phase)
    }

    /// Whether `check` passed before the work in `phase`; `None` when the log has no baseline for it.
    pub(crate) fn passed(&self, phase: &PhaseId, check: &str) -> Option<bool> {
        self.results.iter().find(|(p, c, _)| p == phase && c == check).map(|(_, _, passed)| *passed)
    }

    /// The words that say how `check` stood before the work, or `None` without a baseline.
    #[cfg(test)]
    pub(crate) fn note(&self, phase: &PhaseId, check: &str) -> Option<&'static str> {
        self.note_for(phase, check, false)
    }

    /// [`Baselines::note`] for a check of an attempt that is, or is not, a `rework`: a phase started again after a review's
    /// blockers. The baseline is taken before the FIRST attempt, so for a rework "already passed before the work" would say the
    /// rework changed nothing; the words say what the baseline is (before the first attempt) and that this attempt is a rework.
    pub(crate) fn note_for(&self, phase: &PhaseId, check: &str, rework: bool) -> Option<&'static str> {
        self.passed(phase, check).map(|passed| match (passed, rework) {
            (true, false) => "already passed before the work",
            (false, false) => "failed before the work",
            (true, true) => "passed before the first attempt; this is a rework",
            (false, true) => "failed before the first attempt; this is a rework",
        })
    }

    /// True when `checks` is not empty and every one of them already passed before the work.
    /// A check with no baseline never counts, so nothing is claimed that the log cannot show.
    pub(crate) fn all_passed_before<'a>(&self, phase: &PhaseId, checks: impl IntoIterator<Item = &'a str>) -> bool {
        let mut any = false;
        for check in checks {
            if self.passed(phase, check) != Some(true) {
                return false;
            }
            any = true;
        }
        any
    }
}

/// One review warning cut to a single line: its first non-empty line, at most 160 characters.
pub(crate) fn warning_line(warning: &str) -> String {
    fmt::clip(fmt::first_line(warning.trim_start()), 160)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn baseline(seq: u64, phase: &str, check: &str, passed: bool) -> Event {
        Event {
            seq,
            at_ms: seq,
            run: "r".into(),
            phase: Some(phase.into()),
            attempt: None,
            kind: EventKind::BaselineFinished { check: check.into(), passed, exit_code: Some(i32::from(!passed)), duration_ms: 5, output_tail: String::new(), place: None },
        }
    }

    #[test]
    fn a_checks_baseline_is_found_by_phase_and_name_and_the_first_result_wins() {
        let found = Baselines::from_events(&[baseline(1, "a", "tests", false), baseline(2, "a", "lint", true), baseline(3, "a", "tests", true), baseline(4, "b", "tests", true)]);
        assert_eq!(found.passed(&"a".into(), "tests"), Some(false), "the first one counts");
        assert_eq!(found.passed(&"a".into(), "lint"), Some(true));
        assert_eq!(found.passed(&"b".into(), "tests"), Some(true));
        assert_eq!(found.passed(&"b".into(), "lint"), None);
        assert_eq!(found.note(&"a".into(), "tests"), Some("failed before the work"));
        assert_eq!(found.note(&"a".into(), "lint"), Some("already passed before the work"));
        assert_eq!(found.note(&"c".into(), "tests"), None);
    }

    #[test]
    fn checks_prove_nothing_only_when_every_one_has_a_passing_baseline() {
        let found = Baselines::from_events(&[baseline(1, "a", "tests", true), baseline(2, "a", "lint", true), baseline(3, "b", "tests", true), baseline(4, "b", "lint", false)]);
        assert!(found.all_passed_before(&"a".into(), ["tests", "lint"]));
        assert!(!found.all_passed_before(&"b".into(), ["tests", "lint"]), "one failed before the work");
        assert!(!found.all_passed_before(&"a".into(), ["tests", "other"]), "no baseline for `other`");
        assert!(!found.all_passed_before(&"a".into(), []), "no checks, no claim");
    }

    fn started(seq: u64, phase: &str) -> Event {
        Event { seq, at_ms: seq, run: "r".into(), phase: Some(phase.into()), attempt: None, kind: EventKind::PhaseStarted { kind: nk_core::PhaseKind::Work } }
    }

    /// A phase started again after a review's blockers is a rework, and the words for its checks do not say that
    /// they "already passed before the work": the baseline was taken before the first attempt, and this attempt is a rework.
    #[test]
    fn a_phase_started_again_is_a_rework_and_its_checks_are_not_said_to_have_passed_before_the_work() {
        let events = [baseline(1, "a", "tests", true), started(2, "a"), started(3, "b"), started(4, "a"), baseline(5, "b", "tests", false)];
        let found = Baselines::from_events(&events);
        assert!(found.is_reworked(&"a".into()) && !found.is_reworked(&"b".into()), "a started twice, b once");
        assert_eq!(found.note_for(&"a".into(), "tests", true), Some("passed before the first attempt; this is a rework"));
        assert_eq!(found.note_for(&"a".into(), "tests", false), Some("already passed before the work"), "the first attempt keeps its words");
        assert_eq!(found.note_for(&"b".into(), "tests", true), Some("failed before the first attempt; this is a rework"));
        assert_eq!(found.note(&"a".into(), "tests"), Some("already passed before the work"), "`note` is the first attempt's words, as it was");
        assert_eq!(found.note_for(&"a".into(), "other", true), None, "no baseline, no claim");
    }

    #[test]
    fn a_warning_is_one_clipped_line() {
        assert_eq!(warning_line("  first line\nsecond line"), "first line");
        let long = "x".repeat(300);
        assert!(warning_line(&long).chars().count() <= 161, "{}", warning_line(&long));
        assert_eq!(warning_line(""), "");
    }
}
