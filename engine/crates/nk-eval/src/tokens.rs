//! Tokens: what a trial's run read and wrote, summed from the run's own events.

use nk_core::{Event, EventKind};
use serde::{Deserialize, Serialize};

/// Tokens by kind. For one trial: summed over every attempt the run finished (the same numbers `nk stats`
/// reads). For a case or the whole report: summed over its trials.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    /// Input tokens that were not served from the cache.
    pub input: u64,
    /// Output tokens.
    pub output: u64,
    /// Input tokens read from the cache.
    pub cache_read: u64,
    /// Input tokens written to the cache.
    pub cache_write: u64,
}

impl Tokens {
    /// Everything the model read: input, cache read and cache write.
    pub fn read(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    /// This and `other` added together.
    pub fn plus(&self, other: &Tokens) -> Tokens {
        Tokens {
            input: self.input + other.input,
            output: self.output + other.output,
            cache_read: self.cache_read + other.cache_read,
            cache_write: self.cache_write + other.cache_write,
        }
    }
}

/// The tokens of a run, summed over its `AttemptFinished` events. `None` ("unknown", never 0) when the events hold no token
/// count at all (no attempt finished, or every attempt reported none), and **when any attempt reported no usage**: a worker
/// reports its tokens only in its final result line, so an attempt killed at its timeout, cancelled, or crashed before the end
/// has none, and its zeros are not a count. That is how the run's cost is treated too (it becomes unknown as soon as one attempt
/// has none), so a trial whose cost is unknown does not show tokens as known and too low. An attempt that reported a cost (even
/// 0, as a resume of a session that is gone does) did report; one that has tokens did. The events carry no count of model turns,
/// so there is none here.
pub(crate) fn tokens_of(events: &[Event]) -> Option<Tokens> {
    let mut total = Tokens::default();
    for event in events {
        if let EventKind::AttemptFinished { result } = &event.kind {
            let u = &result.usage;
            let tokens = Tokens { input: u.input_tokens, output: u.output_tokens, cache_read: u.cache_read_tokens, cache_write: u.cache_write_tokens };
            if tokens == Tokens::default() && u.cost_usd.is_none() {
                return None;
            }
            total = total.plus(&tokens);
        }
    }
    (total != Tokens::default()).then_some(total)
}
