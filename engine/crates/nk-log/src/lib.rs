//! The run log of the Nanika engine.
//!
//! A run lives in a folder: `<runs-dir>/<run-id>/events.jsonl`, one [`nk_core::Event`]
//! per line. This crate writes that file ([`RunLog`], which is an `EventSink`), reads it
//! back ([`read_events`]), watches it grow ([`follow`]), and folds it into the state that
//! `status` and Nanika show ([`RunState::fold`]).
#![forbid(unsafe_code)]
// Tests may unwrap, and a test helper may hold a tuple-heavy recording type.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity))]

mod follow;
mod log;
mod state;
#[cfg(test)]
mod effort_record_tests;
#[cfg(test)]
mod check_place_tests;
#[cfg(test)]
mod open_findings_state_tests;

pub use follow::{Follow, follow};
pub use log::{EVENTS_FILE, LOCK_FILE, MISSION_ALTERED_FIELD, RunLog, read_events};
pub use state::{
    AttemptState, ChangeState, CheckState, NoteState, PhaseState, PhaseStatus, PlaceState, QuestionState,
    ReviewState, RunState, RunStatus, TokenTotals, WorkspaceState,
};
