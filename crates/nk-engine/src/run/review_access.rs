//! What the engine does with the workspace after a reviewer has run, before it reads the verdict.
//!
//! A review is judged on the work as it was committed. Under `ReviewAccess::ReadOnly` the
//! reviewer should change nothing, so any change at all is thrown away and costs it its verdict.
//! Under `ReviewAccess::MayRun` it may run the project's tests, which leave files behind, so only
//! a change to a file the repository tracks costs it its verdict; the rest is swept away.

use super::{Run, clear_verdict};
use nk_core::{FailReason, Level, PhaseSpec, WorkerExit};
use std::path::Path;

/// What to do with a reviewer's run once the workspace has been dealt with.
pub(super) enum Settled {
    /// The workspace is as committed. Look at the worker's exit and verdict as usual.
    Clean,
    /// The verdict is not used. Run the reviewer again, with this hint in its prompt.
    Retry(String),
    /// The review fails now.
    Fail(FailReason),
}

/// What a reviewer that was told to change nothing is told when it did.
const READ_ONLY_HINT: &str = "Your previous run changed files in the workspace. They were thrown away and your verdict \
                              was not used. A review must change no file: give your verdict again without changing \
                              anything. End your final message with the JSON verdict.";

/// What a reviewer that may run things is told when it left a tracked file changed.
const MAY_RUN_HINT: &str = "Your previous run left tracked files changed in the workspace. Everything was thrown away \
                            and your verdict was not used. You may run commands and make scratch files, but you must \
                            put back anything you edit (for example to see a test fail) before you finish, so that \
                            every tracked file is exactly as committed. git cannot write here (add, stash, restore, \
                            checkout -- <file>): put a file back with `git show HEAD:<file> > <file>`, or with \
                            `git diff HEAD -- <file> | git apply -R` (which also brings back an executable bit). \
                            Then give your verdict again. End your final message with the JSON verdict.";

impl Run<'_> {
    /// Deals with what a reviewer left in the workspace after attempt `attempt` of `phase`, which
    /// ended as `exit`.
    ///
    /// - A fault from the workspace fails the review (`Internal`): never carry on as if the tree
    ///   were known to be clean.
    /// - A reviewer that was cancelled gets its leftovers thrown away and nothing else; the
    ///   caller then sees the cancel.
    pub(super) fn settle_reviewer(
        &mut self,
        phase: &PhaseSpec,
        attempt: u32,
        exit: &WorkerExit,
        verdict_file: &Path,
    ) -> nk_core::Outcome<Settled> {
        if self.parts.policy.review_access == crate::ReviewAccess::MayRun {
            self.settle_may_run(phase, attempt, exit, verdict_file)
        } else {
            self.settle_read_only(phase, exit, verdict_file)
        }
    }

    /// A review changes nothing. Whatever the reviewer changed is thrown away, and then its
    /// verdict is not used.
    fn settle_read_only(&mut self, phase: &PhaseSpec, exit: &WorkerExit, verdict_file: &Path) -> nk_core::Outcome<Settled> {
        let changed = match self.parts.workspaces.discard_changes(&self.ws) {
            Ok(changed) => changed,
            Err(fault) => {
                let why = format!("could not throw away changes a reviewer may have made: {fault}");
                self.note(&phase.id, Level::Error, why.clone())?;
                return Ok(Settled::Fail(FailReason::Internal { detail: why }));
            }
        };
        if changed && *exit != WorkerExit::Cancelled {
            let message = "the reviewer changed files in the workspace; the changes were thrown away and its verdict is not used";
            self.note(&phase.id, Level::Warn, message.to_string())?;
            if let Err(why) = clear_verdict(verdict_file) {
                self.note(&phase.id, Level::Warn, why)?;
            }
            return Ok(Settled::Retry(READ_ONLY_HINT.to_string()));
        }
        Ok(Settled::Clean)
    }

    /// A reviewer that may run things must leave every tracked file as committed. The workspace
    /// is asked first. A tracked change throws everything away and drops the verdict; otherwise
    /// only what the run left behind is thrown away (with an `Info` note) and the verdict stands.
    fn settle_may_run(
        &mut self,
        phase: &PhaseSpec,
        attempt: u32,
        exit: &WorkerExit,
        verdict_file: &Path,
    ) -> nk_core::Outcome<Settled> {
        let tracked = match self.parts.workspaces.tracked_changed(&self.ws) {
            Ok(tracked) => tracked,
            Err(fault) => {
                let why = format!("could not tell whether the reviewer changed tracked files: {fault}");
                self.note(&phase.id, Level::Error, why.clone())?;
                return Ok(Settled::Fail(FailReason::Internal { detail: why }));
            }
        };
        let discarded = match self.parts.workspaces.discard_changes(&self.ws) {
            Ok(discarded) => discarded,
            Err(fault) => {
                let why = format!("could not throw away what the reviewer left behind: {fault}");
                self.note(&phase.id, Level::Error, why.clone())?;
                return Ok(Settled::Fail(FailReason::Internal { detail: why }));
            }
        };
        if *exit == WorkerExit::Cancelled {
            return Ok(Settled::Clean);
        }
        if tracked {
            let message = "the reviewer left tracked files changed in the workspace; everything was thrown away and its verdict is not used";
            self.note(&phase.id, Level::Warn, message.to_string())?;
            if let Err(why) = clear_verdict(verdict_file) {
                self.note(&phase.id, Level::Warn, why)?;
            }
            return Ok(Settled::Retry(MAY_RUN_HINT.to_string()));
        }
        if discarded {
            let message = "files the reviewer left behind were thrown away".to_string();
            self.emit(Some(&phase.id), Some(attempt), nk_core::EventKind::Note { level: Level::Info, message })?;
        }
        Ok(Settled::Clean)
    }
}
