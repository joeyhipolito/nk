//! What a report's numbers mean: the settings it was made with, and how many of a run's
//! accepted work phases were proved by a check that failed before the work.

use nk_core::{Event, EventKind, PhaseId, PhaseKind, PhaseOutcome};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// What a setting reads as when the caller did not say.
pub const UNKNOWN: &str = "unknown";

/// The model each tier ran on. Each is `"unknown"` until the caller says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TierModels {
    pub quick: String,
    pub work: String,
    pub think: String,
    pub apex: String,
}

impl Default for TierModels {
    fn default() -> Self {
        Self { quick: UNKNOWN.into(), work: UNKNOWN.into(), think: UNKNOWN.into(), apex: UNKNOWN.into() }
    }
}

/// The cost switches: the first five and the reviewers' effort, each as the word a person gives its flag
/// (`"on"`, `"off"`; an effort word; a number of characters). Each is `"unknown"` until the caller says, and for every report
/// saved before the switch existed (so a report saved before the reviewers' effort existed says `"unknown"` for `review_effort`, because its reviewers
/// were started with the writers' effort and nothing in it says which that was for them).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Switches {
    /// `--terse`: short prose from the worker.
    pub terse: String,
    /// `--lean-code`: the least code that passes.
    pub lean_code: String,
    /// `--effort`: the reasoning effort of a Claude WRITER (`"default"`, `"low"`, `"medium"`, `"high"`).
    pub effort: String,
    /// `--review-effort`: the same for a Claude REVIEWER.
    pub review_effort: String,
    /// `--carry-chars`: how much of an earlier phase a later one reads.
    pub carry_chars: String,
    /// `--resume-retry`: a retry goes on in the session of the attempt before it.
    pub resume_retry: String,
}

impl Default for Switches {
    fn default() -> Self {
        Self {
            terse: UNKNOWN.into(),
            lean_code: UNKNOWN.into(),
            effort: UNKNOWN.into(),
            review_effort: UNKNOWN.into(),
            carry_chars: UNKNOWN.into(),
            resume_retry: UNKNOWN.into(),
        }
    }
}

/// The settings that change what a report's numbers mean: two reports made with different
/// ones are not a fair comparison. The caller hands them in; this crate cannot see the engine's
/// policy, so each is plain text (`"off"`, `"record"`, `"require"`; `"on"`, `"off"`;
/// `"claude"`, `"codex"`; model names). Anything not handed in reads as `"unknown"`, which is
/// also what a report saved before these settings existed reads as.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The engine's baseline mode: whether checks were run before the work, and whether
    /// phases whose checks already passed were refused.
    pub baseline: String,
    /// Whether workers were confined by the sandbox.
    pub sandbox: String,
    /// The agent program the phases ran on.
    pub runtime: String,
    /// What a reviewer may do (`"run"` or `"read-only"`).
    pub reviews: String,
    /// The spending limit of each trial's run (`"none"`, or dollars such as `"$0.50"`).
    pub budget: String,
    /// The model of each tier.
    pub models: TierModels,
    /// The cost switches.
    pub switches: Switches,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            baseline: UNKNOWN.into(),
            sandbox: UNKNOWN.into(),
            runtime: UNKNOWN.into(),
            reviews: UNKNOWN.into(),
            budget: UNKNOWN.into(),
            models: TierModels::default(),
            switches: Switches::default(),
        }
    }
}

impl Settings {
    /// Every difference between `self` and `other`, one line each, as `name: this -> that`,
    /// in a fixed order. A setting that is `"unknown"` on one side counts as different from a
    /// known one: the comparison cannot tell whether the two were alike.
    pub fn differences(&self, other: &Settings) -> Vec<String> {
        let mut lines = self.other_differences(other);
        lines.extend(self.switch_differences(other));
        lines
    }

    /// The differences of every setting that is not a cost switch, as [`Settings::differences`] gives them.
    pub fn other_differences(&self, other: &Settings) -> Vec<String> {
        let rows: [(&str, &str, &str); 9] = [
            ("baseline mode", &self.baseline, &other.baseline),
            ("sandbox", &self.sandbox, &other.sandbox),
            ("runtime", &self.runtime, &other.runtime),
            ("reviews", &self.reviews, &other.reviews),
            ("budget", &self.budget, &other.budget),
            ("model for quick", &self.models.quick, &other.models.quick),
            ("model for work", &self.models.work, &other.models.work),
            ("model for think", &self.models.think, &other.models.think),
            ("model for apex", &self.models.apex, &other.models.apex),
        ];
        rows.iter().filter(|(_, a, b)| a != b).map(|(name, a, b)| format!("{name}: {a} -> {b}")).collect()
    }

