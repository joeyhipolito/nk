//! Whether a work phase's checks showed that its work did something.
//!
//! Before the first attempt of a work phase the engine runs every check once on the
//! workspace as it stands (`BaselineFinished` events). A check that fails then and passes
//! after the work is evidence that the work did something. A check that passed both times
//! shows only that nothing broke. This module reads those events; older logs have none and
//! read as "unknown", never as proved or not proved.

use nk_core::{Event, EventKind, PhaseId, PhaseKind};
use nk_log::PhaseStatus;
use serde::{Deserialize, Serialize};

use crate::facts::RunFacts;
use crate::math::share;

/// One of three plain states for a work phase.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceState {
    /// At least one check went from failing before the work to passing after it.
    Proved,
    /// A baseline was taken and no check went from failing to passing. For an accepted phase
    /// this means every check already passed before the work. (A phase that did not pass is
    /// also "not proved": nothing was shown.)
    NotProved,
    /// The log has no baseline for the phase: an older run, a baseline switched off, a phase
    /// without checks, or a review.
    #[default]
    Unknown,
}

/// What the baseline of one work phase showed. Empty, with state `Unknown`, when there is none.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub state: EvidenceState,
    /// A baseline was taken for the phase.
    pub baseline_taken: bool,
    /// The checks the baseline ran, by name, in the order they ran.
    pub checks: Vec<String>,
    /// How many of them failed at the baseline.
    pub failing_before: u32,
    /// How many failed at the baseline and, in their last result in the phase, passed.
    pub proved_checks: u32,
    /// How long the baseline took: its checks' durations added up. `None` without a baseline.
    pub baseline_ms: Option<u64>,
}

/// How many accepted work phases were proved, over a set of runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EvidenceFigures {
    /// Work phases that passed.
    pub accepted_work_phases: u64,
    /// Of those, the ones whose log has a baseline.
    pub with_baseline: u64,
    /// Of those with a baseline, the ones proved.
    pub proved: u64,
    /// Accepted work phases with no baseline in the log. They are not in `proved_share`.
    pub without_baseline: u64,
    /// `proved` over `with_baseline`; `None` when no accepted phase has a baseline.
    pub proved_share: Option<f64>,
}

/// What the baseline of phase `phase` showed, read from the run's events.
///
/// A check's baseline result is its first `BaselineFinished` in the phase (the workspace as
/// it was before any work). Its result afterwards is its last `CheckFinished` in the phase.
/// A review never has a baseline.
pub(crate) fn evidence_of(phase: &PhaseId, kind: Option<PhaseKind>, events: &[Event]) -> Evidence {
    if kind == Some(PhaseKind::Review) {
        return Evidence::default();
    }
    let mut baseline: Vec<(&str, bool, u64)> = Vec::new();
    let mut after: Vec<(&str, bool)> = Vec::new();
    for event in events.iter().filter(|e| e.phase.as_ref() == Some(phase)) {
        match &event.kind {
            EventKind::BaselineFinished { check, passed, duration_ms, .. }
                if !baseline.iter().any(|(c, _, _)| *c == check.as_str()) =>
            {
                baseline.push((check, *passed, *duration_ms));
            }
            EventKind::CheckFinished { check, passed, .. } => match after.iter_mut().find(|(c, _)| *c == check.as_str()) {
                Some(entry) => entry.1 = *passed,
                None => after.push((check, *passed)),
            },
            _ => {}
        }
    }
    if baseline.is_empty() {
        return Evidence::default();
    }
    let failing_before = baseline.iter().filter(|(_, passed, _)| !*passed).count() as u32;
    let proved_checks = baseline
        .iter()
        .filter(|(check, passed, _)| !*passed && after.iter().any(|(c, now)| c == check && *now))
        .count() as u32;
    Evidence {
        state: if proved_checks > 0 { EvidenceState::Proved } else { EvidenceState::NotProved },
        baseline_taken: true,
        checks: baseline.iter().map(|(c, _, _)| (*c).to_string()).collect(),
        failing_before,
        proved_checks,
        baseline_ms: Some(baseline.iter().map(|(_, _, ms)| ms).sum()),
    }
}

