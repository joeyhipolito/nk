//! A short list of runs and phases that look wrong, each with one plain sentence of why.

use std::collections::BTreeMap;

use nk_core::{PhaseKind, Tier, now_ms};
use nk_log::PhaseStatus;
use serde::{Deserialize, Serialize};

use crate::evidence::EvidenceState;
use crate::facts::{RunFacts, RunStatus};
use crate::math::median;
use crate::render::{fmt_duration, fmt_usd};

/// Fewer runs than this in one repo and nothing is said about its cost or duration.
const MIN_RUNS_FOR_OUTLIERS: usize = 8;
/// How many robust standard deviations above the median counts as "far above".
const OUTLIER_SCORE: f64 = 3.5;
/// The window compared in the acceptance check: the last N decided runs against the N before.
const DROP_WINDOW: usize = 20;
/// The share accepted must fall by at least this much (0.15 is 15 percentage points)...
const DROP_MIN: f64 = 0.15;
/// ...and by this many standard errors, so a few unlucky runs do not raise it.
const DROP_Z: f64 = 1.64;
/// A run still "running" this long after its last event is called silent.
const SILENT_MS: u64 = 3_600_000;

/// What kind of thing looks wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OddityKind {
    /// A run that cost far more than usual for its repo.
    CostOutlier,
    /// A run that took far longer than usual for its repo.
    DurationOutlier,
    /// A phase that started on a lower tier and had to go all the way to the top one.
    NeededTopTier,
    /// The share of runs accepted is clearly lower lately.
    AcceptanceDrop,
    /// A run that never finished and whose log has gone quiet.
    StuckRunning,
    /// A run that was accepted although one of its work phases passed checks that had already
    /// passed before the work, so the checks do not show that the work did anything.
    AcceptedWithoutProof,
}

/// One thing that looks wrong.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Oddity {
    pub kind: OddityKind,
    /// The run it is about. `None` for the acceptance drop, which is about many runs.
    pub run: Option<String>,
    pub phase: Option<String>,
    /// One plain sentence saying why this was picked.
    pub why: String,
}

/// Finds what looks wrong in `facts`, judging "an hour of silence" against the present.
pub fn oddities(facts: &[RunFacts]) -> Vec<Oddity> {
    oddities_at(facts, now_ms())
}

/// Like [`oddities`], with the present given, so the answer does not depend on the clock.
///
/// - **Cost and duration:** within one repo (runs with no repo form one group), a run whose
///   value is more than 3.5 robust standard deviations above the median. The spread is the
///   median absolute deviation times 1.4826, but never less than 5% of the median, so a
///   repo whose runs all cost almost the same does not flag every small difference. Nothing
///   is said for a repo with fewer than eight runs that have that figure.
/// - **Top tier:** a phase whose first attempt was on a lower tier and which later used `apex`.
/// - **Acceptance drop:** over runs that were accepted or failed, ordered by start, the last 20
///   against the 20 before. Needs 40 such runs; says something only when the share fell by at
///   least 15 points and by at least 1.64 standard errors.
/// - **Silent run:** still running, with no event for more than an hour.
/// - **Accepted without proof:** an accepted run with a work phase that passed, whose log has a
///   baseline and in which no check went from failing to passing. One entry per such phase,
///   naming its checks. A phase with no baseline (an older log) is never picked.
///
/// Unreadable runs are never picked. The result is ordered by kind, then by run.
pub fn oddities_at(facts: &[RunFacts], now_ms: u64) -> Vec<Oddity> {
    let readable: Vec<&RunFacts> = facts.iter().filter(|f| f.status != RunStatus::Unreadable).collect();
    let mut out = Vec::new();
    out.extend(outliers(&readable, OddityKind::CostOutlier, |r| r.cost_usd, fmt_usd, "cost"));
    out.extend(outliers(
        &readable,
        OddityKind::DurationOutlier,
        |r| r.duration_ms.map(|d| d as f64),
        |ms| fmt_duration(ms as u64),
        "duration",
    ));
    out.extend(top_tier(&readable));
    out.extend(acceptance_drop(&readable));
    out.extend(silent(&readable, now_ms));
    out.extend(accepted_without_proof(&readable));
    let rank = |k: OddityKind| match k {
        OddityKind::CostOutlier => 0,
        OddityKind::DurationOutlier => 1,
        OddityKind::NeededTopTier => 2,
        OddityKind::AcceptanceDrop => 3,
        OddityKind::StuckRunning => 4,
        OddityKind::AcceptedWithoutProof => 5,
    };
    out.sort_by(|a, b| (rank(a.kind), &a.run, &a.phase).cmp(&(rank(b.kind), &b.run, &b.phase)));
    out
}