    /// The differences of the cost switches, named by their flags, in a fixed order.
    pub fn switch_differences(&self, other: &Settings) -> Vec<String> {
        let (a, b) = (&self.switches, &other.switches);
        let rows: [(&str, &str, &str); 6] = [
            ("terse", &a.terse, &b.terse),
            ("lean-code", &a.lean_code, &b.lean_code),
            ("effort", &a.effort, &b.effort),
            ("review-effort", &a.review_effort, &b.review_effort),
            ("carry-chars", &a.carry_chars, &b.carry_chars),
            ("resume-retry", &a.resume_retry, &b.resume_retry),
        ];
        rows.iter().filter(|(_, x, y)| x != y).map(|(name, x, y)| format!("{name}: {x} -> {y}")).collect()
    }
}

/// The events of a run's log. Reads what it can: a missing file, an unreadable line or a torn
/// last line is skipped, never an error.
pub(crate) fn read_log(path: &Path) -> Vec<Event> {
    fs::read_to_string(path)
        .map(|text| text.lines().filter_map(|line| serde_json::from_str::<Event>(line).ok()).collect())
        .unwrap_or_default()
}

/// How many accepted work phases of one run were proved and how many were not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PhaseEvidence {
    pub proved: u32,
    pub not_proved: u32,
}