/// The evidence figures over `runs`: the accepted (passed) work phases of each.
pub(crate) fn figures(runs: &[&RunFacts]) -> EvidenceFigures {
    let mut out = EvidenceFigures::default();
    let accepted = runs
        .iter()
        .flat_map(|r| &r.phases)
        .filter(|p| p.kind == Some(PhaseKind::Work) && p.status == PhaseStatus::Passed);
    for phase in accepted {
        out.accepted_work_phases += 1;
        match phase.evidence.state {
            EvidenceState::Proved => {
                out.with_baseline += 1;
                out.proved += 1;
            }
            EvidenceState::NotProved => out.with_baseline += 1,
            EvidenceState::Unknown => out.without_baseline += 1,
        }
    }
    out.proved_share = share(out.proved, out.with_baseline);
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use nk_core::{
        AttemptResult, EventSink, FailReason, MissionSpec, PhaseOutcome, PhaseSpec, RunId, RunOutcome, Runtime, Tier, Usage,
        WorkerExit,
    };
    use nk_log::RunLog;

    use super::*;
    use crate::facts::{facts_from_events, scan};
    use crate::oddities::{OddityKind, oddities_at};
    use crate::render::render_summary;
    use crate::summary::{Window, summarise_at};

    /// Builds the events of one run by hand, with the baseline events a test asks for.
    struct Log {
        run: RunId,
        events: Vec<Event>,
        t: u64,
    }

    impl Log {
        fn new(n: u32, phases: &[(&str, PhaseKind)]) -> Self {
            let run = RunId::new(1_000_000 + u64::from(n), n);
            let specs: Vec<PhaseSpec> = phases
                .iter()
                .map(|(id, kind)| PhaseSpec {
                    id: PhaseId::from(*id),
                    kind: *kind,
                    objective: format!("do {id}"),
                    persona: None,
                    skills: Vec::new(),
                    depends: Vec::new(),
                    runtime: None,
                    tier: None,
                    checks: Vec::new(),
                    max_attempts: None,
                    timeout_secs: None,
                })
                .collect();
            let spec = MissionSpec { title: format!("run {n}"), repo: None, base: None, allow_unchecked: true, phases: specs };
            let mut log = Self { run, events: Vec::new(), t: 1_000_000 + u64::from(n) };
            let ids = spec.phases.iter().map(|p| p.id.clone()).collect();
            log.push(None, None, EventKind::RunStarted { title: spec.title.clone(), repo: None, phases: ids, spec, effort_recorded: false });
            log
        }

        fn push(&mut self, phase: Option<&str>, attempt: Option<u32>, kind: EventKind) -> &mut Self {
            self.t += 10;
            let seq = self.events.len() as u64 + 1;
            self.events.push(Event {
                seq,
                at_ms: self.t,
                run: self.run.clone(),
                phase: phase.map(PhaseId::from),
                attempt,
                kind,
            });
            self
        }

        fn start(&mut self, phase: &str, kind: PhaseKind) -> &mut Self {
            self.push(Some(phase), None, EventKind::PhaseStarted { kind })
        }

        /// A baseline result. It takes no scripted time, so a log with baseline events and the
        /// same log without them last exactly as long.
        fn baseline(&mut self, phase: &str, check: &str, passed: bool, ms: u64) -> &mut Self {
            let kind = EventKind::BaselineFinished {
                check: check.into(),
                passed,
                exit_code: Some(i32::from(!passed)),
                duration_ms: ms,
                output_tail: String::new(),
                place: None,
            };
            let before = self.t;
            self.push(Some(phase), None, kind);
            self.t = before;
            self
        }

        /// One attempt that completes, then runs the given checks.
        fn attempt(&mut self, phase: &str, n: u32, checks: &[(&str, bool)]) -> &mut Self {
            let started = EventKind::AttemptStarted { runtime: Runtime::Claude, model: "sonnet".into(), tier: Tier::Work, effort: None };
            self.push(Some(phase), Some(n), started);
            let result = AttemptResult {
                exit: WorkerExit::Completed,
                usage: Usage { cost_usd: Some(0.1), ..Usage::default() },
                session: None,
                final_text: "done".into(),
            };
            self.push(Some(phase), Some(n), EventKind::AttemptFinished { result });
            for (check, passed) in checks {
                let kind = EventKind::CheckFinished {
                    check: (*check).into(),
                    passed: *passed,
                    exit_code: Some(i32::from(!*passed)),
                    duration_ms: 5,
                    output_tail: String::new(),
                    place: None,
                };
                self.push(Some(phase), Some(n), kind);
            }
            self
        }

        fn pass(&mut self, phase: &str) -> &mut Self {
            self.push(Some(phase), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed })
        }

        fn fail(&mut self, phase: &str) -> &mut Self {
            let why = FailReason::CheckFailed { check: "tests".into() };
            self.push(Some(phase), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why } })
        }

        fn finish(&mut self, outcome: RunOutcome) -> &mut Self {
            self.push(None, None, EventKind::RunFinished { outcome })
        }

        fn facts(&self) -> RunFacts {
            facts_from_events(Path::new("/runs").join(self.run.as_str()).as_path(), &self.events)
        }
    }

    /// One accepted work phase `build` whose baseline and final checks are given.
    fn accepted_run(n: u32, baseline: &[(&str, bool, u64)], after: &[(&str, bool)]) -> Log {
        let mut log = Log::new(n, &[("build", PhaseKind::Work)]);
        log.start("build", PhaseKind::Work);
        for (check, passed, ms) in baseline {
            log.baseline("build", check, *passed, *ms);
        }
        log.attempt("build", 1, after).pass("build").finish(RunOutcome::Accepted);
        log
    }

    #[test]
    fn a_check_that_failed_before_and_passes_after_proves_the_phase() {
        let log = accepted_run(1, &[("tests", false, 40), ("lint", true, 10)], &[("tests", true), ("lint", true)]);
        let e = &log.facts().phases[0].evidence;
        assert_eq!(e.state, EvidenceState::Proved);
        assert!(e.baseline_taken);
        assert_eq!((e.failing_before, e.proved_checks), (1, 1));
        assert_eq!(e.baseline_ms, Some(50), "the baseline's check times are added up");
        assert_eq!(e.checks, vec!["tests".to_string(), "lint".to_string()]);
    }

    #[test]
    fn checks_that_all_passed_before_the_work_prove_nothing() {
        let log = accepted_run(2, &[("tests", true, 40), ("lint", true, 10)], &[("tests", true), ("lint", true)]);
        let e = &log.facts().phases[0].evidence;
        assert_eq!(e.state, EvidenceState::NotProved);
        assert!(e.baseline_taken);
        assert_eq!((e.failing_before, e.proved_checks), (0, 0));
    }

    #[test]
    fn a_log_with_no_baseline_is_unknown_never_proved_or_not_proved() {
        let log = accepted_run(3, &[], &[("tests", true)]);
        let e = &log.facts().phases[0].evidence;
        assert_eq!(*e, Evidence::default());
        assert_eq!((e.state, e.baseline_taken, e.baseline_ms), (EvidenceState::Unknown, false, None));
    }

    #[test]
    fn a_review_phase_never_has_evidence() {
        let mut log = Log::new(4, &[("build", PhaseKind::Work), ("review", PhaseKind::Review)]);
        log.start("build", PhaseKind::Work).baseline("build", "tests", false, 5).attempt("build", 1, &[("tests", true)]).pass("build");
        log.start("review", PhaseKind::Review).pass("review").finish(RunOutcome::Accepted);
        let facts = log.facts();
        assert_eq!(facts.phases[0].evidence.state, EvidenceState::Proved);
        assert_eq!(facts.phases[1].evidence, Evidence::default());
    }

    #[test]
    fn the_last_result_of_a_check_decides_whether_it_passed_afterwards() {
        let mut log = Log::new(5, &[("build", PhaseKind::Work)]);
        log.start("build", PhaseKind::Work).baseline("build", "tests", false, 5);
        log.attempt("build", 1, &[("tests", false)]).attempt("build", 2, &[("tests", true)]).pass("build").finish(RunOutcome::Accepted);
        assert_eq!(log.facts().phases[0].evidence.state, EvidenceState::Proved);
    }

    #[test]
    fn a_failed_phase_whose_check_still_fails_is_not_proved() {
        let mut log = Log::new(6, &[("build", PhaseKind::Work)]);
        log.start("build", PhaseKind::Work).baseline("build", "tests", false, 5);
        log.attempt("build", 1, &[("tests", false)]).fail("build");
        log.finish(RunOutcome::Failed { phase: Some("build".into()), why: FailReason::CheckFailed { check: "tests".into() } });
        let e = &log.facts().phases[0].evidence;
        assert_eq!((e.state, e.failing_before, e.proved_checks), (EvidenceState::NotProved, 1, 0));
    }

    #[test]
    fn a_check_repeated_in_the_baseline_keeps_its_first_result() {
        let log = accepted_run(7, &[("tests", false, 5), ("tests", true, 5)], &[("tests", true)]);
        let e = &log.facts().phases[0].evidence;
        assert_eq!((e.state, e.checks.len(), e.failing_before), (EvidenceState::Proved, 1, 1));
    }

    #[test]
    fn baseline_events_of_another_phase_are_not_counted() {
        let mut log = Log::new(8, &[("a", PhaseKind::Work), ("b", PhaseKind::Work)]);
        log.start("a", PhaseKind::Work).baseline("a", "tests", false, 5).attempt("a", 1, &[("tests", true)]).pass("a");
        log.start("b", PhaseKind::Work).attempt("b", 1, &[("tests", true)]).pass("b").finish(RunOutcome::Accepted);
        let facts = log.facts();
        assert_eq!(facts.phases[0].evidence.state, EvidenceState::Proved);
        assert_eq!(facts.phases[1].evidence.state, EvidenceState::Unknown);
    }

    #[test]
    fn the_summary_counts_proved_phases_among_those_with_a_baseline_and_says_how_many_had_none() {
        let proved = accepted_run(1, &[("tests", false, 5)], &[("tests", true)]).facts();
        let not_proved = accepted_run(2, &[("tests", true, 5)], &[("tests", true)]).facts();
        let also_proved = accepted_run(3, &[("tests", false, 5)], &[("tests", true)]).facts();
        let old_a = accepted_run(4, &[], &[("tests", true)]).facts();
        let old_b = accepted_run(5, &[], &[("tests", true)]).facts();
        let mut failed = Log::new(6, &[("build", PhaseKind::Work)]);
        failed.start("build", PhaseKind::Work).baseline("build", "tests", false, 5).attempt("build", 1, &[("tests", false)]).fail("build");
        let failed = failed.finish(RunOutcome::Cancelled).facts();

        let s = summarise_at(&[proved, not_proved, also_proved, old_a, old_b, failed], Window::All, 10_000_000);
        let f = &s.evidence;
        assert_eq!((f.accepted_work_phases, f.with_baseline, f.proved, f.without_baseline), (5, 3, 2, 2));
        assert!((f.proved_share.unwrap() - 2.0 / 3.0).abs() < 1e-9, "{f:?}");
    }

    #[test]
    fn with_no_baseline_anywhere_the_share_is_unknown_and_every_phase_is_counted_as_without() {
        let a = accepted_run(1, &[], &[("tests", true)]).facts();
        let b = accepted_run(2, &[], &[("tests", true)]).facts();
        let s = summarise_at(&[a, b], Window::All, 10_000_000);
        assert_eq!(s.evidence.proved_share, None);
        assert_eq!((s.evidence.with_baseline, s.evidence.without_baseline), (0, 2));
        let text = render_summary(&s);
        assert!(text.contains("Accepted work phases proved by a failing check: 0 of 0 with a baseline (-); 2 had no baseline"), "{text}");
    }

    #[test]
    fn the_summary_text_shows_the_share_proved() {
        let a = accepted_run(1, &[("tests", false, 5)], &[("tests", true)]).facts();
        let b = accepted_run(2, &[("tests", true, 5)], &[("tests", true)]).facts();
        let text = render_summary(&summarise_at(&[a, b], Window::All, 10_000_000));
        assert!(text.contains("proved by a failing check: 1 of 2 with a baseline (50.0%); 0 had no baseline"), "{text}");
    }

    #[test]
    fn baseline_events_change_no_other_figure() {
        let with = accepted_run(1, &[("tests", false, 40), ("lint", true, 10)], &[("tests", true), ("lint", true)]).facts();
        let without = accepted_run(1, &[], &[("tests", true), ("lint", true)]).facts();
        let (mut a, mut b) = (summarise_at(&[with], Window::All, 10_000_000), summarise_at(&[without], Window::All, 10_000_000));
        assert_ne!(a.evidence, b.evidence);
        a.evidence = EvidenceFigures::default();
        b.evidence = EvidenceFigures::default();
        assert_eq!(a, b, "only the new evidence figures may differ between a log with a baseline and one without");
    }

    #[test]
    fn an_accepted_run_with_a_phase_that_was_not_proved_is_an_oddity_naming_phase_and_checks() {
        let log = accepted_run(1, &[("tests", true, 5), ("lint", true, 5)], &[("tests", true), ("lint", true)]);
        let facts = [log.facts()];
        let found = oddities_at(&facts, 10_000_000);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, OddityKind::AcceptedWithoutProof);
        assert_eq!((found[0].run.as_deref(), found[0].phase.as_deref()), (Some(facts[0].run.as_str()), Some("build")));
        assert!(found[0].why.contains("tests") && found[0].why.contains("lint") && found[0].why.contains("build"), "{}", found[0].why);
        assert!(found[0].why.contains("already passed before the work"), "{}", found[0].why);
    }

    #[test]
    fn proved_unknown_and_failed_phases_are_not_oddities() {
        let proved = accepted_run(1, &[("tests", false, 5)], &[("tests", true)]).facts();
        let unknown = accepted_run(2, &[], &[("tests", true)]).facts();
        let mut failed = Log::new(3, &[("build", PhaseKind::Work)]);
        failed.start("build", PhaseKind::Work).baseline("build", "tests", true, 5).attempt("build", 1, &[("tests", false)]).fail("build");
        let failed = failed
            .finish(RunOutcome::Failed { phase: Some("build".into()), why: FailReason::CheckFailed { check: "tests".into() } })
            .facts();
        assert_eq!(oddities_at(&[proved, unknown, failed], 10_000_000), Vec::new());
    }

    #[test]
    fn only_the_not_proved_phase_of_a_run_is_named() {
        let mut log = Log::new(1, &[("a", PhaseKind::Work), ("b", PhaseKind::Work)]);
        log.start("a", PhaseKind::Work).baseline("a", "ta", false, 5).attempt("a", 1, &[("ta", true)]).pass("a");
        log.start("b", PhaseKind::Work).baseline("b", "tb", true, 5).attempt("b", 1, &[("tb", true)]).pass("b").finish(RunOutcome::Accepted);
        let found = oddities_at(&[log.facts()], 10_000_000);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].phase.as_deref(), Some("b"));
    }

    #[test]
    fn facts_with_evidence_round_trip_as_json_and_facts_without_the_field_still_read() {
        let facts = accepted_run(1, &[("tests", false, 5)], &[("tests", true)]).facts();
        let json = crate::render::to_json(&facts).unwrap();
        let back: RunFacts = serde_json::from_str(&json).unwrap();
        assert_eq!(back, facts);
        assert!(json.contains("\"state\": \"proved\""), "{json}");

        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["phases"][0].as_object_mut().unwrap().remove("evidence");
        let old: RunFacts = serde_json::from_value(value).unwrap();
        assert_eq!(old.phases[0].evidence, Evidence::default());
    }

    #[test]
    fn a_real_log_written_through_nk_log_scans_with_its_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let source = accepted_run(1, &[("tests", false, 40)], &[("tests", true)]);
        let log = RunLog::create(dir.path(), &source.run).unwrap();
        for event in &source.events {
            log.emit(event.phase.as_ref(), event.attempt, event.kind.clone()).unwrap();
        }
        drop(log);
        let facts = scan(dir.path()).unwrap();
        assert_eq!(facts.len(), 1);
        let e = &facts[0].phases[0].evidence;
        assert_eq!((e.state, e.baseline_ms), (EvidenceState::Proved, Some(40)));
    }
}
