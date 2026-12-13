//! Where the checks stand before the work: running them on the workspace as it is, keeping
//! the results, and saying what they mean (to the worker, to the log, to the reviewer).

use super::Run;
use crate::Baseline;
use crate::prompt::BaselineCheck;
use nk_core::{EventKind, FailReason, Level, Outcome, PhaseId, PhaseKind, PhaseOutcome, PhaseSpec};

impl Run<'_> {
    /// Whether a baseline is taken for this phase: the policy asks for one and the phase has
    /// checks to take it with.
    pub(super) fn baseline_enabled(&self, phase: &PhaseSpec) -> bool {
        self.parts.policy.baseline != Baseline::Off && !phase.checks.is_empty()
    }

    /// Runs the checks of `phase` that have no baseline result yet, in order, all of them even
    /// when one fails, and writes one `BaselineFinished` per check (no attempt number). Then
    /// throws away what the checks left behind, as is done after an attempt's checks.
    ///
    /// `Ok(Ok(()))` when every check has a result. `Ok(Err(why))` ends the phase: `Cancelled`
    /// when the run was cancelled meanwhile, `Internal` when the leftovers could not be thrown
    /// away (the worker would start on a tree that is not what was committed). `Err` only when
    /// the log cannot be written.
    ///
    /// Results already held (from the log of a run being resumed) are kept and not run again,
    /// so a baseline cut short carries on from the first check without a result. Nothing here
    /// counts as an attempt or touches the budget.
    ///
    /// Under `Baseline::Proof` the loop stops right after the first check that fails, and a
    /// resume that already holds a failed result runs no baseline check at all.
    pub(super) fn run_baseline(&mut self, phase: &PhaseSpec) -> Outcome<Result<(), FailReason>> {
        let id = &phase.id;
        let have = self.baselines.get(id).map_or(0, Vec::len).min(phase.checks.len());
        self.baselines.entry(id.clone()).or_default().truncate(have);
        let proof = self.parts.policy.baseline == Baseline::Proof;
        let held_fail = proof && self.baselines.get(id).is_some_and(|held| held.iter().any(|r| !r.passed));
        let from = if held_fail { phase.checks.len() } else { have };
        let (mut cancelled, mut ran) = (false, false);
        for check in &phase.checks[from..] {
            if self.cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            ran = true;
            let (passed, exit_code, duration_ms, tail, place) = match self.run_check_marked(check, id, None)? {
                Ok(r) => {
                    self.write_check_notes(id, None, &r.notes)?;
                    (r.passed, r.exit_code, r.duration_ms, r.output_tail, r.place)
                }
                Err(fault) => {
                    self.note(id, Level::Error, format!("baseline check {} could not run: {fault}", check.name))?;
                    (false, None, 0, fault.message, None)
                }
            };
            let finished = EventKind::BaselineFinished {
                check: check.name.clone(),
                passed,
                exit_code,
                duration_ms,
                output_tail: tail.clone(),
                place,
            };
            self.emit(Some(id), None, finished)?;
            self.baselines.entry(id.clone()).or_default().push(BaselineCheck {
                name: check.name.clone(),
                passed,
                output_tail: tail,
            });
            if self.cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            if proof && !passed {
                break;
            }
        }
        if ran {
            match self.parts.workspaces.discard_changes(&self.ws) {
                Ok(false) => {}
                Ok(true) => {
                    let message = "files left behind by the checks were thrown away".to_string();
                    self.note(id, Level::Info, message)?;
                }
                Err(fault) => {
                    let message = format!("could not throw away what the checks left behind: {fault}");
                    self.note(id, Level::Error, message)?;
                    if !cancelled {
                        return Ok(Err(FailReason::Internal { detail: fault.message }));
                    }
                }
            }
        }
        if cancelled {
            return Ok(Err(FailReason::Cancelled));
        }
        Ok(Ok(()))
    }

    /// Everything done for a phase before its first attempt: take the baseline when the policy
    /// asks for one, and under `Require` refuse to start when every check already passes.
    /// `None` means go on to the first attempt; `Some(outcome)` ends the phase.
    pub(super) fn baseline_step(&mut self, phase: &PhaseSpec) -> Outcome<Option<PhaseOutcome>> {
        if !self.baseline_enabled(phase) {
            return Ok(None);
        }
        // The boundary before the checks that come before any work.
        if self.rest_here() {
            return Ok(Some(PhaseOutcome::Failed { why: FailReason::Cancelled }));
        }
        if let Err(why) = self.run_baseline(phase)? {
            return Ok(Some(PhaseOutcome::Failed { why }));
        }
        if self.parts.policy.baseline == Baseline::Require && self.unevidenced(phase) {
            let id = &phase.id;
            let message = format!(
                "every check of phase {id} already passed before any work was done, so passing them again would \
                 prove nothing, and this run requires evidence. Add a check that fails until the work is done, or \
                 do not require evidence."
            );
            self.note(id, Level::Error, message)?;
            let checks = phase.checks.iter().map(|c| c.name.clone()).collect();
            return Ok(Some(PhaseOutcome::Failed { why: FailReason::NoEvidence { checks } }));
        }
        Ok(None)
    }

    /// True when every check of `phase` has a baseline result and every one of them passed: the
    /// checks held before any work, so passing afterwards shows nothing was done.
    pub(super) fn unevidenced(&self, phase: &PhaseSpec) -> bool {
        match self.baselines.get(&phase.id) {
            Some(results) => !phase.checks.is_empty() && results.len() >= phase.checks.len() && results.iter().all(|r| r.passed),
            None => false,
        }
    }

    /// The baseline results to tell a worker about before its first attempt, in the phase's
    /// check order. Empty when there is no complete baseline, except under `Proof`, where a
    /// baseline that stopped at its first fail is told as far as it went (the prompt names the
    /// checks after it as not run).
    pub(super) fn baseline_for_prompt(&self, phase: &PhaseSpec) -> Vec<BaselineCheck> {
        let proof = self.parts.policy.baseline == Baseline::Proof;
        match self.baselines.get(&phase.id) {
            Some(results) if !phase.checks.is_empty() && results.len() >= phase.checks.len() => {
                results[..phase.checks.len()].to_vec()
            }
            Some(results) if proof && results.iter().any(|r| !r.passed) => results.clone(),
            _ => Vec::new(),
        }
    }

    /// A warning when a work phase has just passed although none of its checks was failing at
    /// the baseline: it was accepted, but the checks do not show that anything was done.
    pub(super) fn warn_if_unevidenced(&self, phase: &PhaseSpec, outcome: &PhaseOutcome) -> Outcome<()> {
        if *outcome == PhaseOutcome::Passed && self.unevidenced(phase) {
            let message = format!(
                "phase {} was accepted, but every one of its checks already passed before the work, so the checks \
                 do not show that anything was done",
                phase.id
            );
            self.note(&phase.id, Level::Warn, message)?;
        }
        Ok(())
    }

    /// The work phases `review` depends on that passed without evidence, for its prompt.
    pub(super) fn unevidenced_dependencies(&self, review: &PhaseSpec) -> Vec<PhaseId> {
        self.spec
            .phases
            .iter()
            .filter(|p| p.kind == PhaseKind::Work && review.depends.contains(&p.id))
            .filter(|p| self.passed.contains(&p.id) && self.unevidenced(p))
            .map(|p| p.id.clone())
            .collect()
    }
}