/// Counts the work phases that passed and whose log has a baseline (checks run before the
/// work). A phase is *proved* when some check failed at the baseline and its last result in
/// the phase is a pass; *not proved* otherwise. Phases with no baseline (an older log, a
/// baseline switched off) and reviews are in neither count. This is the same rule `nk-stats`
/// uses for its evidence states, restated here because `nk-eval` depends only on `nk-core`.
pub(crate) fn phase_evidence(events: &[Event]) -> PhaseEvidence {
    let mut ids: Vec<&PhaseId> = Vec::new();
    for id in events.iter().filter_map(|e| e.phase.as_ref()) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let mut out = PhaseEvidence::default();
    for id in ids {
        let (mut kind, mut passed) = (None, false);
        let mut baseline: Vec<(&str, bool)> = Vec::new();
        let mut after: Vec<(&str, bool)> = Vec::new();
        for event in events.iter().filter(|e| e.phase.as_ref() == Some(id)) {
            match &event.kind {
                EventKind::PhaseStarted { kind: k } => kind = Some(*k),
                EventKind::PhaseFinished { outcome } => passed = *outcome == PhaseOutcome::Passed,
                EventKind::BaselineFinished { check, passed: ok, .. } if !baseline.iter().any(|(c, _)| *c == check.as_str()) => {
                    baseline.push((check, *ok));
                }
                EventKind::CheckFinished { check, passed: ok, .. } => match after.iter_mut().find(|(c, _)| *c == check.as_str()) {
                    Some(entry) => entry.1 = *ok,
                    None => after.push((check, *ok)),
                },
                _ => {}
            }
        }
        if kind == Some(PhaseKind::Review) || !passed || baseline.is_empty() {
            continue;
        }
        let proved = baseline.iter().any(|(check, ok)| !*ok && after.iter().any(|(c, now)| c == check && *now));
        if proved {
            out.proved += 1;
        } else {
            out.not_proved += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{FailReason, RunId};

    struct Events {
        run: RunId,
        list: Vec<Event>,
    }

    impl Events {
        fn new() -> Self {
            Self { run: RunId::new(1, 1), list: Vec::new() }
        }

        fn push(&mut self, phase: &str, kind: EventKind) -> &mut Self {
            let seq = self.list.len() as u64 + 1;
            self.list.push(Event { seq, at_ms: seq, run: self.run.clone(), phase: Some(phase.into()), attempt: None, kind });
            self
        }

        fn start(&mut self, phase: &str, kind: PhaseKind) -> &mut Self {
            self.push(phase, EventKind::PhaseStarted { kind })
        }

        fn baseline(&mut self, phase: &str, check: &str, passed: bool) -> &mut Self {
            let kind = EventKind::BaselineFinished {
                check: check.into(),
                passed,
                exit_code: Some(i32::from(!passed)),
                duration_ms: 1,
                output_tail: String::new(),
                place: None,
            };
            self.push(phase, kind)
        }

        fn after(&mut self, phase: &str, check: &str, passed: bool) -> &mut Self {
            let kind = EventKind::CheckFinished {
                check: check.into(),
                passed,
                exit_code: Some(i32::from(!passed)),
                duration_ms: 1,
                output_tail: String::new(),
                place: None,
            };
            self.push(phase, kind)
        }

        fn end(&mut self, phase: &str, outcome: PhaseOutcome) -> &mut Self {
            self.push(phase, EventKind::PhaseFinished { outcome })
        }
    }

    fn counts(events: &Events) -> (u32, u32) {
        let c = phase_evidence(&events.list);
        (c.proved, c.not_proved)
    }

    #[test]
    fn a_check_that_failed_before_and_passes_after_counts_as_proved() {
        let mut e = Events::new();
        e.start("a", PhaseKind::Work).baseline("a", "tests", false).baseline("a", "lint", true);
        e.after("a", "tests", true).after("a", "lint", true).end("a", PhaseOutcome::Passed);
        assert_eq!(counts(&e), (1, 0));
    }

    #[test]
    fn checks_that_all_passed_before_count_as_not_proved() {
        let mut e = Events::new();
        e.start("a", PhaseKind::Work).baseline("a", "tests", true).after("a", "tests", true).end("a", PhaseOutcome::Passed);
        assert_eq!(counts(&e), (0, 1));
    }

    #[test]
    fn phases_with_no_baseline_reviews_and_failed_phases_are_in_neither_count() {
        let mut e = Events::new();
        e.start("old", PhaseKind::Work).after("old", "tests", true).end("old", PhaseOutcome::Passed);
        e.start("review", PhaseKind::Review).baseline("review", "x", false).end("review", PhaseOutcome::Passed);
        e.start("failed", PhaseKind::Work).baseline("failed", "tests", false).after("failed", "tests", false);
        e.end("failed", PhaseOutcome::Failed { why: FailReason::CheckFailed { check: "tests".into() } });
        e.start("unfinished", PhaseKind::Work).baseline("unfinished", "tests", false);
        assert_eq!(counts(&e), (0, 0));
    }

    #[test]
    fn the_last_result_of_a_check_decides_and_the_first_baseline_result_stands() {
        let mut e = Events::new();
        e.start("a", PhaseKind::Work).baseline("a", "tests", false).baseline("a", "tests", true);
        e.after("a", "tests", false).after("a", "tests", true).end("a", PhaseOutcome::Passed);
        assert_eq!(counts(&e), (1, 0));
    }

    #[test]
    fn several_phases_are_counted_one_by_one() {
        let mut e = Events::new();
        e.start("a", PhaseKind::Work).baseline("a", "t", false).after("a", "t", true).end("a", PhaseOutcome::Passed);
        e.start("b", PhaseKind::Work).baseline("b", "t", true).after("b", "t", true).end("b", PhaseOutcome::Passed);
        e.start("c", PhaseKind::Work).baseline("c", "t", true).after("c", "t", true).end("c", PhaseOutcome::Passed);
        assert_eq!(counts(&e), (1, 2));
    }

    #[test]
    fn settings_default_to_unknown_and_differences_name_each_change_in_order() {
        let a = Settings::default();
        assert_eq!(a.baseline, UNKNOWN);
        assert!(a.differences(&Settings::default()).is_empty());
        let mut b = Settings { baseline: "require".into(), sandbox: "on".into(), runtime: "claude".into(), ..Settings::default() };
        b.models.work = "sonnet".into();
        assert_eq!(
            a.differences(&b),
            vec![
                "baseline mode: unknown -> require",
                "sandbox: unknown -> on",
                "runtime: unknown -> claude",
                "model for work: unknown -> sonnet",
            ]
        );
    }

    #[test]
    fn a_log_that_cannot_be_read_gives_no_events() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_log(&dir.path().join("missing.jsonl")).is_empty());
        let path = dir.path().join("torn.jsonl");
        let mut e = Events::new();
        e.start("a", PhaseKind::Work);
        std::fs::write(&path, format!("{}\n{{\"torn", serde_json::to_string(&e.list[0]).unwrap())).unwrap();
        assert_eq!(read_log(&path).len(), 1);
    }
}
