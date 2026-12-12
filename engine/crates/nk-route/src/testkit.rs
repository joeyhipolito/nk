//! Test-only helpers: made-up histories and made-up run logs.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod evaluate_tests;
mod history_tests;
mod route_tests;

use crate::{Ask, PastAttempt, PastPhase};
use nk_core::{PhaseKind, Runtime, Tier};

/// The model name each tier ran on in the made-up histories. The top of the Claude ladder is
/// Opus, so `apex` runs on the same model as `think`.
pub fn model(tier: Tier) -> &'static str {
    match tier {
        Tier::Quick => "haiku",
        Tier::Work => "sonnet",
        Tier::Think | Tier::Apex => "opus",
    }
}

pub fn attempt(tier: Tier, passed: bool, cost_cents: Option<f64>) -> PastAttempt {
    PastAttempt { tier, model: model(tier).to_string(), cost_cents, passed }
}

/// One work phase of the repo `r` and persona `p`, planned on `work`, with one attempt.
pub fn phase(at_ms: u64, tier: Tier, passed: bool, cost_cents: Option<f64>) -> PastPhase {
    PastPhase {
        run: format!("run-{at_ms}"),
        phase: "build".to_string(),
        at_ms,
        kind: PhaseKind::Work,
        runtime: Runtime::Claude,
        repo: Some("r".into()),
        persona: Some("p".to_string()),
        planner_tier: Tier::Work,
        reviews_tier: None,
        files_named: 0,
        attempts: vec![attempt(tier, passed, cost_cents)],
    }
}

/// `pass` phases that passed first time and `fail` that did not, all on `tier`, starting at
/// time `start` and one millisecond apart.
pub fn batch(start: u64, pass: usize, fail: usize, tier: Tier, cost_cents: Option<f64>) -> Vec<PastPhase> {
    (0..pass + fail).map(|i| phase(start + i as u64, tier, i < pass, cost_cents)).collect()
}

/// The ask that matches `phase`: Claude, planned on `work`, repo `r`, persona `p`.
pub fn ask() -> Ask {
    let mut ask = Ask::new(Runtime::Claude, Tier::Work, PhaseKind::Work);
    ask.repo = Some("r".into());
    ask.persona = Some("p".to_string());
    ask
}
