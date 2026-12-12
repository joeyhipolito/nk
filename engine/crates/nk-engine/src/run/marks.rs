//! Writing down the programs the checker starts: `ProcessStarted` with the role `Check`.

use super::Run;
use nk_core::{CheckResult, CheckSpec, EventKind, Fault, Level, Outcome, PhaseId, ProcessRole};
use std::cell::RefCell;

/// The variable that holds the commit the work started from, in every check's environment.
pub(crate) const NK_BASE: &str = "NK_BASE";
/// The variable that holds the commit the workspace was at when the check's phase started.
pub(crate) const NK_PHASE_BASE: &str = "NK_PHASE_BASE";

impl Run<'_> {
    /// Writes what a checker said about how it ran a check, one `Note` each, in the order it said them (core change 14). `attempt`
    /// is `None` for a baseline check. Nothing is written for a check that ran here as always.
    pub(super) fn write_check_notes(&self, phase: &PhaseId, attempt: Option<u32>, notes: &[(Level, String)]) -> Outcome<()> {
        for (level, message) in notes {
            self.sink.emit(Some(phase), attempt, EventKind::Note { level: *level, message: message.clone() })?;
        }
        Ok(())
    }

    /// Runs one check through `Checker::run_with` (with `NK_BASE` set), and writes down every program the checker
    /// tells about as `ProcessStarted` (role `Check`) with the phase and the attempt, so that a
    /// later start of the engine can end it if this one dies first. `attempt` is `None` for a
    /// baseline check.
    ///
    /// The outer `Err` is the log refusing a write, which stops the run; the inner outcome is
    /// the checker's, as `Checker::run` gives it.
    pub(super) fn run_check_marked(
        &self,
        check: &CheckSpec,
        phase: &PhaseId,
        attempt: Option<u32>,
    ) -> Outcome<Outcome<CheckResult>> {
        let refused: RefCell<Option<Fault>> = RefCell::new(None);
        // Every check, before any work and after an attempt, is told the commit the mission started
        // from (`NK_BASE`) and the commit the workspace was at when its phase started
        // (`NK_PHASE_BASE`, the same after a rework and after a resume): the attempt's change is
        // already a commit by then, so `git diff` shows nothing and only these name the state before.
        let vars = [(NK_BASE, self.ws.base_commit.as_str()), (NK_PHASE_BASE, self.phase_base(phase))];
        // A note left by an earlier check that was never written must not be written as this one's.
        let _ = nk_room::take_wait_notes();
        // A check before any work (a baseline check, `attempt` is `None`) is asked for as such (core change 15): a checker that
        // confirms a fail somewhere else may skip that for the baseline that only records (the worker is shown it). Under `Require`
        // it is asked for as every check is.
        let ask = |pid: u32, started: u64, tag: u64| -> Outcome<()> {
            // The first call comes right after the checker had its room, before the command is started:
            // a wait that was long enough to matter, or that gave up, is written on the phase now, so the
            // log says when the wait ended. A checker with no room leaves no note, and nothing is written.
            if pid == 0 && started == 0 {
                for note in nk_room::take_wait_notes() {
                    let level = if note.without_room { Level::Warn } else { Level::Info };
                    if let Err(fault) = self.sink.emit(Some(phase), attempt, EventKind::Note { level, message: note.text }) {
                        refused.borrow_mut().get_or_insert(fault.clone());
                        return Err(fault);
                    }
                }
            }
            let kind = EventKind::ProcessStarted { pid, started, tag, role: ProcessRole::Check };
            // What the sink said goes back to the checker: a record that cannot be written means
            // the command is not started (first record) or is ended (second), and the log's
            // refusal stops the run as for any event.
            match self.sink.emit(Some(phase), attempt, kind) {
                Ok(_) => Ok(()),
                Err(fault) => {
                    refused.borrow_mut().get_or_insert(fault.clone());
                    Err(fault)
                }
            }
        };
        // Under `Baseline::Require` the result before the work decides whether the phase may run at all, so
        // there it is asked for as a check after the work is: a checker that confirms a fail somewhere else confirms this one too.
        let result = if attempt.is_none() && self.parts.policy.baseline != crate::Baseline::Require {
            self.parts.checker.run_before_work(check, &self.ws.path, self.cancel, &vars, &ask)
        } else {
            self.parts.checker.run_with(check, &self.ws.path, self.cancel, &vars, &ask)
        };
        match refused.into_inner() {
            Some(fault) => Err(fault),
            None => Ok(result),
        }
    }
}
