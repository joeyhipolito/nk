//! The arithmetic: Wilson bounds and the per-tier records.

use crate::{Ask, PastPhase, Policy, Scope, TierRecord};
use nk_core::Tier;
use std::collections::BTreeMap;

/// The normal quantile for a two-sided 90% interval.
pub const Z90: f64 = 1.644_853_626_951_472_2;

pub(crate) const TIERS: [Tier; 4] = [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex];
const SCOPES: [Scope; 3] = [Scope::RepoPersonaKind, Scope::PersonaKind, Scope::Kind];

/// The Wilson score interval for `passed` successes in `total` trials at 90%: `(lower, upper)`.
/// With no trials it knows nothing: `(0.0, 1.0)`.
pub fn wilson(passed: usize, total: usize) -> (f64, f64) {
    if total == 0 {
        return (0.0, 1.0);
    }
    let n = total as f64;
    let p = passed.min(total) as f64 / n;
    let z2 = Z90 * Z90;
    let denom = 1.0 + z2 / n;
    let centre = (p + z2 / (2.0 * n)) / denom;
    let margin = Z90 * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt() / denom;
    ((centre - margin).clamp(0.0, 1.0), (centre + margin).clamp(0.0, 1.0))
}

/// Past phases with the ask's runtime and kind, narrowed to `scope`.
fn like<'a>(history: &'a [PastPhase], ask: &Ask, scope: Scope) -> Vec<&'a PastPhase> {
    history
        .iter()
        .filter(|p| p.runtime == ask.runtime && p.kind == ask.kind)
        .filter(|p| match scope {
            Scope::RepoPersonaKind => p.repo == ask.repo && p.persona == ask.persona,
            Scope::PersonaKind => p.persona == ask.persona,
            Scope::Kind => true,
        })
        .collect()
}

/// How many past phases share the ask's runtime and kind.
pub(crate) fn like_count(history: &[PastPhase], ask: &Ask) -> usize {
    like(history, ask, Scope::Kind).len()
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, n) = values.fold((0.0, 0usize), |(s, n), v| (s + v, n + 1));
    (n > 0).then(|| sum / n as f64)
}

/// The record for one tier: the narrowest scope with enough first attempts on it.
fn record(tier: Tier, ask: &Ask, history: &[PastPhase], policy: &Policy) -> TierRecord {
    let mut picked = None;
    for scope in SCOPES {
        let set = like(history, ask, scope);
        let on_tier = set.iter().filter(|p| p.attempts.first().is_some_and(|a| a.tier == tier)).count();
        if on_tier >= policy.min_samples || scope == Scope::Kind {
            picked = Some((scope, set));
            break;
        }
    }
    let (scope, set) = picked.unwrap_or((Scope::Kind, Vec::new()));
    let firsts: Vec<_> = set.iter().filter_map(|p| p.attempts.first()).filter(|a| a.tier == tier).collect();
    let total = firsts.len();
    let passed = firsts.iter().filter(|a| a.passed).count();
    let (lower, upper) = wilson(passed, total);
    let mut models: BTreeMap<&str, usize> = BTreeMap::new();
    for a in &firsts {
        if !a.model.is_empty() {
            *models.entry(a.model.as_str()).or_default() += 1;
        }
    }
    // Most used; ties go to the name that sorts first, so the answer never depends on order.
    let model = models.iter().max_by(|x, y| x.1.cmp(y.1).then(y.0.cmp(x.0))).map(|(m, _)| (*m).to_string());
    let mean_cost_cents = mean(firsts.iter().filter_map(|a| a.cost_cents));
    let all_attempts = || set.iter().flat_map(|p| p.attempts.iter());
    let climb_cost_cents = if tier == Tier::Apex {
        Some(0.0)
    } else {
        mean(all_attempts().filter(|a| a.tier == tier.next()).filter_map(|a| a.cost_cents))
            .or_else(|| mean(all_attempts().filter(|a| a.tier > tier).filter_map(|a| a.cost_cents)))
    };
    // When every first attempt passed there is nothing to climb, so the climb need not be known.
    let rate = if total == 0 { 0.0 } else { passed as f64 / total as f64 };
    let expected_cost_cents = match (mean_cost_cents, climb_cost_cents) {
        (Some(m), _) if total > 0 && passed == total => Some(m),
        (Some(m), Some(c)) => Some(m + (1.0 - rate) * c),
        _ => None,
    };
    TierRecord {
        tier,
        scope,
        passed,
        total,
        lower,
        upper,
        model,
        mean_cost_cents,
        climb_cost_cents,
        expected_cost_cents,
        proven: total >= policy.min_samples && lower >= policy.min_pass,
    }
}

/// One record per tier, quick to apex, from only the phases given.
pub fn tier_records(ask: &Ask, history: &[PastPhase], policy: &Policy) -> Vec<TierRecord> {
    TIERS.iter().map(|t| record(*t, ask, history, policy)).collect()
}