fn repo_key(run: &RunFacts) -> String {
    run.repo.as_ref().map_or_else(|| "(no repo)".to_string(), |p| p.display().to_string())
}

fn outliers(
    runs: &[&RunFacts],
    kind: OddityKind,
    value: impl Fn(&RunFacts) -> Option<f64>,
    show: impl Fn(f64) -> String,
    noun: &str,
) -> Vec<Oddity> {
    let mut by_repo: BTreeMap<String, Vec<(&RunFacts, f64)>> = BTreeMap::new();
    for run in runs {
        if let Some(v) = value(run) {
            by_repo.entry(repo_key(run)).or_default().push((run, v));
        }
    }
    let mut out = Vec::new();
    for (repo, members) in by_repo {
        if members.len() < MIN_RUNS_FOR_OUTLIERS {
            continue;
        }
        let values: Vec<f64> = members.iter().map(|(_, v)| *v).collect();
        let Some(mid) = median(&values) else { continue };
        let deviations: Vec<f64> = values.iter().map(|v| (v - mid).abs()).collect();
        let mad = median(&deviations).unwrap_or(0.0);
        let scale = (1.4826 * mad).max(0.05 * mid);
        if scale <= 0.0 {
            continue;
        }
        for (run, v) in members {
            if v > mid && (v - mid) / scale > OUTLIER_SCORE {
                out.push(Oddity {
                    kind,
                    run: Some(run.run.clone()),
                    phase: None,
                    why: format!(
                        "its {noun} was {} where the usual for {repo} is {} (median of {} runs)",
                        show(v),
                        show(mid),
                        values.len()
                    ),
                });
            }
        }
    }
    out
}

fn top_tier(runs: &[&RunFacts]) -> Vec<Oddity> {
    let mut out = Vec::new();
    for run in runs {
        for phase in &run.phases {
            let first = phase.attempt_list.first().and_then(|a| a.tier);
            let reached_top = phase.attempt_list.iter().any(|a| a.tier == Some(Tier::Apex));
            if reached_top && first.is_some_and(|t| t != Tier::Apex) {
                out.push(Oddity {
                    kind: OddityKind::NeededTopTier,
                    run: Some(run.run.clone()),
                    phase: Some(phase.id.clone()),
                    why: format!(
                        "phase {} started on the {:?} tier and needed the top tier after {} attempts",
                        phase.id,
                        first.unwrap_or(Tier::Work),
                        phase.attempts
                    ),
                });
            }
        }
    }
    out
}

