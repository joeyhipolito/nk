//! Numbers about runs, and a short list of things that look wrong.
//!
//! This crate only reads run folders (`<runs-dir>/<run-id>/events.jsonl`); it never changes
//! them. The flow is:
//!
//! 1. [`scan`] reads every run folder into a [`RunFacts`].
//! 2. [`summarise`] turns facts into a [`Summary`] over a [`Window`]; [`trend`] turns them
//!    into daily or weekly [`TrendBucket`]s; [`oddities`] picks out runs that look wrong.
//! 3. [`render_summary`] draws a summary as a table; everything is also `Serialize`, and
//!    [`to_json`] prints any of it.
//!
//! Money is never guessed. A cost that is missing stays missing: totals add up the costs
//! that are known and say separately how many were not. The same goes for evidence: a work
//! phase whose log has no baseline is "unknown", never "proved" or "not proved" (see
//! [`Evidence`]).
#![forbid(unsafe_code)]
// Tests may unwrap and expect.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity))]

mod evidence;
mod facts;
mod math;
mod oddities;
mod render;
mod summary;
mod trend;

#[cfg(test)]
mod testkit;
#[cfg(test)]
mod follow_up_stats_tests;

pub use evidence::{Evidence, EvidenceFigures, EvidenceState};
pub use facts::{AttemptFacts, PhaseFacts, RunFacts, RunStatus, facts_from_events, failure_kind, scan};
pub use math::{Spread, percentile};
pub use oddities::{Oddity, OddityKind, oddities, oddities_at};
pub use render::{render_summary, to_json};
pub use summary::{Chain, Group, OpenFigures, Outcomes, ReasonCount, ReviewFigures, Summary, Window, in_window, summarise, summarise_at};
pub use trend::{Bucket, TrendBucket, trend};
