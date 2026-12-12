//! Replaying a history: what the router would have chosen, against what really happened.

use crate::route::route_with;
use crate::stats::tier_records;
use crate::{Basis, PastPhase, Policy};
use nk_core::Tier;
use serde::{Deserialize, Serialize};

/// What the router would have done to one phase.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub run: String,
    pub phase: String,
    pub planner_tier: Tier,
    /// The tier the phase's first attempt really ran on.
    pub actual_tier: Tier,
    pub routed_tier: Tier,
    pub why: String,
    /// For a lower start: the chosen tier's pass rate over the whole history, the phases that
    /// came later included. `None` when that tier never ran on a like phase.
    pub later_pass_rate: Option<f64>,
    /// For a lower start whose later record says it would have passed: the phase's real cost
    /// minus the chosen tier's mean cost. `None` when either cost is unknown.
    pub saved_cents: Option<f64>,
}

/// Phases the router would have started lower.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LowerFigures {
    pub phases: usize,
    /// Of those, the ones where the later record says the lower tier passes at the bar.
    pub would_have_passed: usize,
    /// The rest: the lower tier's record is too thin or too poor to say it would have held.
    pub doubtful: usize,
    /// Money saved over the phases that would have passed and whose costs are known (may be
    /// negative when the lower tier's mean cost was above what the phase really cost).
    pub saved_cents: f64,
    /// Phases that would have passed but whose real cost or the tier's mean cost is unknown.
    pub cost_unknown: usize,
}

/// Phases the router would have started higher.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HigherFigures {
    pub phases: usize,
    /// Real attempts on a tier below the routed one that failed: work not done at all.
    pub failed_attempts_avoided: usize,
    /// What those attempts cost, over those that reported a cost.
    pub avoided_cents: f64,
    pub cost_unknown_attempts: usize,
}

/// The result of replaying a history.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub phases: usize,
    /// Phases for which the history before them proved nothing: the plan's tier was kept.
    pub no_evidence: usize,
    /// Phases where the router would have started where the phase really did.
    pub unchanged: usize,
    pub lower: LowerFigures,
    pub higher: HigherFigures,
    /// Every phase that would have started somewhere else, in time order.
    pub changes: Vec<Change>,
    /// What this cannot tell, in plain words.
    pub caveats: Vec<String>,
}

const CAVEATS: [&str; 4] = [
    "A tier that never ran on a phase is an estimate from like phases, not a fact: the replay cannot know how this phase would have gone on it.",
    "Savings count only phases where the chosen tier's record over the whole history, later phases included, shows a pass rate at the bar. That looks back with knowledge the router did not have then.",
    "Costs are what providers reported. An attempt with no cost is left out of every sum and counted separately.",
    "Only first attempts are samples. A phase sent back to fix a reviewer's blockers is not a first attempt.",
];

/// Replays `history` with the default [`Policy`].
pub fn evaluate(history: &[PastPhase]) -> Report {
    evaluate_with(history, &Policy::default())
}

/// Replays `history` in time order. At each phase the router sees only the phases before it.
pub fn evaluate_with(history: &[PastPhase], policy: &Policy) -> Report {
    let mut sorted: Vec<&PastPhase> = history.iter().collect();
    sorted.sort_by_key(|p| p.at_ms);
    let owned: Vec<PastPhase> = sorted.iter().map(|p| (*p).clone()).collect();
    let mut report = Report { phases: owned.len(), caveats: CAVEATS.iter().map(|s| (*s).to_string()).collect(), ..Report::default() };

    for (i, phase) in owned.iter().enumerate() {
        let Some(first) = phase.attempts.first() else { continue };
        let ask = phase.as_ask();
        let decision = route_with(&ask, &owned[..i], policy);
        if matches!(decision.evidence.basis, Basis::NoHistory | Basis::Unproven) && !decision.evidence.floored {
            report.no_evidence += 1;
            continue;
        }
        let routed = decision.tier;
        let actual = first.tier;
        if routed == actual {
            report.unchanged += 1;
            continue;
        }
        let mut change = Change {
            run: phase.run.clone(),
            phase: phase.phase.clone(),
            planner_tier: phase.planner_tier,
            actual_tier: actual,
            routed_tier: routed,
            why: decision.why.clone(),
            later_pass_rate: None,
            saved_cents: None,
        };
        if routed < actual {
            report.lower.phases += 1;
            let others: Vec<PastPhase> = owned.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, p)| p.clone()).collect();
            let later = tier_records(&ask, &others, policy).into_iter().find(|r| r.tier == routed);
            let rate = later.as_ref().filter(|r| r.total > 0).map(|r| r.passed as f64 / r.total as f64);
            change.later_pass_rate = rate;
            if rate.is_some_and(|r| r >= policy.min_pass) {
                report.lower.would_have_passed += 1;
                let real: Option<f64> = phase.attempts.iter().map(|a| a.cost_cents).sum();
                match (real, later.and_then(|r| r.mean_cost_cents)) {
                    (Some(real), Some(mean)) => {
                        let saved = real - mean;
                        report.lower.saved_cents += saved;
                        change.saved_cents = Some(saved);
                    }
                    _ => report.lower.cost_unknown += 1,
                }
            } else {
                report.lower.doubtful += 1;
            }
        } else {
            report.higher.phases += 1;
            for attempt in phase.attempts.iter().filter(|a| a.tier < routed && !a.passed) {
                report.higher.failed_attempts_avoided += 1;
                match attempt.cost_cents {
                    Some(c) => report.higher.avoided_cents += c,
                    None => report.higher.cost_unknown_attempts += 1,
                }
            }
        }
        report.changes.push(change);
    }
    report
}

fn dollars(cents: f64) -> String {
    format!("${:.2}", cents / 100.0)
}

/// The report as plain text a person can read in a terminal.
pub fn render_report(report: &Report) -> String {
    let mut out = String::new();
    out.push_str(&format!("Replayed {} phases in time order, each routed from only the phases before it.\n\n", report.phases));
    out.push_str(&format!("No evidence yet, plan's tier kept: {}\n", report.no_evidence));
    out.push_str(&format!("Same start as what really happened:  {}\n", report.unchanged));
    let l = &report.lower;
    out.push_str(&format!("Would have started lower:           {}\n", l.phases));
    out.push_str(&format!("  later record says it would have passed: {} ({} unsure)\n", l.would_have_passed, l.doubtful));
    out.push_str(&format!("  money saved on those: {}", dollars(l.saved_cents)));
    if l.cost_unknown > 0 {
        out.push_str(&format!(" ({} left out: a cost was unknown)", l.cost_unknown));
    }
    out.push('\n');
    let h = &report.higher;
    out.push_str(&format!("Would have started higher:          {}\n", h.phases));
    out.push_str(&format!(
        "  failed attempts avoided: {} costing {}",
        h.failed_attempts_avoided,
        dollars(h.avoided_cents)
    ));
    if h.cost_unknown_attempts > 0 {
        out.push_str(&format!(" ({} had no cost)", h.cost_unknown_attempts));
    }
    out.push_str("\n\nWhat this cannot tell:\n");
    for caveat in &report.caveats {
        out.push_str(&format!("- {caveat}\n"));
    }
    out
}
