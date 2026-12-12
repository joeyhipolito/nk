use super::{ask, attempt, batch, phase};
use crate::{Basis, PastPhase, Policy, Scope, route, route_with, tier_records, wilson};
use nk_core::{PhaseKind, Runtime, Tier};

#[test]
fn the_wilson_bound_is_not_met_by_seven_of_eight_but_is_by_thirty_of_thirty_two() {
    assert!(wilson(7, 8).0 < 0.75, "{:?}", wilson(7, 8));
    assert!(wilson(30, 32).0 >= 0.75, "{:?}", wilson(30, 32));
}

#[test]
fn a_perfect_streak_needs_nine_to_clear_the_bar_not_eight() {
    assert!(wilson(8, 8).0 < 0.75, "{:?}", wilson(8, 8));
    assert!(wilson(9, 9).0 >= 0.75, "{:?}", wilson(9, 9));
}

#[test]
fn no_trials_means_nothing_is_known() {
    assert_eq!(wilson(0, 0), (0.0, 1.0));
}

#[test]
fn seven_of_eight_on_quick_is_not_proven_so_the_plans_tier_is_kept() {
    let history = batch(0, 7, 1, Tier::Quick, Some(1.0));
    let d = route(&ask(), &history);
    assert_eq!(d.tier, Tier::Work);
    assert_eq!(d.evidence.basis, Basis::Unproven);
    assert!(!d.evidence.tiers[0].proven);
}

#[test]
fn thirty_of_thirty_two_on_quick_is_proven_and_the_router_starts_there() {
    let history = batch(0, 30, 2, Tier::Quick, Some(1.0));
    let d = route(&ask(), &history);
    assert_eq!(d.tier, Tier::Quick);
    assert_eq!(d.evidence.basis, Basis::Proven);
    assert_eq!(d.why, "Starting on haiku: 30 of 32 like phases in this repo passed first time on it.");
}

#[test]
fn too_few_samples_are_not_proof_however_good() {
    let history = batch(0, 7, 0, Tier::Quick, Some(1.0));
    let d = route(&ask(), &history);
    assert_eq!(d.tier, Tier::Work);
    assert_eq!(d.evidence.basis, Basis::Unproven);
    assert_eq!(d.evidence.tiers[0].total, 7);
}

#[test]
fn a_looser_policy_changes_what_is_proven() {
    let history = batch(0, 7, 0, Tier::Quick, Some(1.0));
    let policy = Policy { min_samples: 5, min_pass: 0.7, bad_below: 0.4 };
    assert_eq!(route_with(&ask(), &history, &policy).tier, Tier::Quick);
}

#[test]
fn the_record_narrows_from_the_repo_to_the_persona_to_the_kind() {
    // Nine in this repo, twelve elsewhere with the same persona, thirty with another persona.
    let mut history = batch(0, 9, 0, Tier::Quick, Some(1.0));
    let mut elsewhere = batch(100, 12, 0, Tier::Quick, Some(1.0));
    elsewhere.iter_mut().for_each(|p| p.repo = Some("other".into()));
    let mut strangers = batch(200, 30, 0, Tier::Quick, Some(1.0));
    strangers.iter_mut().for_each(|p| p.persona = Some("someone-else".to_string()));
    history.extend(elsewhere);
    history.extend(strangers);

    let policy = Policy::default();
    let in_repo = tier_records(&ask(), &history, &policy);
    assert_eq!((in_repo[0].scope, in_repo[0].total), (Scope::RepoPersonaKind, 9));

    // Only three in this repo: the persona's twelve elsewhere are added (three plus twelve).
    let few: Vec<PastPhase> =
        history.iter().filter(|p| p.persona.as_deref() == Some("p") && (p.repo != Some("r".into()) || p.at_ms < 3)).cloned().collect();
    let wider = tier_records(&ask(), &few, &policy);
    assert_eq!((wider[0].scope, wider[0].total), (Scope::PersonaKind, 15));

    // A persona nobody has used: only the kind has enough.
    let mut stranger = ask();
    stranger.persona = Some("new-persona".to_string());
    let widest = tier_records(&stranger, &history, &policy);
    assert_eq!(widest[0].scope, Scope::Kind);
    assert_eq!(widest[0].total, 51);
}

#[test]
fn narrow_evidence_beats_broad_evidence_once_it_is_large_enough() {
    // Eight failures in this repo outweigh thirty successes elsewhere.
    let mut history = batch(0, 0, 8, Tier::Quick, Some(1.0));
    let mut elsewhere = batch(100, 30, 0, Tier::Quick, Some(1.0));
    elsewhere.iter_mut().for_each(|p| p.repo = Some("other".into()));
    history.extend(elsewhere);
    let d = route(&ask(), &history);
    assert_eq!(d.tier, Tier::Work);
    assert_eq!((d.evidence.tiers[0].passed, d.evidence.tiers[0].total), (0, 8));
}

