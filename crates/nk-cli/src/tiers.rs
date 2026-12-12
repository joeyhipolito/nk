//! Choosing the tier each phase of a mission starts on, before the mission runs.
//!
//! The plan writes a `TIER:` for each phase, a guess made before any work. With Jev on, three
//! sources are weighed for each **work** phase, strongest evidence first:
//!
//! 1. `nk-route`, when past runs prove a tier (`Basis::Proven`) or prove the plan's tier bad
//!    (`Basis::PlannerBad`);
//! 2. otherwise Jev, which scores the objective against the September rubric (no persona
//!    floor, no fallback on low confidence: see `nk-jev`);
//! 3. otherwise the plan's own tier.
//!
//! A **review** phase keeps `nk-route`'s own rule (never below the work tier, never below the
//! work it reviews) and is not sent to Jev.
//!
//! The choice is not made inside the engine, which this crate does not change. It is made on
//! the spec just before the run, and the reason for each phase goes into the run's log as an
//! info note as soon as the run's workspace is being prepared (see [`take_notes`] and
//! `wiring::NotingWorkspaces`), which is before any phase starts. Each note names the plan's
//! own tier, because the `RunStarted` event holds the spec as it was run, tiers included.

use crate::narrate::tier_word;
use nk_core::{CancelToken, MissionRunner, MissionSpec, Outcome, PhaseId, PhaseKind, PhaseSpec, RunSummary, Runtime, Tier};
use nk_jev::Jev;
use nk_route::{Ask, Basis, PastPhase, files_named, route};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// What Jev said about a phase: the tier and how sure it was, or why it could not say.
pub(crate) type Score = Outcome<(Tier, f64)>;

thread_local! {
    /// The notes for the run about to start on this thread. The engine runs a mission on the
    /// thread that calls it, and prepares the workspace on that same thread, so a note left
    /// here by [`RoutedRunner`] is picked up by that run's own workspace step and by no other.
    static PENDING: RefCell<Vec<(PhaseId, String)>> = const { RefCell::new(Vec::new()) };
}

/// Leaves `notes` for the run this thread is about to start.
pub(crate) fn leave_notes(notes: Vec<(PhaseId, String)>) {
    PENDING.with(|pending| *pending.borrow_mut() = notes);
}

/// Takes the notes left for this thread's run (and leaves none behind).
pub(crate) fn take_notes() -> Vec<(PhaseId, String)> {
    PENDING.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

/// What kind of work a tier answer from Jev stands for, in words for a note.
fn jev_label(tier: Tier) -> &'static str {
    match tier {
        Tier::Quick => "mechanical, checkable work",
        Tier::Work => "ordinary implementation",
        Tier::Think | Tier::Apex => "design, security or cross-cutting work",
    }
}

/// Why the history did not settle a phase, for the note.
fn history_clause(basis: Basis) -> &'static str {
    match basis {
        Basis::NoHistory => "no history for phases like this yet",
        _ => "the history of phases like this does not prove a tier yet",
    }
}

