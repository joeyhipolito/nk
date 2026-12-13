//! The eval harness: replays real past missions against the engine and scores them.
//!
//! An eval case is a folder holding `case.json`, a mission file and a starting repo. A
//! trial copies the repo into a temporary folder, runs the mission there through any
//! [`nk_core::MissionRunner`], then runs the case's *graders* on a fresh checkout of the
//! branch the run produced. Graders are the answer key: the mission never sees them.
//! Trial results fold into a [`Report`], which is JSON on disk and can be [`compare`]d
//! with an earlier one to see what a change to the engine did.
//!
//! A report records the [`Settings`] its numbers were made under (baseline mode, sandbox,
//! runtime, the model of each tier, the cost switches, the reviewers' effort among them), and each trial counts how many of
//! its accepted work phases were proved by a check that failed before the work, and the
//! [`Tokens`] its run spent. `compare` names, before any number, every setting that differs
//! between two reports, then prints each case's and the total's pass rate, cost, time and
//! tokens side by side with the difference.
//!
//! Nothing here starts a real agent. The runner and the checker are passed in.
#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod case;
mod evidence;
#[cfg(test)]
mod compare_tests;
#[cfg(test)]
mod evidence_tests;
mod git;
mod report;
mod run;
#[cfg(test)]
mod testkit;
mod tokens;

pub use case::{Case, Expect, RepoSource, load_case};
pub use evidence::{Settings, Switches, TierModels, UNKNOWN};
pub use report::{CaseChange, CaseReport, Comparison, OverallChange, Report, Stats, compare};
pub use run::{CaseResult, GraderResult, TrialResult, run_case};
pub use tokens::Tokens;