#[test]
fn another_runtime_is_not_like() {
    let mut history = batch(0, 30, 0, Tier::Quick, Some(1.0));
    history.iter_mut().for_each(|p| p.runtime = Runtime::Codex);
    let d = route(&ask(), &history);
    assert_eq!(d.evidence.basis, Basis::NoHistory);
    assert_eq!(d.tier, Tier::Work);
}

#[test]
fn it_never_starts_above_the_plans_tier_for_a_proven_stronger_one() {
    let history = batch(0, 32, 0, Tier::Work, Some(5.0));
    let mut ask = ask();
    ask.planner_tier = Tier::Quick;
    let d = route(&ask, &history);
    assert_eq!(d.tier, Tier::Quick);
    assert_eq!(d.evidence.basis, Basis::Unproven);
}

#[test]
fn a_planner_tier_that_keeps_failing_starts_one_tier_up() {
    let history = batch(0, 1, 11, Tier::Work, Some(5.0));
    let d = route(&ask(), &history);
    assert_eq!(d.tier, Tier::Think);
    assert_eq!(d.evidence.basis, Basis::PlannerBad);
    assert_eq!(
        d.why,
        "The plan's tier (work) is not holding up: 1 of 12 like phases in this repo passed first time on it, so I am starting one tier up, on the think tier."
    );
}

#[test]
fn a_few_failures_do_not_make_the_planner_tier_bad() {
    let d = route(&ask(), &batch(0, 3, 3, Tier::Work, Some(5.0)));
    assert_eq!((d.tier, d.evidence.basis), (Tier::Work, Basis::Unproven));
    // Twelve phases with five passes: the upper bound is still well over 0.4.
    let d = route(&ask(), &batch(0, 5, 7, Tier::Work, Some(5.0)));
    assert_eq!((d.tier, d.evidence.basis), (Tier::Work, Basis::Unproven));
}

#[test]
fn a_bad_top_tier_is_kept_and_the_sentence_says_there_is_nothing_above() {
    let mut ask = ask();
    ask.planner_tier = Tier::Apex;
    let d = route(&ask, &batch(0, 0, 10, Tier::Apex, Some(50.0)));
    assert_eq!((d.tier, d.evidence.basis), (Tier::Apex, Basis::PlannerBad));
    assert!(d.why.contains("there is no tier above it"), "{}", d.why);
}

fn review_ask(planner: Tier, reviews: Option<Tier>) -> crate::Ask {
    let mut ask = ask();
    ask.kind = PhaseKind::Review;
    ask.planner_tier = planner;
    ask.reviews_tier = reviews;
    ask
}

fn review_history() -> Vec<PastPhase> {
    let mut history = batch(0, 30, 0, Tier::Quick, Some(1.0));
    history.iter_mut().for_each(|p| p.kind = PhaseKind::Review);
    history
}

#[test]
fn a_review_never_starts_below_the_work_tier_even_when_quick_is_proven() {
    let d = route(&review_ask(Tier::Quick, None), &review_history());
    assert_eq!(d.tier, Tier::Work);
    assert!(d.evidence.floored);
    assert!(d.why.starts_with("Starting on haiku: 30 of 30"), "{}", d.why);
    assert!(d.why.ends_with("so this one starts on the work tier."), "{}", d.why);
}

#[test]
fn a_review_never_starts_below_the_tier_of_the_work_it_reviews() {
    let d = route(&review_ask(Tier::Work, Some(Tier::Think)), &review_history());
    assert_eq!(d.tier, Tier::Think);
    let d = route(&review_ask(Tier::Work, Some(Tier::Quick)), &review_history());
    assert_eq!(d.tier, Tier::Work);
    // With no history at all the floor still applies.
    let d = route(&review_ask(Tier::Work, Some(Tier::Apex)), &[]);
    assert_eq!((d.tier, d.evidence.floored), (Tier::Apex, true));
}

#[test]
fn work_history_is_not_review_history() {
    let history = batch(0, 30, 0, Tier::Quick, Some(1.0));
    let d = route(&review_ask(Tier::Work, None), &history);
    assert_eq!((d.tier, d.evidence.basis, d.evidence.floored), (Tier::Work, Basis::NoHistory, false));
}

/// Quick and work first attempts, each tier all passing, at the given costs.
fn two_proven(quick_cost: Option<f64>, work_cost: Option<f64>) -> Vec<PastPhase> {
    let mut history = batch(0, 32, 0, Tier::Quick, quick_cost);
    history.extend(batch(100, 32, 0, Tier::Work, work_cost));
    history
}

