//! The decision: the cheapest tier that is proven, and the sentence that says why.

use crate::stats::{like_count, tier_records};
use crate::{Ask, Basis, Decision, Evidence, PastPhase, Policy, Scope, TierRecord};
use nk_core::{PhaseKind, Tier};

/// Two expected costs closer than this many cents are a tie.
const TIE_CENTS: f64 = 1e-6;

/// Decides the starting tier with the default [`Policy`].
pub fn route(ask: &Ask, history: &[PastPhase]) -> Decision {
    route_with(ask, history, &Policy::default())
}

/// Decides the starting tier for `ask` from `history`.
///
/// Among the tiers at or below the plan's that are proven, the one with the lowest expected
/// cost; a tie goes to the stronger tier. With none proven, the plan's tier, unless that is
/// proven bad, when it is the tier above. A review is then lifted to at least the work tier
/// and the tier of the work it reviews.
pub fn route_with(ask: &Ask, history: &[PastPhase], policy: &Policy) -> Decision {
    let records = tier_records(ask, history, policy);
    let like_phases = like_count(history, ask);
    let planner = ask.planner_tier;
    let at = |t: Tier| records.iter().find(|r| r.tier == t);

    let proven: Vec<&TierRecord> = records.iter().filter(|r| r.proven && r.tier <= planner).collect();
    let (mut tier, basis) = if let Some(best) = cheapest(&proven) {
        (best.tier, Basis::Proven)
    } else if at(planner).is_some_and(|r| r.total >= policy.min_samples && r.upper < policy.bad_below) {
        (planner.next(), Basis::PlannerBad)
    } else if like_phases == 0 {
        (planner, Basis::NoHistory)
    } else {
        (planner, Basis::Unproven)
    };

    // The sentence is about the evidence's choice; the floor is added after it.
    let mut why = sentence(ask, &records, &proven, tier, basis);
    let floor = (ask.kind == PhaseKind::Review).then(|| ask.reviews_tier.map_or(Tier::Work, |t| t.max(Tier::Work)));
    let floored = floor.is_some_and(|f| tier < f);
    if let Some(f) = floor.filter(|f| tier < *f) {
        tier = f;
    }
    if floored {
        why.push_str(&format!(
            " Reviews never start below the work tier or below the tier of the work they review, so this one starts on {}.",
            name_of(&records, tier)
        ));
    }
    let expected_cost_cents = at(tier).and_then(|r| r.expected_cost_cents);
    Decision { tier, why, evidence: Evidence { tiers: records, like_phases, basis, floored }, expected_cost_cents }
}

/// The lowest expected cost among proven tiers, the stronger on a tie. When any expected
/// cost is unknown the costs cannot be compared, and the lowest proven tier wins.
fn cheapest<'a>(proven: &[&'a TierRecord]) -> Option<&'a TierRecord> {
    if proven.iter().all(|r| r.expected_cost_cents.is_some()) {
        let mut best: Option<&TierRecord> = None;
        for r in proven {
            let (Some(cost), Some(held)) = (r.expected_cost_cents, best.and_then(|b| b.expected_cost_cents)) else {
                best = Some(r);
                continue;
            };
            // Tiers arrive weakest first, so `<=` lets a stronger tier take a tie.
            if cost <= held + TIE_CENTS {
                best = Some(r);
            }
        }
        best
    } else {
        proven.first().copied()
    }
}

fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Quick => "quick",
        Tier::Work => "work",
        Tier::Think => "think",
        Tier::Apex => "apex",
    }
}

/// How a tier is named in a sentence: the model it ran on when the history knows one.
fn name_of(records: &[TierRecord], tier: Tier) -> String {
    match records.iter().find(|r| r.tier == tier).and_then(|r| r.model.clone()) {
        Some(model) => model,
        None => format!("the {} tier", tier_name(tier)),
    }
}

fn scope_phrase(scope: Scope, kind: PhaseKind) -> String {
    match scope {
        Scope::RepoPersonaKind => "like phases in this repo".to_string(),
        Scope::PersonaKind => "like phases with this persona".to_string(),
        Scope::Kind => match kind {
            PhaseKind::Work => "work phases".to_string(),
            PhaseKind::Review => "review phases".to_string(),
        },
    }
}

fn cents(value: f64) -> String {
    if value >= 10.0 { format!("{value:.0}") } else { format!("{value:.1}") }
}

fn sentence(ask: &Ask, records: &[TierRecord], proven: &[&TierRecord], tier: Tier, basis: Basis) -> String {
    let planner = ask.planner_tier;
    let planner_name = tier_name(planner);
    let record = |t: Tier| records.iter().find(|r| r.tier == t);
    match basis {
        Basis::NoHistory => {
            format!("No history for phases like this yet, so I am using the plan's tier ({planner_name}).")
        }
        Basis::Unproven => {
            let seen = record(planner).filter(|r| r.total > 0).map_or_else(
                || format!("none of the like phases so far started on {planner_name}"),
                |r| {
                    format!(
                        "{}: {} of {} {} passed first time",
                        name_of(records, planner),
                        r.passed,
                        r.total,
                        scope_phrase(r.scope, ask.kind)
                    )
                },
            );
            format!("No tier is proven yet for phases like this ({seen}), so I am using the plan's tier ({planner_name}).")
        }
        Basis::PlannerBad => {
            let Some(r) = record(planner) else { return String::new() };
            let held = format!(
                "The plan's tier ({planner_name}) is not holding up: {} of {} {} passed first time on it",
                r.passed,
                r.total,
                scope_phrase(r.scope, ask.kind)
            );
            if planner.next() == planner {
                format!("{held}, and there is no tier above it, so I am keeping it.")
            } else {
                format!("{held}, so I am starting one tier up, on {}.", name_of(records, planner.next()))
            }
        }
        Basis::Proven => {
            let Some(r) = record(tier) else { return String::new() };
            let lower: Vec<String> = records
                .iter()
                .filter(|l| l.tier < tier && l.total > 0)
                .map(|l| format!("{}: {} of {}", name_of(records, l.tier), l.passed, l.total))
                .collect();
            let lower = if lower.is_empty() { String::new() } else { format!(" ({})", lower.join(", ")) };
            let mut text = format!(
                "Starting on {}: {} of {} {} passed first time on it{lower}.",
                name_of(records, tier),
                r.passed,
                r.total,
                scope_phrase(r.scope, ask.kind)
            );
            // A proven tier lower than the one taken means the cost rule decided it.
            if let (Some(low), Some(mine)) = (proven.first(), r.expected_cost_cents)
                && low.tier < tier
                && let Some(theirs) = low.expected_cost_cents
            {
                text.push_str(&format!(
                    " It costs less to start on once retries are counted (about {} cents expected, against {} on {}).",
                    cents(mine),
                    cents(theirs),
                    name_of(records, low.tier)
                ));
            }
            text
        }
    }
}
