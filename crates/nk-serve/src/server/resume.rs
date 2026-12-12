//! Carrying a task on after a restart.
//!
//! Only while the config gives a [`crate::ResumeFn`]. The state file says where each task
//! stood when the loop was last stopped (or killed), and a task Nanika still lists as `working` is
//! picked up from there:
//!
//! - **planning, or waiting on "Run this plan?"**: the plan that was made and posted is kept
//!   in the state file, so it is neither made nor posted again; the open question is found
//!   again in the thread and waited on, or asked again if it was withdrawn. But only while the
//!   place is still the one it was made for: when a fresh look at where the task's code is gives
//!   another folder than the saved one, the saved plan is dropped, the thread says the place
//!   changed, and the task is planned again. A plan that is carried on keeps the commit it named
//!   as its start (written when the plan was shown), so a run approved after the restart that
//!   starts from another commit still gets the correction;
//! - **a run in progress**: **first Nanika is asked** whether a person pressed Stop while the loop
//!   was down (see `stop.rs`); then the run is resumed through the config's `resume`, with one line in
//!   the thread; phases that had passed are not run again. The very first state the loop sends
//!   for it ("carrying on with …") already says where the agent works (the folder, the repository
//!   and the branch), taken from what the loop kept of the run in its own state file, so Nanika never
//!   sees the agent working with no place and then, a moment later, with one. The resume is given
//!   a [`crate::HistoryFn`] that gives the task's Nanika link the run's whole log (the link is new in
//!   this process and has seen none of it), so the place the link sends to Nanika is whole and what the
//!   dead process never got confirmed is sent. A run whose log cannot be resumed
//!   (the mission it stored was altered by the cleaner, so it is not the exact mission) is closed
//!   with the reason in plain words;
//! - **a run a person stopped in Nanika** (the entry has a `stop` for this run, or Nanika names the run
//!   when it is asked): it is never carried on. The run's token is cancelled by name as soon as the
//!   resume has read the log (and only then, so that the name is given when the log does not have
//!   `CancelRequested { by }` yet and not when it does), the engine finishes the run as cancelled with
//!   no worker started, Nanika is told the stop was seen, and the task is closed with the line of the
//!   stop. A run whose log already ends is not run again either: its end is read from the log. A
//!   `stop` that is for another run id than the entry's run does not finish this one. **A stop that
//!   was found is never followed by work:** when Nanika names the run but the stop cannot be written
//!   into the state file (tried three times, a second apart), the run is not carried on in this start
//!   at all: the task is left as it is (working, not resumed, no watcher), with one note, and the next
//!   start asks again;
//! - **being answered as a question**: the answer is made again, since nothing was posted yet.
//!
//! A run that cannot be resumed is the only case closed as an error, with the plain reason.

use super::places::{Located, place_changed_text};
use super::motion::{After, What};
use super::stop::PreAsk;
use super::{Defer, RunParts, Server};
use crate::approval::{Approval, approvals_args, approvals_one_args, parse_approvals, parse_one};
use crate::nika::{Task, members_args, parse_members};
use crate::place::{self, WorkFollower};
use crate::state::{Carry, Entry, Stop};
use crate::text;
use crate::{HistoryFn, Size};
use nk_core::env::clean;
use nk_core::{Event, EventKind, FaultKind, Outcome, RunId, cleaned};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

/// What the check of a restarted plan came to.
enum Recheck {
    /// The place is the one the plan was made for: the plan goes on from its stage.
    Ready,
    /// Nanika could not say where the code is: not checked yet, tried again at the next turn.
    Deferred,
    /// The task was closed (no folder for its channel on this computer).
    Closed,
    /// The place changed: the plan was dropped and is made again.
    Replanned,
}

/// The size triage gave, read back from the state file.
pub(super) fn size_from_word(word: &str) -> Option<Size> {
    [Size::Small, Size::Normal, Size::Large].into_iter().find(|size| size.as_str() == word)
}

