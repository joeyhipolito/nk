//! What a run (or one phase) is known to have cost, when some attempts reported no cost.
//!
//! `RunSummary::cost_usd` is `None` as soon as one attempt had no cost, which is the contract: a
//! cost is never guessed. But "cost unknown" throws away what is known. A run with eleven
//! attempts that priced themselves and one that did not has cost at least what the eleven cost.
//! [`CostFloor`] keeps both facts: the sum of what was reported, and how many finished attempts
//! reported nothing.

use nk_core::{Event, EventKind, PhaseId};
use std::collections::HashSet;

/// The least a run or phase cost, and how many finished attempts could not say.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CostFloor {
    /// The sum of the costs attempts reported, in US dollars.
    pub known_usd: f64,
    /// Finished attempts that reported a cost.
    pub priced_attempts: u32,
    /// Finished attempts that reported no cost.
    pub unknown_attempts: u32,
}

impl CostFloor {
    /// What every finished attempt in `events` cost, or `phase`'s attempts only when one is
    /// given. An attempt still running is not counted yet, as in the folded run state.
    pub fn from_events(events: &[Event], phase: Option<&PhaseId>) -> Self {
        let mut seen: HashSet<(PhaseId, u32)> = HashSet::new();
        let mut floor = Self::default();
        for event in events {
            let (Some(id), Some(attempt)) = (&event.phase, event.attempt) else { continue };
            if phase.is_some_and(|wanted| wanted != id) {
                continue;
            }
            if let EventKind::AttemptFinished { result } = &event.kind
                && seen.insert((id.clone(), attempt))
            {
                match result.usage.cost_usd {
                    Some(cost) => {
                        floor.known_usd += cost;
                        floor.priced_attempts += 1;
                    }
                    None => floor.unknown_attempts += 1,
                }
            }
        }
        floor
    }

    /// Whether every attempt reported its cost, so `known_usd` is the whole cost.
    pub fn is_exact(&self) -> bool {
        self.unknown_attempts == 0
    }

    /// Whether the known part says something: some attempts reported a cost and some did not.
    /// With no attempt priced there is no floor to give, only `cost unknown`.
    pub fn is_floor(&self) -> bool {
        self.unknown_attempts > 0 && self.priced_attempts > 0
    }

    /// The cost as a person reads it: `$1.2000` when it is exact, `at least $1.2000 (2 attempts
    /// with no cost reported)` when some attempts reported a cost and some did not, and `cost
    /// unknown` when none did.
    pub fn describe(&self) -> String {
        if self.unknown_attempts > 0 && self.priced_attempts == 0 {
            return "cost unknown".to_string();
        }
        describe_floor(&format!("${:.4}", self.known_usd), self.unknown_attempts)
    }
}

/// The wording of a cost that may be a floor: the money as already formatted, and how many
/// attempts reported none. Shared so every place that shows a cost says it the same way.
pub fn describe_floor(money: &str, unknown_attempts: u32) -> String {
    match unknown_attempts {
        0 => money.to_string(),
        1 => format!("at least {money} (1 attempt with no cost reported)"),
        n => format!("at least {money} ({n} attempts with no cost reported)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{AttemptResult, RunId, Runtime, Tier, Usage, WorkerExit};

    fn started(seq: u64, phase: &str, attempt: u32) -> Event {
        Event {
            seq,
            at_ms: seq,
            run: RunId::from("run_t"),
            phase: Some(phase.into()),
            attempt: Some(attempt),
            kind: EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None },
        }
    }

    fn finished(seq: u64, phase: &str, attempt: u32, cost: Option<f64>) -> Event {
        let usage = Usage { cost_usd: cost, ..Usage::default() };
        let result = AttemptResult { exit: WorkerExit::Completed, usage, session: None, final_text: String::new() };
        Event {
            seq,
            at_ms: seq,
            run: RunId::from("run_t"),
            phase: Some(phase.into()),
            attempt: Some(attempt),
            kind: EventKind::AttemptFinished { result },
        }
    }

    #[test]
    fn a_run_where_every_attempt_priced_itself_is_exact() {
        let events = [started(1, "a", 1), finished(2, "a", 1, Some(0.25)), started(3, "b", 1), finished(4, "b", 1, Some(0.5))];
        let floor = CostFloor::from_events(&events, None);
        assert_eq!(floor, CostFloor { known_usd: 0.75, priced_attempts: 2, unknown_attempts: 0 });
        assert!(floor.is_exact());
        assert_eq!(floor.describe(), "$0.7500");
    }

    #[test]
    fn one_attempt_with_no_cost_makes_a_floor_not_an_unknown() {
        let events = [started(1, "a", 1), finished(2, "a", 1, Some(0.25)), started(3, "a", 2), finished(4, "a", 2, None)];
        let floor = CostFloor::from_events(&events, None);
        assert_eq!(floor.known_usd, 0.25);
        assert_eq!(floor.unknown_attempts, 1);
        assert_eq!(floor.describe(), "at least $0.2500 (1 attempt with no cost reported)");
    }

    #[test]
    fn when_no_attempt_reported_a_cost_there_is_no_floor_to_give() {
        let events = [finished(2, "a", 1, None), finished(4, "a", 2, None)];
        let floor = CostFloor::from_events(&events, None);
        assert_eq!((floor.priced_attempts, floor.unknown_attempts), (0, 2));
        assert!(!floor.is_floor());
        assert_eq!(floor.describe(), "cost unknown");
    }

    #[test]
    fn several_unpriced_attempts_are_counted_in_the_plural() {
        let events = [finished(2, "a", 1, None), finished(4, "a", 2, None), finished(6, "a", 3, Some(1.0))];
        assert_eq!(CostFloor::from_events(&events, None).describe(), "at least $1.0000 (2 attempts with no cost reported)");
    }

    #[test]
    fn an_attempt_still_running_is_not_counted_yet() {
        let events = [started(1, "a", 1), finished(2, "a", 1, Some(0.1)), started(3, "a", 2)];
        let floor = CostFloor::from_events(&events, None);
        assert_eq!((floor.known_usd, floor.unknown_attempts), (0.1, 0));
    }

    #[test]
    fn one_phase_can_be_asked_for_alone() {
        let events = [
            started(1, "a", 1),
            finished(2, "a", 1, Some(0.25)),
            started(3, "b", 1),
            finished(4, "b", 1, None),
            started(5, "b", 2),
            finished(6, "b", 2, Some(0.5)),
        ];
        let a = CostFloor::from_events(&events, Some(&"a".into()));
        let b = CostFloor::from_events(&events, Some(&"b".into()));
        assert_eq!((a.known_usd, a.unknown_attempts), (0.25, 0));
        assert_eq!((b.known_usd, b.unknown_attempts), (0.5, 1));
    }

    #[test]
    fn a_run_with_no_attempts_cost_a_real_zero() {
        let floor = CostFloor::from_events(&[], None);
        assert!(floor.is_exact());
        assert_eq!(floor.describe(), "$0.0000");
    }

    #[test]
    fn an_attempt_seen_twice_is_counted_once() {
        let events = [started(1, "a", 1), finished(2, "a", 1, Some(0.25)), finished(3, "a", 1, Some(0.25))];
        assert_eq!(CostFloor::from_events(&events, None).known_usd, 0.25);
    }

    #[test]
    fn the_wording_is_shared() {
        assert_eq!(describe_floor("$3.00", 0), "$3.00");
        assert_eq!(describe_floor("$3.00", 4), "at least $3.00 (4 attempts with no cost reported)");
    }
}
