//! The starting model for a phase, chosen from evidence.
//!
//! A phase begins on the tier its planner wrote, a guess made before any work. This crate
//! asks what the log of past attempts says instead: for phases like this one, which is the
//! cheapest tier that has been shown to pass its acceptance checks first time? It answers
//! with a [`Decision`] and a sentence saying why. Nothing here starts a process or touches
//! the engine; every function is pure except [`load_history`], which only reads run logs.
//!
//! * [`route`] decides the starting tier for one [`Ask`] from a history of [`PastPhase`]s.
//! * [`evaluate`] replays a history in time order and reports what the router would have
//!   done differently, and what that would have saved.
//! * [`history_from_events`] and [`load_history`] build the history from run logs.
#![forbid(unsafe_code)]

mod evaluate;
mod history;
mod route;
mod stats;

pub use evaluate::{Change, HigherFigures, LowerFigures, Report, evaluate, evaluate_with, render_report};
pub use history::{Loaded, files_named, history_from_events, load_history};
pub use route::{route, route_with};
pub use stats::{Z90, tier_records, wilson};

use nk_core::{PhaseKind, Runtime, Tier};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// How big the triage said the request was. Carried so a later round can look at it; the
/// router does not use it yet (see the report's open questions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Size {
    Small,
    Normal,
    Large,
}

/// What is known before a phase starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub runtime: Runtime,
    /// The tier the planner wrote (or the engine's default when it wrote none).
    pub planner_tier: Tier,
    pub kind: PhaseKind,
    pub persona: Option<String>,
    pub repo: Option<PathBuf>,
    pub size: Option<Size>,
    /// How many files the objective names. Carried, not used yet.
    pub files_named: u32,
    /// For a review: the tier the phase it reviews ran on. A review never starts below it.
    pub reviews_tier: Option<Tier>,
}

impl Ask {
    /// An ask with only the three things every phase has.
    pub fn new(runtime: Runtime, planner_tier: Tier, kind: PhaseKind) -> Self {
        Self { runtime, planner_tier, kind, persona: None, repo: None, size: None, files_named: 0, reviews_tier: None }
    }
}

/// One attempt of a past phase.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PastAttempt {
    pub tier: Tier,
    pub model: String,
    /// What the attempt cost in US cents, `None` when the provider reported none.
    pub cost_cents: Option<f64>,
    /// A work attempt passed when the worker completed and every check of the attempt passed;
    /// a review attempt passed when its verdict had no blockers.
    pub passed: bool,
}

/// A phase that really ran, with every attempt it took.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PastPhase {
    pub run: String,
    pub phase: String,
    /// When the phase first started, milliseconds since the epoch. Orders the history.
    pub at_ms: u64,
    pub kind: PhaseKind,
    pub runtime: Runtime,
    pub repo: Option<PathBuf>,
    pub persona: Option<String>,
    /// The tier the planner wrote for the phase.
    pub planner_tier: Tier,
    /// For a review: the highest tier the phases it reviews last ran on.
    pub reviews_tier: Option<Tier>,
    pub files_named: u32,
    /// In the order they were made. The first is the one the statistics are about.
    pub attempts: Vec<PastAttempt>,
}

impl PastPhase {
    /// The ask this phase would have made when it started.
    pub fn as_ask(&self) -> Ask {
        Ask {
            runtime: self.runtime,
            planner_tier: self.planner_tier,
            kind: self.kind,
            persona: self.persona.clone(),
            repo: self.repo.clone(),
            size: None,
            files_named: self.files_named,
            reviews_tier: self.reviews_tier,
        }
    }
}

/// How the router decides. The defaults are the brief's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    /// First attempts a tier needs before it can be proven.
    pub min_samples: usize,
    /// The lower bound (Wilson, 90%) of the first-time pass rate a tier must reach.
    pub min_pass: f64,
    /// The planner's tier is proven bad when the upper bound of its pass rate is under this.
    pub bad_below: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self { min_samples: 8, min_pass: 0.75, bad_below: 0.4 }
    }
}

/// How narrowly "like" was drawn for a tier's record. Always the same runtime and kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Same repository, persona and kind.
    RepoPersonaKind,
    /// Same persona and kind.
    PersonaKind,
    /// Same kind.
    Kind,
}

/// What the history says about starting a phase like this on one tier.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TierRecord {
    pub tier: Tier,
    /// The narrowest scope that had enough first attempts on this tier; the broadest when none did.
    pub scope: Scope,
    /// First attempts on this tier among like phases, and how many passed their checks.
    pub passed: usize,
    pub total: usize,
    /// The Wilson 90% bounds of the pass rate (0 to 1 when there is no sample).
    pub lower: f64,
    pub upper: f64,
    /// The model most often used for these first attempts.
    pub model: Option<String>,
    /// Mean cost of these first attempts, over those that reported one.
    pub mean_cost_cents: Option<f64>,
    /// What climbing from this tier costs: the mean cost of attempts one tier up among like
    /// phases (any tier above when none; zero at the top). `None` when nothing is known.
    pub climb_cost_cents: Option<f64>,
    /// `mean + (1 - pass rate) x climb`. When every first attempt passed the climb does not
    /// matter, so this is the mean alone. `None` when a figure it needs is unknown.
    pub expected_cost_cents: Option<f64>,
    /// Enough samples and a lower bound at or above the bar.
    pub proven: bool,
}

/// Why the router chose what it chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// A tier at or below the plan's is proven; the cheapest was taken.
    Proven,
    /// No like phase has run before.
    NoHistory,
    /// Like phases exist but no tier at or below the plan's is proven: the plan's tier is kept.
    Unproven,
    /// The plan's tier is proven bad; one tier up.
    PlannerBad,
}

/// The evidence behind a decision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    /// One record per tier, quick to apex.
    pub tiers: Vec<TierRecord>,
    /// How many past phases share the ask's runtime and kind.
    pub like_phases: usize,
    pub basis: Basis,
    /// A review was moved up to the tier of the work it reviews, or to the work tier.
    pub floored: bool,
}

/// The starting tier for a phase, and the reason.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub tier: Tier,
    /// One plain sentence fit for a thread.
    pub why: String,
    pub evidence: Evidence,
    /// What starting on `tier` is expected to cost, when the history says.
    pub expected_cost_cents: Option<f64>,
}

#[cfg(test)]
mod testkit;