#[test]
fn the_cheaper_proven_tier_wins() {
    let d = route(&ask(), &two_proven(Some(2.0), Some(5.0)));
    assert_eq!(d.tier, Tier::Quick);
    assert_eq!(d.expected_cost_cents, Some(2.0));
}

#[test]
fn retries_can_make_a_lower_tier_the_dearer_one() {
    // Quick passes 30 of 32 but costs 8 a go; work passes everything at 5.
    let mut history = batch(0, 30, 2, Tier::Quick, Some(8.0));
    history.extend(batch(100, 32, 0, Tier::Work, Some(5.0)));
    let d = route(&ask(), &history);
    assert_eq!(d.tier, Tier::Work);
    let quick = d.evidence.tiers[0].expected_cost_cents.unwrap_or(0.0);
    assert!((quick - (8.0 + 2.0 / 32.0 * 5.0)).abs() < 1e-9, "{quick}");
    assert_eq!(
        d.why,
        "Starting on sonnet: 32 of 32 like phases in this repo passed first time on it (haiku: 30 of 32). It costs less to start on once retries are counted (about 5.0 cents expected, against 8.3 on haiku)."
    );
}

#[test]
fn a_tie_goes_to_the_stronger_tier() {
    let d = route(&ask(), &two_proven(Some(5.0), Some(5.0)));
    assert_eq!(d.tier, Tier::Work);
}

#[test]
fn unknown_costs_cannot_be_compared_so_the_lowest_proven_tier_wins() {
    let d = route(&ask(), &two_proven(None, Some(5.0)));
    assert_eq!(d.tier, Tier::Quick);
    assert_eq!(d.expected_cost_cents, None);
}

#[test]
fn a_decision_names_the_tier_when_no_model_is_known() {
    let mut history = batch(0, 30, 0, Tier::Quick, Some(1.0));
    history.iter_mut().for_each(|p| p.attempts.iter_mut().for_each(|a| a.model.clear()));
    let d = route(&ask(), &history);
    assert!(d.why.starts_with("Starting on the quick tier: 30 of 30"), "{}", d.why);
}

#[test]
fn the_sentence_for_no_history() {
    let d = route(&ask(), &[]);
    assert_eq!((d.tier, d.evidence.basis, d.evidence.like_phases), (Tier::Work, Basis::NoHistory, 0));
    assert_eq!(d.why, "No history for phases like this yet, so I am using the plan's tier (work).");
}

#[test]
fn the_sentence_for_history_that_proves_nothing() {
    // Six samples: too few in this repo or for the persona, so the whole kind is used.
    let d = route(&ask(), &batch(0, 5, 1, Tier::Work, Some(5.0)));
    assert_eq!(
        d.why,
        "No tier is proven yet for phases like this (sonnet: 5 of 6 work phases passed first time), so I am using the plan's tier (work)."
    );
    // Eight samples in this repo, six of them passing: enough to count, not enough to prove.
    let d = route(&ask(), &batch(0, 6, 2, Tier::Work, Some(5.0)));
    assert_eq!(
        d.why,
        "No tier is proven yet for phases like this (sonnet: 6 of 8 like phases in this repo passed first time), so I am using the plan's tier (work)."
    );
    // Like phases exist, but none started on the plan's tier.
    let d = route(&ask(), &batch(0, 3, 0, Tier::Quick, Some(1.0)));
    assert_eq!(
        d.why,
        "No tier is proven yet for phases like this (none of the like phases so far started on work), so I am using the plan's tier (work)."
    );
}

#[test]
fn history_that_is_a_different_kind_is_not_counted_as_like() {
    let mut history = batch(0, 30, 0, Tier::Quick, Some(1.0));
    history.iter_mut().for_each(|p| p.kind = PhaseKind::Review);
    assert_eq!(route(&ask(), &history).evidence.like_phases, 0);
}

#[test]
fn a_later_attempt_is_not_a_sample() {
    // Quick failed first and then passed on think: quick has no pass to its name.
    let mut p = phase(0, Tier::Quick, false, Some(1.0));
    p.attempts.push(attempt(Tier::Think, true, Some(15.0)));
    let records = tier_records(&ask(), &[p], &Policy::default());
    assert_eq!((records[0].passed, records[0].total), (0, 1));
    assert_eq!(records[2].total, 0);
    assert_eq!(records[1].total, 0);
    // But the think attempt is what climbing from quick costs.
    assert_eq!(records[0].climb_cost_cents, Some(15.0));
}