impl Server<'_> {
    /// Picks up a task Nanika lists as `working` from where the state file says it was.
    /// `Ok(None)` when there is nothing to carry on (the caller closes it as interrupted, as
    /// before), `Ok(Some(false))` when Nanika did not answer and it must be tried again at the
    /// next poll, `Ok(Some(true))` when it was dealt with.
    ///
    /// **Under a hold on managed work** (see `hold.rs`) every step this starts asks the gate first. A
    /// run that is paused waits for the hold to go and for a person, not for a restart: it is left to
    /// `poll_paused`. A run that would be resumed while managed work is held is not: it is reported as
    /// paused instead. A stop that was written down is never held back (it ends the run with no worker).
    /// A planning or answering task that the gate holds back stays as it is, marked `held`, and is
    /// taken up again at a later turn.
    pub(crate) fn carry_on(&self, task: &Task, entry: &Entry) -> Outcome<Option<bool>> {
        // A loop that drains carries no run on: it is left as it is for the next start.
        if self.draining() {
            return Ok(Some(false));
        }
        if entry.pause.as_ref().is_some_and(|pause| pause.paused) {
            return Ok(Some(true));
        }
        if let Some(run) = &entry.run {
            // A stop the entry keeps for another run is not this run's.
            let stop = entry.stop.as_ref().filter(|stop| stop.is_for(Some(run)));
            // The run was named in the entry and the engine was never called, or never got as far as its
            // log: the plan is approved and nothing of it ran, so it is started under the id it was given. A run
            // whose log exists is carried on, below. Neither starts a second run.
            if stop.is_none()
                && let Some(logged) = &self.config.run_logged
                && !logged(run)
                && let Some(carry) = &entry.carry
                && carry.approved
                && let Some(saved) = &carry.plan
            {
                return self.start_named(task, entry, carry, saved, run).map(Some);
            }
            // No place for it (every place is taken, or the Mac has no room beside the runs that go): a run carried on waits
            // for its turn (a stop is finished at once: it starts no worker).
            if stop.is_none() && self.cannot_start_now() {
                self.queue_run(&task.id);
                return Ok(Some(true));
            }
            let _step = if stop.is_some() {
                None
            } else {
                match self.gate(Some(run)) {
                    Some(step) => Some(step),
                    // Held: not carried on, and reported as paused. A read that failed is no hold: the
                    // task is looked at again at the next turn.
                    None if matches!(self.known(false), super::hold::Known::Hold(_)) => return self.pause_at_start(task, run).map(Some),
                    None => return Ok(Some(false)),
                }
            };
            self.clear_held(task, entry)?;
            // A run that waited for the hold (it was not restarted) says no line about a restart.
            return self.carry_run(task, run, entry.carry.as_ref(), stop, entry.held).map(Some);
        }
        let Some(carry) = &entry.carry else { return Ok(None) };
        if !carry.answering {
            // Planned, said, asked about or approved: it is found at its stage and goes on from there,
            // without waiting for anyone. The steps themselves are taken every turn (see `plans.rs`), each
            // behind the gate.
            return self.carry_planning(task, carry).map(Some);
        }
        let Some(_step) = self.gate(None) else {
            self.hold_here(task)?;
            return Ok(Some(true));
        };
        self.clear_held(task, entry)?;
        self.carry_answer(task, carry).map(Some)
    }

    /// A task whose entry names a run that has no log: the loop died after writing the run's id and before the
    /// engine made the log. Its plan is approved and nothing of it ran, so it is started now under that id (one
    /// run in motion at a time, and behind the gate, as any start). Nothing is planned or asked again.
    fn start_named(&self, task: &Task, entry: &Entry, carry: &Carry, saved: &crate::state::SavedPlan, run: &str) -> Outcome<bool> {
        if self.cannot_start_now() {
            self.queue_run(&task.id);
            return Ok(true);
        }
        let Some(_step) = self.gate(None) else {
            self.hold_here(task)?;
            return Ok(true);
        };
        self.clear_held(task, entry)?;
        // The place is checked again and the planned start is taken back, as for any restarted approved plan.
        match self.recheck_plan(task, carry)? {
            Recheck::Ready => {}
            // Not checked yet: tried again at the next turn.
            Recheck::Deferred => return Ok(false),
            Recheck::Closed => return Ok(true),
            // The plan is made again for the new place, and the name of a run that never began goes with the plan.
            Recheck::Replanned => {
                self.state.update(&task.id, |own| own.run = None)?;
                return Ok(true);
            }
        }
        self.note(&cleaned!("{} named run {run} but its log was never made; starting it under that id", task.id));
        let plan = super::plans::plan_of(saved);
        self.run_mission(task, &plan, carry.repo.as_deref(), Some(RunId::from(run)))?;
        Ok(true)
    }

    /// The task's next step is starting, so it no longer waits for the hold.
    pub(super) fn clear_held(&self, task: &Task, entry: &Entry) -> Outcome<()> {
        if entry.held {
            self.state.update(&task.id, |own| own.held = false)?;
        }
        Ok(())
    }

    /// A task found between its plan and its run (planned, said, asked about, approved) after a
    /// restart: nothing here waits for a person. Unless the place the plan was made for is not the place
    /// now (then the saved plan is dropped, its question taken back, the thread says so, and the task is
    /// planned again for the folder a fresh look gives), it is left at its stage: every turn looks for the
    /// answer of its question, asks nothing that was asked, says no plan that was said, and runs an
    /// approved plan when its turn comes. A request that named its own folder is not looked up again (the
    /// saved folder is the one it named). A saved plan that is carried on gets back the commit it named as
    /// its start.
    fn carry_planning(&self, task: &Task, carry: &Carry) -> Outcome<bool> {
        self.note(&cleaned!("carrying on with {} from its plan", task.id));
        Ok(!matches!(self.recheck_plan(task, carry)?, Recheck::Deferred))
    }

    /// What a restarted task's approved or waiting plan goes through before anything of it is looked at or run:
    /// the place is checked again, and the commit the plan named as its start is taken back (see
    /// [`Server::carry_planning`], which is this and the line it says). A named run that never began
    /// ([`Server::start_named`]) goes through the same.
    fn recheck_plan(&self, task: &Task, carry: &Carry) -> Outcome<Recheck> {
        let mut carry = carry.clone();
        if self.config.places && carry.plan.is_some() && !self.request_names_folder(task) {
            match self.locate(task) {
                Err(Defer) => {
                    // Not checked yet: the plan is neither looked at nor run until it is (see `unchecked`).
                    self.unchecked.lock().unwrap_or_else(PoisonError::into_inner).insert(task.id.clone());
                    return Ok(Recheck::Deferred);
                }
                Ok(Located::NoFolder(name)) => {
                    let say = place::no_folder_text(&name);
                    self.unchecked.lock().unwrap_or_else(PoisonError::into_inner).remove(&task.id);
                    self.close(task, "error", Some(&say), &say)?;
                    return Ok(Recheck::Closed);
                }
                Ok(Located::Folder(found)) if carry.repo.as_deref() == Some(found.as_path()) => {}
                Ok(Located::Nothing) if carry.repo.is_none() => {}
                Ok(fresh) => {
                    let now = match fresh {
                        Located::Folder(found) => Some(found),
                        Located::NoFolder(_) | Located::Nothing => None,
                    };
                    self.note(&cleaned!("{}: the folder is now {now:?}, not {:?}; planning again", task.id, carry.repo));
                    self.say(task, &place_changed_text(carry.repo.as_deref(), now.as_deref()));
                    // The question about the dropped plan is taken back: nobody is asked about a plan that
                    // is not going to run.
                    self.drop_plan_question(task, &carry)?;
                    let new = now.clone();
                    self.state.update(&task.id, |entry| {
                        let saved = entry.carry.get_or_insert_with(Carry::default);
                        saved.plan = None;
                        saved.plan_start = None;
                        saved.repo = new;
                    })?;
                    carry.plan = None;
                    carry.plan_start = None;
                    carry.repo = now;
                    self.unchecked.lock().unwrap_or_else(PoisonError::into_inner).remove(&task.id);
                    return Ok(Recheck::Replanned);
                }
            }
        }
        // The plan that is carried on still says where its run starts: the commit it named is
        // taken back, so the check that the run starts from it does not die with the old loop.
        if self.config.places
            && carry.plan.is_some()
            && let Some(commit) = carry.plan_start.as_deref()
        {
            self.restore_planned_start(task, commit);
        }
        // The check was made: from here the plan is looked at and, when approved, run.
        self.unchecked.lock().unwrap_or_else(PoisonError::into_inner).remove(&task.id);
        Ok(Recheck::Ready)
    }

    /// Answers the question again: nothing was posted before the stop.
    fn carry_answer(&self, task: &Task, carry: &Carry) -> Outcome<bool> {
        self.note(&cleaned!("carrying on with {}: answering again", task.id));
        let Some(members) = self.fetch(&members_args(), parse_members) else { return Ok(false) };
        let mut thread = None;
        self.answer_question(task, &carry.goal, carry.repo.as_deref(), &members, &mut thread)
    }

    /// Resumes the run the task had going, and closes the task when it ends. The first state the
    /// loop sends says where the agent works, from what the state file kept of the run (when the
    /// run had a workspace); the resume is given the means to teach the task's Nanika link what the
    /// run's log already holds, before the run goes on.
    ///
    /// A run the task's entry says a person stopped (`stop`, for this run), or that Nanika names when it
    /// is asked before the run is carried on, is not carried on: the thread is not told that it is,
    /// the resume is given a token that is cancelled by name as soon as the log has been read, and the
    /// task is closed with the line of the stop when the run has ended as cancelled. A stop that came
    /// with no names tells the link first that the run's end goes up as one batch.
    ///
    /// A stop that Nanika names but that cannot be written down leaves the task as it is: `Ok(true)`
    /// with nothing done (no resume, no watcher, no `stop-seen`), for the next start to ask again.
    ///
    /// `said` is true for a run that was paused under a hold: the thread was told already (or is not
    /// to be told "I was restarted"), so no line about a restart is said.
    pub(super) fn carry_run(&self, task: &Task, run: &str, carry: Option<&Carry>, stop: Option<&Stop>, said: bool) -> Outcome<bool> {
        let Some(resume) = self.config.resume.clone() else { return Ok(false) };
        // A person may have pressed Stop while the loop was down: ask before any work is done again.
        let found;
        let stop = match stop {
            Some(stop) => Some(stop),
            None => match self.ask_before_carrying_on(task, run) {
                PreAsk::CarryOn => None,
                PreAsk::Stopped(stop) => {
                    found = stop;
                    Some(&found)
                }
                PreAsk::Hold => return Ok(true),
            },
        };
        let repo = carry.and_then(|carry| carry.repo.clone());
        let work = carry.and_then(|carry| carry.work.clone());
        match stop {
            // The line "I was restarted and am carrying on" is for a restart. A run that was paused
            // for the hold has said its own ("Carrying on.", or nothing at all when it is stopped).
            None if said => {}
            None => self.say(task, &text::carrying_on_text(run, carry.and_then(|carry| carry.phase.as_deref()))),
            Some(_) => self.note(&cleaned!("{} was stopped from Nanika; finishing run {run} instead of carrying it on", task.id)),
        }
        let note = if stop.is_some() { cleaned!("ending run {run}: it was stopped from Nanika") } else { cleaned!("carrying on with {run}") };
        self.agent_placed("working", &note, Some(&task.id), work.as_ref());
        let Some(parts) = self.run_parts(task, true)? else { return Ok(true) };
        // A run at rest on a question that was answered asks it again when it is carried on and is handed the answer (kept in
        // the entry beside the pause, whoever carries the run on): the thread already says "Waiting for an answer" for it,
        // and does not say it a second time, nor who answered when the loop already said it.
        if let Some(given) = self.state.get(&task.id)?.and_then(|entry| entry.given).filter(|given| given.run == run) {
            parts.link.quiet_repeat(&given.title, given.said);
        }
        self.note(&cleaned!("carrying on with run {run} for {}", task.id));
        if let Some(stop) = stop
            && stop.by_username.is_none()
        {
            parts.link.run_unseen(&RunId::from(run));
        }
        // The run's token hangs under the loop's: Ctrl-C reaches it, and a person's stop reaches only it.
        let run_cancel = self.nika.cancel.child();
        let stop_name = stop.map(|stop| match stop.by_username.as_deref() {
            Some(name) => format!("@{name} in Nanika"),
            None => "someone in Nanika".to_string(),
        });
        // The gate again at the real start, as for a new run (a stop is never held back).
        if stop.is_none() && !self.gate_quiet(Some(run)) {
            parts.link.flush();
            if matches!(self.known(false), super::hold::Known::Hold(_)) {
                self.pause_at_start(task, run)?;
            } else {
                self.hold_here(task)?;
            }
            return Ok(true);
        }
        let learn: Arc<HistoryFn> = {
            let link = Arc::clone(&parts.link);
            let recorder = Arc::clone(&parts.recorder);
            let token = run_cancel.clone();
            Arc::new(move |events: &[Event]| {
                link.catch_up(events);
                // The loop's own follower learns where the agent works too, so that from here on
                // it keeps the state file up to date only when the place changes.
                *recorder.follower.lock().unwrap_or_else(PoisonError::into_inner) = WorkFollower::after(events);
                // The words the agent has for the run are taught the same history the link is taught.
                recorder.words.lock().unwrap_or_else(PoisonError::into_inner).catch_up(events);
                // A stopped run is cancelled as soon as its log has been read: by name when the log
                // does not say who asked yet, and plainly when it does (the engine writes the line once).
                if let Some(name) = &stop_name {
                    if events.iter().any(|event| matches!(event.kind, EventKind::CancelRequested { .. })) {
                        token.cancel();
                    } else {
                        token.cancel_by(name.clone());
                    }
                }
            })
        };
        // A stop starts no worker: the run is finished here and now, on the loop's thread, whatever else is in
        // motion. Any other run goes on beside the loop (`motion.rs`) and is finished on the first turn after it.
        if stop.is_some() {
            let resumed = resume(run, parts.reporter.clone(), parts.gate.clone(), learn, &run_cancel);
            self.after_resume(task, &parts, run, said, resumed, repo.as_deref())?;
            return Ok(true);
        }
        let what = What::Resume { run: run.to_string(), resume, learn };
        self.begin_run(task, parts, run_cancel, repo, After::Resumed { run: run.to_string(), said }, what)?;
        Ok(true)
    }

    /// What happens when a run that was carried on has ended: a run that cannot be carried on is ended in Nanika and
    /// its task closed with the reason; anything else is finished as any run is.
    pub(super) fn after_resume(&self, task: &Task, parts: &RunParts, run: &str, said: bool, resumed: Outcome<nk_core::RunSummary>, repo: Option<&std::path::Path>) -> Outcome<()> {
        match resumed {
            Err(fault) if fault.kind != FaultKind::Cancelled && !self.nika.cancel.is_cancelled() => {
                parts.link.flush();
                // A question the run rested on and that is still open is taken back by the closing below (`forget_entry`).
                let reason = self.nika.cli.redact(&fault.message);
                self.note(&cleaned!("run {run} of {} cannot be carried on: {reason}", task.id));
                // The run is ended in Nanika, as failed with the reason, in the same turn: nothing may say it
                // is running, and no stop stays listed for it.
                self.end_run_in_nika(run, &reason);
                self.log_run_end(&task.id, Some(run), &Err(fault.clone()), None);
                // "I was restarted" is said only when the loop was restarted.
                let said = if said { text::cannot_carry_on_text(run, &reason) } else { text::cannot_resume_text(run, &reason) };
                self.close(task, "error", Some(&said), &text::cannot_resume_result(run))?;
                Ok(())
            }
            other => self.finish_run(task, parts, other, repo),
        }
    }

    // ------------------------------------------------------------ looking a question up

    /// One question, by its id. `nika approvals --id` when this `nika` has it; otherwise the
    /// full listing, as before. The outer `None` means Nanika did not answer; the inner one that
    /// it answered and the question is not there.
    pub(super) fn look_up(&self, id: &str) -> Option<Option<Approval>> {
        if !self.no_approval_id.load(Ordering::Relaxed) {
            match self.nika.once(&approvals_one_args(id)).and_then(|out| parse_one(&out, id)) {
                Ok(found) => return Some(found),
                Err(fault) if fault.kind == FaultKind::Cancelled => return None,
                Err(_) => {}
            }
        }
        let listing = self.fetch(&approvals_args(), parse_approvals)?;
        if !self.no_approval_id.swap(true, Ordering::Relaxed) {
            self.note(&clean("this `nika` program does not answer `approvals --id`, so the full list of questions is read instead"));
        }
        Some(listing.into_iter().find(|question| question.id == id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_word_is_read_back() {
        assert_eq!(size_from_word("small"), Some(Size::Small));
        assert_eq!(size_from_word("large"), Some(Size::Large));
        assert_eq!(size_from_word("huge"), None);
    }
}
