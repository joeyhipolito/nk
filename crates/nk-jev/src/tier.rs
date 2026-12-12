//! The first tier of a phase, chosen by Jev.

use crate::{Choice, Jev, Question};
use nk_core::{Outcome, PhaseKind, Tier};

/// The most characters of an objective sent to Jev. Longer ones are cut; the start of an
/// objective says what it is.
const OBJECTIVE_MAX: usize = 4000;

// The rubric is the one measured on 2026-09-23 (94.8% agreement with two blind judges, against
// 64.7% for keyword rules; see `docs/research/jev-gateway-eval-2026-09-23.md`). Do not tidy
// the wording: any edit invalidates that measurement.
const INSTRUCTIONS: &str = "Which model tier does this task genuinely need? Judge the real demand, not keywords. If it spans tiers, pick the tier its hardest required part needs.";
const QUICK: &str = "A purely mechanical edit with no change in logic or behavior: fix a typo, rename a symbol, reformat code, update a comment or docstring, bump a trivial config value. No design judgment needed.";
const GENERAL: &str = "Produces prose or analysis, not code: research, summarize, compare options, explain, write documentation or an article, translate, write a report from existing material.";
const WORK: &str = "Standard engineering with a reasonably clear goal: implement a feature, fix a bug, write or run tests, refactor, wire up an integration, run a defined verification and record results. Needs real coding skill but not novel design.";
const THINK: &str = "Needs deep judgment: architecture or system design, security audit or threat modeling, adversarial review of correctness, reconciling conflicting requirements, high-ambiguity or high-blast-radius decisions, or reasoning across several interacting systems.";

/// The question Jev is asked about a task: the evaluation's rubric, with the persona and the
/// objective as the text being judged. No persona rule and no keyword is added: the
/// evaluation showed that forcing think for some personas, and falling back to other rules
/// when Jev was unsure, both made the choice worse.
pub(crate) fn question(objective: &str, persona: Option<&str>) -> Question {
    let objective: String = objective.trim().chars().take(OBJECTIVE_MAX).collect();
    Question {
        state: format!("Persona: {}\nTask: {objective}", persona.map(str::trim).filter(|p| !p.is_empty()).unwrap_or("none")),
        instructions: INSTRUCTIONS.to_string(),
        choices: vec![Choice::new("quick", QUICK), Choice::new("general", GENERAL), Choice::new("work", WORK), Choice::new("think", THINK)],
    }
}

/// The tier an answer stands for. The rubric has a fourth option, prose and analysis, which
/// the engine has no tier of its own for: it starts on the work tier.
fn tier_of(option: &str) -> Option<Tier> {
    match option {
        "quick" => Some(Tier::Quick),
        "general" | "work" => Some(Tier::Work),
        "think" => Some(Tier::Think),
        _ => None,
    }
}

/// The tier a phase should start on, and how sure Jev is (the probability of the option it
/// chose, 0 to 1).
///
/// A review never starts below the work tier, because a reviewer weaker than the work it
/// reads is not a review. Beyond that there is no floor and no fallback here: a failure is
/// a fault, and the caller decides what to do without Jev.
pub fn tier_for(jev: &Jev, objective: &str, persona: Option<&str>, kind: PhaseKind) -> Outcome<(Tier, f64)> {
    let answer = jev.ask(&question(objective, persona))?;
    let tier = tier_of(&answer.option).ok_or_else(|| nk_core::Fault::internal(format!("Jev chose an option with no tier: {}", answer.option)))?;
    let tier = if kind == PhaseKind::Review { tier.max(Tier::Work) } else { tier };
    Ok((tier, answer.probability))
}