fn acceptance_drop(runs: &[&RunFacts]) -> Option<Oddity> {
    let mut decided: Vec<&RunFacts> = runs
        .iter()
        .copied()
        .filter(|r| matches!(r.status, RunStatus::Accepted | RunStatus::Failed) && r.started_at_ms.is_some())
        .collect();
    decided.sort_by_key(|r| (r.started_at_ms, r.run.clone()));
    if decided.len() < 2 * DROP_WINDOW {
        return None;
    }
    let (earlier, recent) = decided[decided.len() - 2 * DROP_WINDOW..].split_at(DROP_WINDOW);
    let accepted = |set: &[&RunFacts]| set.iter().filter(|r| r.status == RunStatus::Accepted).count();
    let (before, now) = (accepted(earlier), accepted(recent));
    let n = DROP_WINDOW as f64;
    let (p_before, p_now) = (before as f64 / n, now as f64 / n);
    let pooled = (before + now) as f64 / (2.0 * n);
    let error = (pooled * (1.0 - pooled) * (2.0 / n)).sqrt();
    let drop = p_before - p_now;
    if drop >= DROP_MIN && error > 0.0 && drop / error >= DROP_Z {
        return Some(Oddity {
            kind: OddityKind::AcceptanceDrop,
            run: None,
            phase: None,
            why: format!(
                "{now} of the last {DROP_WINDOW} decided runs were accepted, against {before} of the {DROP_WINDOW} before them"
            ),
        });
    }
    None
}

fn silent(runs: &[&RunFacts], now: u64) -> Vec<Oddity> {
    runs.iter()
        .filter(|r| r.status == RunStatus::Running)
        .filter_map(|r| {
            let quiet = now.saturating_sub(r.last_event_ms?);
            (quiet > SILENT_MS).then(|| Oddity {
                kind: OddityKind::StuckRunning,
                run: Some(r.run.clone()),
                phase: None,
                why: format!("it never finished and its log has been silent for {}, so its process may have died", fmt_duration(quiet)),
            })
        })
        .collect()
}

