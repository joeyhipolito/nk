use super::{attempt, batch, phase};
use crate::{PastPhase, evaluate, render_report};
use nk_core::Tier;

/// Ten quick-planned phases that all pass on quick at 1 cent, then ten work-planned phases that
/// all pass on work at 5 cents. By construction the router should learn quick is enough.
fn learns_quick() -> Vec<PastPhase> {
    let mut history = batch(0, 10, 0, Tier::Quick, Some(1.0));
    history.iter_mut().for_each(|p| p.planner_tier = Tier::Quick);
    history.extend(batch(100, 10, 0, Tier::Work, Some(5.0)));
    history
}

#[test]
fn a_history_where_quick_is_enough_is_found_to_be_cheaper_by_construction() {
    let report = evaluate(&learns_quick());
    assert_eq!(report.phases, 20);
    // The first nine quick phases have fewer than nine samples before them: nothing is proven.
    assert_eq!(report.no_evidence, 9);
    // The tenth sees nine passes and starts where it did.
    assert_eq!(report.unchanged, 1);
    // Every work-planned phase would have started on quick, and quick's later record is 10 of 10.
    assert_eq!(report.lower.phases, 10);
    assert_eq!(report.lower.would_have_passed, 10);
    assert_eq!(report.lower.doubtful, 0);
    assert!((report.lower.saved_cents - 40.0).abs() < 1e-9, "{}", report.lower.saved_cents);
    assert_eq!(report.higher.phases, 0);
    assert_eq!(report.changes.len(), 10);
    assert!(report.changes.iter().all(|c| c.routed_tier == Tier::Quick && c.actual_tier == Tier::Work));
}

#[test]
fn the_router_only_sees_phases_before_each_one_whatever_order_they_arrive_in() {
    let mut history = learns_quick();
    let forward = evaluate(&history);
    history.reverse();
    assert_eq!(evaluate(&history), forward);
}

#[test]
fn the_first_phase_never_has_evidence_even_if_everything_after_it_is_proof() {
    let report = evaluate(&batch(0, 40, 0, Tier::Quick, Some(1.0)));
    assert!(report.no_evidence >= 9);
    assert!(report.changes.iter().all(|c| c.phase == "build"));
    let first = evaluate(&batch(0, 1, 0, Tier::Quick, Some(1.0)));
    assert_eq!((first.no_evidence, first.unchanged), (1, 0));
}

#[test]
fn a_planner_tier_that_fails_is_routed_up_and_the_failed_attempts_are_counted() {
    // Twelve phases planned on work whose first attempt fails and whose second, on think, passes.
    let history: Vec<PastPhase> = (0..12)
        .map(|i| {
            let mut p = phase(i, Tier::Work, false, Some(5.0));
            p.attempts.push(attempt(Tier::Think, true, Some(15.0)));
            p
        })
        .collect();
    let report = evaluate(&history);
    // After eight failures the plan's tier is proven bad: phases nine to twelve start higher.
    assert_eq!(report.no_evidence, 8);
    assert_eq!(report.higher.phases, 4);
    assert_eq!(report.higher.failed_attempts_avoided, 4);
    assert!((report.higher.avoided_cents - 20.0).abs() < 1e-9);
    assert_eq!(report.lower.phases, 0);
    assert!(report.changes.iter().all(|c| c.routed_tier == Tier::Think && c.actual_tier == Tier::Work));
}

#[test]
fn a_lower_start_whose_later_record_is_poor_is_doubtful_not_a_saving() {
    // Quick looks proven early (nine passes), then fails for the rest; a work-planned phase
    // in the middle would have started on quick, but quick's whole record does not support it.
    let mut history = batch(0, 9, 0, Tier::Quick, Some(1.0));
    history.iter_mut().for_each(|p| p.planner_tier = Tier::Quick);
    history.push(phase(50, Tier::Work, true, Some(5.0)));
    let mut later = batch(100, 0, 30, Tier::Quick, Some(1.0));
    later.iter_mut().for_each(|p| p.planner_tier = Tier::Quick);
    history.extend(later);
    let report = evaluate(&history);
    assert_eq!(report.lower.phases, 1);
    assert_eq!(report.lower.would_have_passed, 0);
    assert_eq!(report.lower.doubtful, 1);
    assert_eq!(report.lower.saved_cents, 0.0);
    assert_eq!(report.changes[0].saved_cents, None);
    assert!(report.changes[0].later_pass_rate.is_some_and(|r| r < 0.75));
}

#[test]
fn savings_are_left_out_when_a_cost_is_unknown_and_that_is_counted() {
    let mut history = learns_quick();
    history.iter_mut().filter(|p| p.at_ms >= 100).for_each(|p| p.attempts[0].cost_cents = None);
    let report = evaluate(&history);
    assert_eq!(report.lower.would_have_passed, 10);
    assert_eq!(report.lower.cost_unknown, 10);
    assert_eq!(report.lower.saved_cents, 0.0);
}

#[test]
fn an_empty_history_gives_an_empty_report() {
    let report = evaluate(&[]);
    assert_eq!((report.phases, report.no_evidence, report.unchanged, report.changes.len()), (0, 0, 0, 0));
    assert!(!report.caveats.is_empty());
}

#[test]
fn the_text_says_the_numbers_and_what_cannot_be_known() {
    let text = render_report(&evaluate(&learns_quick()));
    assert!(text.contains("Replayed 20 phases"), "{text}");
    assert!(text.contains("Would have started lower:           10"), "{text}");
    assert!(text.contains("money saved on those: $0.40"), "{text}");
    assert!(text.contains("What this cannot tell:"), "{text}");
    assert!(text.contains("never ran on a phase is an estimate"), "{text}");
}