/// The spec with each phase's starting tier chosen, and a note for every phase saying why.
///
/// `defaults` are the engine's default runtime and tier, used for a phase that names none.
/// `score` is given the work phases that history did not settle and returns Jev's answer for
/// each by phase id; a phase it leaves out is treated as "Jev could not be asked".
pub(crate) fn plan_tiers(
    spec: &MissionSpec,
    defaults: (Runtime, Tier),
    history: &[PastPhase],
    score: impl FnOnce(&[&PhaseSpec]) -> HashMap<PhaseId, Score>,
) -> (MissionSpec, Vec<(PhaseId, String)>) {
    let planned = |phase: &PhaseSpec| phase.tier.unwrap_or(defaults.1);
    let ask_for = |phase: &PhaseSpec, reviews_tier: Option<Tier>| Ask {
        runtime: phase.runtime.unwrap_or(defaults.0),
        planner_tier: planned(phase),
        kind: phase.kind,
        persona: phase.persona.clone(),
        repo: spec.repo.clone(),
        size: None,
        files_named: files_named(&phase.objective),
        reviews_tier,
    };

    // Work phases do not depend on one another's routed tier, so history settles them first
    // and Jev is asked, all at once, only about those it did not settle.
    let unsettled: Vec<&PhaseSpec> = spec
        .phases
        .iter()
        .filter(|p| p.kind == PhaseKind::Work)
        .filter(|p| !matches!(route(&ask_for(p, None), history).evidence.basis, Basis::Proven | Basis::PlannerBad))
        .collect();
    let mut scores = if unsettled.is_empty() { HashMap::new() } else { score(&unsettled) };

    let mut routed = spec.clone();
    let mut tiers: HashMap<PhaseId, Tier> = HashMap::new();
    let mut notes = Vec::new();
    for phase in &mut routed.phases {
        let plan = planned(phase);
        let reviews_tier = (phase.kind == PhaseKind::Review).then(|| phase.depends.iter().filter_map(|d| tiers.get(d).copied()).max()).flatten();
        let decision = route(&ask_for(phase, reviews_tier), history);
        let (tier, note) = match (phase.kind, decision.evidence.basis) {
            (PhaseKind::Review, _) | (_, Basis::Proven | Basis::PlannerBad) => (decision.tier, format!("{} The plan said {}.", decision.why.trim_end(), tier_word(plan))),
            (PhaseKind::Work, basis) => match scores.remove(&phase.id) {
                Some(Ok((tier, probability))) => (
                    tier,
                    format!(
                        "Starting on {}: Jev scored this as {} ({probability:.2}); {}. The plan said {}.",
                        tier_word(tier),
                        jev_label(tier),
                        history_clause(basis),
                        tier_word(plan)
                    ),
                ),
                other => {
                    let why = match other {
                        Some(Err(fault)) => format!("Jev could not say ({})", fault.message),
                        _ => "Jev was not asked".to_string(),
                    };
                    (plan, format!("Starting on {}: the plan's tier; {}, and {why}.", tier_word(plan), history_clause(basis)))
                }
            },
        };
        tiers.insert(phase.id.clone(), tier);
        notes.push((phase.id.clone(), note));
        if tier != plan {
            phase.tier = Some(tier);
        }
    }
    (routed, notes)
}

/// Asks Jev about each phase, all at once, and returns the answers by phase id.
pub(crate) fn ask_jev(jev: &Jev, phases: &[&PhaseSpec]) -> HashMap<PhaseId, Score> {
    std::thread::scope(|scope| {
        let asked: Vec<_> = phases
            .iter()
            .map(|phase| {
                let handle = scope.spawn(|| nk_jev::tier_for(jev, &phase.objective, phase.persona.as_deref(), phase.kind));
                (phase.id.clone(), handle)
            })
            .collect();
        asked
            .into_iter()
            .map(|(id, handle)| {
                let answer = handle.join().unwrap_or_else(|_| Err(nk_core::Fault::internal("the Jev question stopped unexpectedly")));
                (id, answer)
            })
            .collect()
    })
}

/// A [`MissionRunner`] that chooses each phase's starting tier, then hands the mission to the
/// runner it wraps.
pub(crate) struct RoutedRunner {
    pub inner: Arc<dyn MissionRunner>,
    pub jev: Arc<Jev>,
    /// Where past runs are read from, to prove (or not) a tier.
    pub runs_dir: PathBuf,
    /// The engine's default runtime and tier, for a phase that names neither.
    pub defaults: (Runtime, Tier),
}

impl RoutedRunner {
    /// Chooses the tiers of the mission's phases, then starts it with `start`: the same for a run
    /// the engine names and for one the caller named.
    fn routed(&self, spec: &MissionSpec, start: impl FnOnce(&MissionSpec) -> Outcome<RunSummary>) -> Outcome<RunSummary> {
        // A history that cannot be read is no history: the choice falls to Jev or the plan.
        let history = nk_route::load_history(&self.runs_dir).map(|loaded| loaded.phases).unwrap_or_default();
        let (routed, notes) = plan_tiers(spec, self.defaults, &history, |phases| ask_jev(&self.jev, phases));
        leave_notes(notes);
        let result = start(&routed);
        let _ = take_notes();
        result
    }
}

impl MissionRunner for RoutedRunner {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        self.routed(spec, |routed| self.inner.run(routed, cancel))
    }

    fn run_as(&self, spec: &MissionSpec, run: &nk_core::RunId, cancel: &CancelToken) -> Outcome<RunSummary> {
        self.routed(spec, |routed| self.inner.run_as(routed, run, cancel))
    }

    fn new_run_id(&self) -> Option<nk_core::RunId> {
        self.inner.new_run_id()
    }
}

#[cfg(test)]
mod tests;