/// Accepted runs with a passed work phase that has a baseline and no check that went from
/// failing to passing.
fn accepted_without_proof(runs: &[&RunFacts]) -> Vec<Oddity> {
    let mut out = Vec::new();
    for run in runs.iter().filter(|r| r.status == RunStatus::Accepted) {
        let unproved = run
            .phases
            .iter()
            .filter(|p| p.kind == Some(PhaseKind::Work) && p.status == PhaseStatus::Passed)
            .filter(|p| p.evidence.state == EvidenceState::NotProved);
        for phase in unproved {
            let checks = phase.evidence.checks.join(", ");
            let reason = if phase.evidence.failing_before == 0 {
                "every check already passed before the work".to_string()
            } else {
                "none of the checks that failed before the work was shown passing afterwards".to_string()
            };
            out.push(Oddity {
                kind: OddityKind::AcceptedWithoutProof,
                run: Some(run.run.clone()),
                phase: Some(phase.id.clone()),
                why: format!(
                    "phase {} was accepted although {reason} ({checks}), so its checks do not show that the work did anything",
                    phase.id
                ),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::scan;
    use crate::testkit::*;

    const HOUR: u64 = 3_600_000;

    /// Eight steady runs on `/r/app` costing about 1.0, plus a ninth with the given cost.
    fn repo_with_one_odd_cost(dir: &std::path::Path, odd: f64, steady: usize) -> Vec<RunFacts> {
        let costs = [1.0, 1.1, 0.9, 1.0, 1.05, 0.95, 1.0, 1.0];
        for (i, c) in costs.iter().take(steady).enumerate() {
            quick_run(dir, i as u32 + 1, (i as u64 + 1) * 10_000, Some("/r/app"), 5_000, Some(*c), true);
        }
        quick_run(dir, 99, 500_000, Some("/r/app"), 5_000, Some(odd), true);
        scan(dir).unwrap()
    }

    #[test]
    fn a_run_costing_far_more_than_its_repo_usually_does_is_picked() {
        let dir = tempfile::tempdir().unwrap();
        let facts = repo_with_one_odd_cost(dir.path(), 10.0, 7);
        let found = oddities_at(&facts, 1_000_000);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, OddityKind::CostOutlier);
        assert_eq!(found[0].run.as_deref(), Some(RunId::new(500_000, 99).as_str()));
        assert!(found[0].why.contains("$10.00") && found[0].why.contains("/r/app"), "{}", found[0].why);
    }

    #[test]
    fn nothing_is_said_below_eight_runs_in_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        let facts = repo_with_one_odd_cost(dir.path(), 10.0, 6);
        assert_eq!(facts.len(), 7);
        assert_eq!(oddities_at(&facts, 1_000_000), Vec::new());
    }

    #[test]
    fn a_cost_that_is_only_a_little_higher_is_not_picked() {
        let dir = tempfile::tempdir().unwrap();
        let facts = repo_with_one_odd_cost(dir.path(), 1.2, 7);
        assert_eq!(oddities_at(&facts, 1_000_000), Vec::new());
    }

    #[test]
    fn runs_that_all_cost_the_same_flag_nothing() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10u32 {
            quick_run(dir.path(), i + 1, u64::from(i + 1) * 10_000, None, 5_000, Some(2.0), true);
        }
        assert_eq!(oddities_at(&scan(dir.path()).unwrap(), 1_000_000), Vec::new());
    }

    #[test]
    fn repos_are_judged_on_their_own_so_one_dear_repo_does_not_flag_the_cheap_ones() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..8u32 {
            let c = 1.0 + f64::from(i) * 0.01;
            quick_run(dir.path(), i + 1, u64::from(i + 1) * 10_000, Some("/r/cheap"), 5_000, Some(c), true);
            quick_run(dir.path(), i + 101, u64::from(i + 1) * 10_000, Some("/r/dear"), 5_000, Some(c * 50.0), true);
        }
        assert_eq!(oddities_at(&scan(dir.path()).unwrap(), 1_000_000), Vec::new());
    }

    #[test]
    fn a_run_that_took_far_longer_than_usual_is_picked() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..8u32 {
            let dur = 60_000 + u64::from(i) * 1_000;
            quick_run(dir.path(), i + 1, u64::from(i + 1) * 100_000, Some("/r/app"), dur, Some(1.0), true);
        }
        quick_run(dir.path(), 50, 2_000_000, Some("/r/app"), 3 * HOUR, Some(1.0), true);
        let found = oddities_at(&scan(dir.path()).unwrap(), 20 * HOUR);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, OddityKind::DurationOutlier);
        assert!(found[0].why.contains("3h"), "{}", found[0].why);
    }

    #[test]
    fn a_phase_that_climbed_to_the_top_tier_is_picked_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(1, 1_000);
        s.start("x", None, &[("hard", PhaseKind::Work, None), ("easy", PhaseKind::Work, None)]);
        s.work_failed_check("hard", 1, "sonnet", Tier::Work, Some(0.1), "tests");
        s.work_failed_check("hard", 2, "opus", Tier::Think, Some(0.1), "tests");
        s.work_ok_attempt("hard", 3, "opus", Tier::Apex, Some(0.1), 1_000);
        s.pass_phase("hard");
        s.work_ok("easy", "sonnet", Tier::Work, Some(0.1), 1_000, 10, 10);
        s.finish(RunOutcome::Accepted);
        s.write(dir.path());
        let found = oddities_at(&scan(dir.path()).unwrap(), 10_000);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].kind, found[0].phase.as_deref()), (OddityKind::NeededTopTier, Some("hard")));
        assert!(found[0].why.contains("3 attempts"), "{}", found[0].why);
    }

    #[test]
    fn a_phase_that_was_on_the_top_tier_from_the_start_is_not_picked() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(1, 1_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.work_ok("a", "opus", Tier::Apex, Some(0.1), 1_000, 10, 10);
        s.finish(RunOutcome::Accepted);
        s.write(dir.path());
        assert_eq!(oddities_at(&scan(dir.path()).unwrap(), 10_000), Vec::new());
    }

    /// Forty decided runs: the first twenty accepted `before` times, the last twenty `now` times.
    fn forty_runs(dir: &std::path::Path, before: usize, now: usize) -> Vec<RunFacts> {
        for i in 0..40usize {
            let wanted = if i < 20 { before } else { now };
            let accepted = i % 20 < wanted;
            quick_run(dir, i as u32 + 1, (i as u64 + 1) * 10_000, None, 1_000, Some(1.0), accepted);
        }
        scan(dir).unwrap()
    }

    #[test]
    fn a_clear_fall_in_the_share_accepted_is_picked() {
        let dir = tempfile::tempdir().unwrap();
        let found = oddities_at(&forty_runs(dir.path(), 19, 12), 10_000_000);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].kind, found[0].run.clone()), (OddityKind::AcceptanceDrop, None));
        assert!(found[0].why.contains("12 of the last 20") && found[0].why.contains("19 of the 20"), "{}", found[0].why);
    }

    #[test]
    fn a_small_wobble_in_the_share_accepted_is_not_picked() {
        let dir = tempfile::tempdir().unwrap();
        // 18 -> 16 is a fall of ten points: under the threshold.
        assert_eq!(oddities_at(&forty_runs(dir.path(), 18, 16), 10_000_000), Vec::new());
    }

    #[test]
    fn a_fall_that_could_be_chance_is_not_picked() {
        let dir = tempfile::tempdir().unwrap();
        // 18 -> 15 is fifteen points but only about 1.3 standard errors.
        assert_eq!(oddities_at(&forty_runs(dir.path(), 18, 15), 10_000_000), Vec::new());
    }

    #[test]
    fn fewer_than_forty_decided_runs_say_nothing_about_a_drop() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..39u32 {
            quick_run(dir.path(), i + 1, u64::from(i + 1) * 10_000, None, 1_000, Some(1.0), i < 20);
        }
        assert_eq!(oddities_at(&scan(dir.path()).unwrap(), 10_000_000), Vec::new());
    }

    #[test]
    fn cancelled_runs_do_not_count_as_failures_in_the_drop() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..40u32 {
            let mut s = Script::new(i + 1, u64::from(i + 1) * 10_000);
            s.start("x", None, &[("a", PhaseKind::Work, None)]);
            s.finish(if i < 20 { RunOutcome::Accepted } else { RunOutcome::Cancelled });
            s.write(dir.path());
        }
        assert_eq!(oddities_at(&scan(dir.path()).unwrap(), 10_000_000), Vec::new());
    }

    #[test]
    fn a_run_silent_for_over_an_hour_is_picked_and_a_recent_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = Script::new(1, 1_000);
        old.start("old", None, &[("a", PhaseKind::Work, None)]);
        old.write(dir.path());
        let mut fresh = Script::new(2, 2 * HOUR);
        fresh.start("fresh", None, &[("a", PhaseKind::Work, None)]);
        fresh.write(dir.path());
        let facts = scan(dir.path()).unwrap();
        let found = oddities_at(&facts, 2 * HOUR + 1_000 + 30 * 60_000);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, OddityKind::StuckRunning);
        assert_eq!(found[0].run.as_deref(), Some(RunId::new(1_000, 1).as_str()));
        assert!(found[0].why.contains("2h 30m"), "{}", found[0].why);
    }

    #[test]
    fn a_run_silent_for_exactly_an_hour_is_not_yet_picked() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Script::new(1, 1_000);
        s.start("x", None, &[("a", PhaseKind::Work, None)]);
        s.write(dir.path());
        assert_eq!(oddities_at(&scan(dir.path()).unwrap(), 1_000 + HOUR), Vec::new());
    }

    #[test]
    fn a_finished_run_is_never_silent() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, 1_000, None, 1_000, Some(1.0), true);
        assert_eq!(oddities_at(&scan(dir.path()).unwrap(), 100 * HOUR), Vec::new());
    }

    #[test]
    fn an_unreadable_log_is_never_picked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("run_bad")).unwrap();
        assert_eq!(oddities_at(&scan(dir.path()).unwrap(), 100 * HOUR), Vec::new());
    }
}
