//! Holding managed work.
//!
//! An owner or an admin turns the hold on in Nanika. From then on the server gives no agent a new task
//! and refuses an agent's start of one; what is left to the loop is the work its agent already has.
//! This module is the loop's side of the rule "Holding managed work" in `crew-proto`:
//!
//! - **Read and keep.** The hold is read at the top of every turn (the question the stop watcher asks:
//!   `nika run control --json`), by the watcher while a run goes on, and again before a step is
//!   started when the last read is older than `control_poll`. What is read is written into the state
//!   file (the number, on or off, who, when, the runs let carry on, and when it was read) before
//!   anything acts on it.
//! - **One gate** ([`Server::gate`]) stands in front of every step the loop starts: the sorting of a
//!   request, a plan, the question about a plan, a run, a resume, a direct answer, a delivery
//!   question, a delivery's settlement and its action. Held, and the step's run not among those let
//!   carry on: the step is not started and the task's entry stays as it is (`held`, looked at again
//!   each turn). A step in progress finishes and is recorded; a run let carry on is treated, for all
//!   its steps, as if there were no hold.
//! - **A read that fails** starts nothing until one succeeds, and says so where a person looks (the
//!   agent's state, `blocked`, "cannot read the hold from Nanika since 14:02 UTC: starting nothing") and
//!   in the log at most once a minute. This is not the stop watcher's rule, which carries on after
//!   three failures. During a step a failed read changes nothing. An answer with no `hold` in it is
//!   an older server or `nika` program: not a failed read, the loop then has no gate of its own (the
//!   server still holds new tasks back), says so once, and `nk serve check` says it every time.
//! - **A run under a hold** gets `rest()` on its token; if it is let carry on, or the hold is
//!   released, while its step still runs, `wake()`. A run that ended because it rested is kept as
//!   paused in its entry, Nanika is told (`nika run pause`) and its thread gets one line.
//! - **Release.** Each paused run asks in its thread "Carry on or drop it?" (`carry on`, `drop it`),
//!   written into the entry before it is asked, never blocking the loop, found again after a restart
//!   and taken back when the run is settled another way. `carry on`, or the run appearing in
//!   `carry_on`: Nanika is told (`nika run resume`), the thread says "Carrying on." and the run is
//!   resumed when the gate allows. `drop it` ends the run as cancelled by that person. A stop for a
//!   paused run is seen every turn, before the gate, and ends it without a worker.
//! - **Say what it has** (`nika hold seen`): the number, this runner's name (made once, kept in the
//!   state file), this computer's name and how many steps are in progress; after the state file is
//!   written, whenever the count changes, and tried again each turn until it goes through.
//!
//! All of it is off unless the loop checks Nanika for stops (`control_poll` not zero) and carries tasks
//! across restarts (a [`crate::ResumeFn`]): a paused run cannot be carried on without one.

use super::stop::PreAsk;
use super::{IDLE_NOTE, Server, names};
use crate::approval::{approvals_args, ask_args, parse_asked, parse_listed, withdraw_args};
use crate::nika::{Task, members_args, parse_members, send_args_with_id};
use crate::state::{Entry, HoldRecord, Pause, PauseQuestion, Stop};
use crate::text::MESSAGE_MAX;
use nk_core::env::clean;
use nk_core::{CancelToken, Fault, Outcome, RunId, cleaned, now_ms};
use nk_nika::{AgentControl, ControlError, HoldError, StopAsked};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// The question put to a person for each paused run once the hold is released.
pub(crate) const CARRY_TITLE: &str = "Carry on or drop it?";
/// The answer that lets the run go on.
pub(crate) const CARRY_ON: &str = "carry on";
/// The answer that ends the run as cancelled by whoever said it.
pub(crate) const DROP_IT: &str = "drop it";

/// What the loop remembers about the hold, in memory (the state file keeps what was read).
#[derive(Default)]
pub(crate) struct HoldState {
    inner: Mutex<Inner>,
    /// Steps of this agent's work in progress now, as `nika hold seen` says them.
    active: AtomicU32,
    /// One caller of `say_hold` at a time: held across the read of the count, the `nika hold seen` call and the
    /// write of what Nanika was told, so that a slow call of one thread can never land after (and over) a newer
    /// call of another.
    sending: Mutex<()>,
    /// The watcher read a hold and set its token; telling Nanika (`nika hold seen`) is left to another
    /// thread, so that it can never delay a stop.
    pub(crate) report_due: std::sync::atomic::AtomicBool,
    // (The request "the number moved on: read at once" is NOT kept here: with several runs it is one for each run's
    // watcher, made by `watching` and passed to its watcher and report thread, so that a request is never taken by another
    // run's watcher.)
}

#[derive(Default)]
struct Inner {
    view: View,
    /// When `view` was made.
    read_at: Option<Instant>,
    /// Since when (milliseconds) the reads fail, while they do.
    failing: Option<u64>,
    /// When each kind of line was last put in the log, so that none is put there more than once a minute.
    noted: HashMap<&'static str, Instant>,
    /// When the agent's state was last set to `blocked` for a read that fails.
    blocked_said: Option<Instant>,
    /// Said once that an answer had no `hold`.
    older_said: bool,
    /// What `nika hold seen` last said and Nanika took: the number and the count of steps.
    told: Option<(u64, u32)>,
    /// A `nika hold seen` answered "not available": not tried again.
    no_seen: bool,
    /// The stops of the last read, for the paused runs.
    stops: Vec<StopAsked>,
    /// The number moved on while it was being told: read again before the next step.
    reread: bool,
}

#[derive(Clone, Default)]
enum View {
    #[default]
    Unread,
    /// The answer had no `hold`: the server or the `nika` program is older than the hold.
    Older,
    Failed,
    Known(HoldRecord),
}

/// What the loop knows of the hold right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Known {
    Hold(HoldRecord),
    /// No gate of its own: the loop is not set up for it, or the server or `nika` is older.
    NoHold,
    /// The last read failed: no step is started.
    Unreadable,
}

/// A step in progress, counted for `nika hold seen`. Made by [`Server::gate`]; the count falls, and
/// Nanika is told, when it goes.
pub(crate) struct StepGuard<'s, 'a>(&'s Server<'a>);

impl Drop for StepGuard<'_, '_> {
    fn drop(&mut self) {
        self.0.hold.active.fetch_sub(1, Ordering::SeqCst);
        self.0.say_hold();
    }
}

/// How long a line of the same kind is kept out of the log after one was put there.
const NOTE_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The clock time of a moment, `14:02 UTC`.
pub(crate) fn clock(ms: u64) -> String {
    let day = (ms / 1000) % 86_400;
    format!("{:02}:{:02} UTC", day / 3600, (day % 3600) / 60)
}

/// The line the thread gets when a run is paused.
pub(crate) fn paused_line(by: Option<&str>) -> nk_core::env::Clean {
    match by {
        Some(name) => cleaned!("Paused: managed work is held by @{name}. Nothing of this run is running."),
        None => cleaned!("Paused: managed work is held. Nothing of this run is running."),
    }
}

/// The words on the agent while the hold cannot be read.
pub(crate) fn unreadable_words(since: u64) -> nk_core::env::Clean {
    cleaned!("cannot read the hold from Nanika since {}: starting nothing", clock(since))
}

/// What the release question says under its title.
fn release_detail(run: &str) -> nk_core::env::Clean {
    cleaned!("Managed work is no longer held. Run {run} was paused: nothing of it is running. Answer `{CARRY_ON}` to run it again, or `{DROP_IT}` to end it as cancelled (its finished work stays on its branch).")
}

/// Where a stop for a paused run came from.
enum StopFrom {
    /// Written into the task's entry already (the loop died after writing it).
    Written(Stop),
    /// Nanika lists it and it is not written yet.
    Listed(StopAsked),
}

impl<'a> Server<'a> {
    /// Whether the loop has a gate of its own: it asks Nanika for stops and it carries tasks over a
    /// restart, and Nanika did not say it has no `run control`.
    pub(super) fn hold_duty(&self) -> bool {
        !self.config.control_poll.is_zero() && self.config.resume.is_some() && !self.stop.control_unavailable()
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.hold.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A line for the log, at most once a minute for the same `key`.
    pub(super) fn note_limited(&self, key: &'static str, line: &nk_core::env::Clean) {
        {
            let mut inner = self.inner();
            if inner.noted.get(key).is_some_and(|at| at.elapsed() < NOTE_EVERY) {
                return;
            }
            inner.noted.insert(key, Instant::now());
        }
        self.note(line);
    }

    // ------------------------------------------------------------------ read and keep

    /// What the loop knows of the hold. A read is made when `force` is set (the top of a turn), when
    /// the number moved on while it was being told, or when the last one is older than the control
    /// period. A read that fails is not made again before the control period has gone.
    pub(super) fn known(&self, force: bool) -> Known {
        if !self.hold_duty() {
            return Known::NoHold;
        }
        {
            let inner = self.inner();
            let fresh = inner.read_at.is_some_and(|at| at.elapsed() < self.config.control_poll);
            if !force && !inner.reread && fresh {
                return match &inner.view {
                    View::Known(record) => Known::Hold(record.clone()),
                    View::Older => Known::NoHold,
                    View::Failed | View::Unread => Known::Unreadable,
                };
            }
        }
        match self.nika.cli.control() {
            Ok(control) => self.take(control),
            Err(ControlError::NotAvailable(_)) => {
                self.note_no_control();
                Known::NoHold
            }
            Err(ControlError::Failed(fault)) => self.read_failed(&fault),
        }
    }

    /// [`Server::take_quiet`], and then tells Nanika what this runner has (which can take a few seconds).
    fn take(&self, control: AgentControl) -> Known {
        let known = self.take_quiet(control);
        self.say_hold();
        known
    }

    /// Takes what Nanika said: writes the hold into the state file first, then lets the rest of the loop
    /// see it. An answer with no `hold` is an older server or `nika`. Tells Nanika nothing.
    fn take_quiet(&self, control: AgentControl) -> Known {
        let AgentControl { stops, hold } = control;
        let Some(hold) = hold else {
            let first = {
                let mut inner = self.inner();
                inner.view = View::Older;
                inner.read_at = Some(Instant::now());
                inner.failing = None;
                inner.reread = false;
                inner.stops = stops;
                !std::mem::replace(&mut inner.older_said, true)
            };
            if first {
                self.note(&cleaned!("Nanika's answer has no hold in it, so the server or the nika program is older than the hold: this loop has no gate of its own (the server still holds new tasks back)"));
            }
            self.recovered();
            return Known::NoHold;
        };
        // An answer whose number is lower than the one already held is an older one (two reads overlapped): it
        // is dropped, in memory and in the state file, and what is held stands.
        {
            let inner = self.inner();
            if let View::Known(held) = &inner.view
                && hold.seq < held.seq
            {
                return Known::Hold(held.clone());
            }
        }
        let record = HoldRecord {
            seq: hold.seq,
            on: hold.on,
            by: hold.username().map(str::to_string),
            at: hold.at,
            carry_on: hold.carry_on.clone(),
            read_at: now_ms(),
        };
        // Written before anything acts on it (and, for a release, with the time the delivery questions waited
        // under the hold, in the same write): a hold that cannot be written down is not acted on.
        if let Err(fault) = self.state.record_hold(&record, now_ms()) {
            self.note_limited("hold-write", &cleaned!("could not write the hold Nanika gave down, so nothing is started on it: {}", self.nika.cli.redact(&fault.message)));
            let mut inner = self.inner();
            inner.view = View::Failed;
            inner.read_at = Some(Instant::now());
            return Known::Unreadable;
        }
        {
            let mut inner = self.inner();
            inner.view = View::Known(record.clone());
            inner.read_at = Some(Instant::now());
            inner.failing = None;
            inner.reread = false;
            inner.stops = stops;
        }
        self.recovered();
        Known::Hold(record)
    }

    /// A read that failed: nothing is started until one succeeds, and the agent's state says so.
    fn read_failed(&self, fault: &Fault) -> Known {
        let since = {
            let mut inner = self.inner();
            inner.view = View::Failed;
            inner.read_at = Some(Instant::now());
            *inner.failing.get_or_insert_with(now_ms)
        };
        self.note_limited("hold-read", &cleaned!("could not read the hold from Nanika, so no step is started: {}", self.nika.cli.redact(&fault.message)));
        // During a step a failed read changes nothing: the agent's state is its step's.
        if self.hold.active.load(Ordering::SeqCst) == 0 {
            let due = {
                let mut inner = self.inner();
                let due = inner.blocked_said.is_none_or(|at| at.elapsed() >= NOTE_EVERY);
                if due {
                    inner.blocked_said = Some(Instant::now());
                }
                due
            };
            if due {
                self.agent("blocked", &unreadable_words(since), None);
            }
        }
        Known::Unreadable
    }

    /// A read worked again after some failed: the agent is not `blocked` any more.
    fn recovered(&self) {
        let said = self.inner().blocked_said.take().is_some();
        if said && self.hold.active.load(Ordering::SeqCst) == 0 {
            self.agent("idle", &clean(IDLE_NOTE), None);
        }
    }

    /// The number of the last change of the hold the loop knows, 0 when it knows none.
    pub(super) fn hold_seq(&self) -> u64 {
        match &self.inner().view {
            View::Known(record) => record.seq,
            _ => self.state.meta().ok().and_then(|meta| meta.hold).map_or(0, |record| record.seq),
        }
    }

    // ------------------------------------------------------------------ the gate

    /// Whether the next step may start. `run` is the run the step belongs to, when it has one: a run
    /// someone let carry on is treated as if there were no hold. A read that fails, or has not been
    /// made, allows nothing.
    pub(super) fn allows(&self, run: Option<&str>) -> bool {
        match self.known(false) {
            Known::NoHold => true,
            Known::Unreadable => false,
            Known::Hold(hold) => !hold.on || run.is_some_and(|run| hold.carry_on.iter().any(|let_through| let_through == run)),
        }
    }

    /// The gate in front of a step that is not inside another one: `None` when the step must wait. The
    /// step is counted as in progress until the guard goes.
    pub(super) fn gate<'s>(&'s self, run: Option<&str>) -> Option<StepGuard<'s, 'a>> {
        // Telling Nanika that a step is in progress can find the number moved on (a `conflict`): then the
        // permission was given on a stale number, so the hold is read again and the gate decides on that.
        for _ in 0..3 {
            if !self.allows(run) {
                return None;
            }
            self.hold.active.fetch_add(1, Ordering::SeqCst);
            self.say_hold();
            if self.inner().reread {
                self.hold.active.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            return Some(StepGuard(self));
        }
        None
    }


    /// A step that goes on beside the loop (a run in motion) is counted as in progress, and Nanika is told, until
    /// [`Server::step_end`]. The gate was asked by the caller.
    pub(crate) fn step_begin(&self) {
        self.hold.active.fetch_add(1, Ordering::SeqCst);
        self.say_hold();
    }

    /// The step counted by [`Server::step_begin`] is over.
    pub(super) fn step_end(&self) {
        self.hold.active.fetch_sub(1, Ordering::SeqCst);
        self.say_hold();
    }

    /// The gate in front of a step that is inside a counted one.
    pub(super) fn gate_quiet(&self, run: Option<&str>) -> bool {
        self.allows(run)
    }

    /// The task's next step waits for the hold to be released: its entry says so, and each turn looks
    /// again. Nothing else about the entry changes.
    pub(super) fn hold_here(&self, task: &Task) -> Outcome<()> {
        let first = self.state.get(&task.id)?.is_some_and(|entry| !entry.held);
        self.state.update(&task.id, |entry| entry.held = true)?;
        if first {
            // Said as it is: a hold that is known to be on, or a hold that cannot be read (which is not the
            // same thing, and starts nothing either).
            match self.known(false) {
                Known::Hold(record) if record.on => self.note(&cleaned!("{} waits: managed work is held, so its next step is not started", task.id)),
                _ => self.note(&cleaned!("{} waits: the hold cannot be read, so its next step is not started", task.id)),
            }
        }
        Ok(())
    }

    /// The tasks whose next step waited for the hold: each is carried on again, which asks the gate.
    pub(super) fn take_up_held(&self, listing: &[Task]) -> Outcome<bool> {
        if !self.hold_duty() {
            return Ok(false);
        }
        let mut handled = false;
        for (id, entry) in self.state.all()? {
            if !entry.held || entry.delivery.is_some() || entry.pause.as_ref().is_some_and(|pause| pause.paused) {
                continue;
            }
            // A task between its plan and its run is taken up every turn by `poll_plans` and
            // `run_next_approved`, each behind the gate; it is not carried on from here.
            if entry.run.is_none() && entry.carry.as_ref().is_some_and(|carry| !carry.answering) {
                continue;
            }
            let Some(task) = listing.iter().find(|task| task.id == id && task.state == "working") else { continue };
            // A task with a run in motion is touched by nobody else.
            if self.is_in_motion(&id) {
                continue;
            }
            handled |= self.carry_on(task, &entry)? == Some(true) && self.state.get(&id)?.is_none_or(|now| !now.held);
        }
        Ok(handled)
    }

    // ------------------------------------------------------------------ saying what it has

    /// This runner's own name, made once and kept in the state file.
    fn runner_name(&self) -> Option<String> {
        if let Some(name) = self.state.meta().ok().and_then(|meta| meta.runner) {
            return Some(name);
        }
        use std::hash::{BuildHasher, Hasher};
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(u128::from(now_ms()));
        hasher.write_u32(std::process::id());
        let name = format!("nk-{:016x}", hasher.finish());
        let kept = name.clone();
        self.state.update_meta(|meta| meta.runner = meta.runner.take().or(Some(kept))).ok()?;
        self.state.meta().ok().and_then(|meta| meta.runner)
    }

    /// Tells Nanika which number this runner holds and how many steps are in progress (`nika hold seen`),
    /// when that is not what Nanika was last told. Tried again at the next turn until it goes through; a
    /// `conflict` means the number moved on, so the hold is read again first.
    pub(super) fn say_hold(&self) {
        let sending = self.hold.sending.lock().unwrap_or_else(PoisonError::into_inner);
        self.send_hold(&sending);
    }

    /// [`Server::say_hold`] for the report thread, which must never wait for another thread's `nika hold seen` call
    /// (the end of a run waits for this thread): when another caller is sending, nothing is done and false is given,
    /// and the report is tried again at the next tick.
    fn try_say_hold(&self) -> bool {
        let sending = match self.hold.sending.try_lock() {
            Ok(sending) => sending,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        self.send_hold(&sending);
        true
    }

    /// Tells Nanika the count, with the sending lock held by the caller. The count is read under the lock, so it is
    /// the current one.
    fn send_hold(&self, _sending: &std::sync::MutexGuard<'_, ()>) {
        if !self.hold_duty() {
            return;
        }
        let want = {
            let inner = self.inner();
            let View::Known(record) = &inner.view else { return };
            let want = (record.seq, self.hold.active.load(Ordering::SeqCst));
            if inner.no_seen || inner.told == Some(want) {
                return;
            }
            want
        };
        let Some(runner) = self.runner_name() else { return };
        match self.nika.cli.hold_seen(want.0, &runner, self.config.machine.as_deref(), want.1) {
            Ok(()) => self.inner().told = Some(want),
            Err(HoldError::Conflict(_)) => {
                let mut inner = self.inner();
                inner.told = None;
                inner.reread = true;
            }
            Err(HoldError::NotAvailable(_)) => {
                self.inner().no_seen = true;
                self.note(&cleaned!("this nika has no \"hold seen\", so it is not told which hold this runner has"));
            }
            Err(error) => {
                self.inner().told = None;
                self.note_limited("hold-seen", &cleaned!("could not tell Nanika which hold this runner has: {}", self.nika.cli.redact(&error.to_string())));
            }
        }
    }

    // ------------------------------------------------------------------ the top of a turn

    /// The first thing of every turn: read the hold (and the stops, which come with it).
    pub(crate) fn read_hold_for_turn(&self) {
        if self.hold_duty() {
            let _ = self.known(true);
        }
    }

    // ------------------------------------------------------------------ a run under a hold

    /// While a run goes on: what the watcher's question said about the hold. Written into the state
    /// file first; then the run is asked to rest (held, and not let carry on) or woken (released, or let
    /// carry on). A step in progress is not ended by either.
    ///
    /// The token is set as soon as the hold is written; telling Nanika comes after, on another thread
    /// ([`Server::report_loop`]), and never delays a stop. A hold that was read and could not be written
    /// down is treated as a read that failed: the run rests (see [`Server::watch_unreadable`]).
    pub(super) fn watch_hold(&self, control: &AgentControl, run: Option<&str>, run_cancel: &CancelToken) {
        if !self.hold_duty() {
            return;
        }
        if control.hold.is_none() {
            // An older answer: the first note, and no gate of its own.
            let first = !std::mem::replace(&mut self.inner().older_said, true);
            if first {
                self.note(&cleaned!("Nanika's answer has no hold in it, so the server or the nika program is older than the hold: this loop has no gate of its own"));
            }
            run_cancel.wake();
            return;
        }
        let Known::Hold(hold) = self.take_quiet(control.clone()) else {
            run_cancel.rest();
            return;
        };
        let let_through = run.is_some_and(|run| hold.carry_on.iter().any(|carry| carry == run));
        if hold.on && !let_through {
            run_cancel.rest();
        } else {
            // The gate of a run that asks a person does not touch the token (the engine takes its "cancelled" as the rest while
            // the token is not cancelled), so this wake can never undo a rest on a question.
            run_cancel.wake();
        }
        self.hold.report_due.store(true, Ordering::SeqCst);
    }


    /// For a test: pretends Nanika said the hold's number moved on while it was being told (what makes a report thread ask for a read).
    #[cfg(test)]
    pub(crate) fn pretend_the_number_moved_on(&self) {
        self.inner().reread = true;
    }

    /// The runs the last reading of the hold lets carry on while it is on (no read is made: for the line of what waits for a place).
    pub(super) fn carry_on_listed(&self) -> Vec<String> {
        match &self.inner().view {
            View::Known(record) if record.on => record.carry_on.clone(),
            _ => Vec::new(),
        }
    }

    /// The watcher's read failed while a run goes on: the gate now sees an unreadable hold, and the run is
    /// asked to rest at its next boundary (the step in progress finishes). It is not "paused by the hold":
    /// it waits, and is taken up by itself when a read works and no hold is on.
    pub(super) fn watch_unreadable(&self, run_cancel: &CancelToken) {
        if !self.hold_duty() {
            return;
        }
        {
            let mut inner = self.inner();
            inner.view = View::Failed;
            inner.read_at = Some(Instant::now());
            inner.failing.get_or_insert_with(now_ms);
        }
        run_cancel.rest();
    }

    /// Runs beside the watcher while a run goes on: tells Nanika what this runner has when the watcher read a
    /// hold, so that a slow or failing `nika hold seen` never delays the watcher's next question about a
    /// stop. When Nanika answers that the number moved on, the hold is read again here and the token is set
    /// on what that says before anything else is done.
    ///
    /// `read_now` is the request to this run's watcher (one for each `watching` call): set here when the number moved on.
    pub(crate) fn report_loop(&self, run_cancel: &CancelToken, done: &std::sync::atomic::AtomicBool, read_now: &std::sync::atomic::AtomicBool) {
        while !done.load(Ordering::SeqCst) {
            if self.hold.report_due.swap(false, Ordering::SeqCst) {
                // Another thread is in a `nika hold seen` call: this one does not wait for it (the end of a run
                // waits for this thread). The report stays due and is tried again on the next tick.
                if !self.try_say_hold() {
                    self.hold.report_due.store(true, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }
                // The number moved on: this thread only asks the run to rest and asks the watcher to read at
                // once. Only the watcher sets the token on what it read (never wakes it from here).
                if self.inner().reread {
                    run_cancel.rest();
                    read_now.store(true, Ordering::SeqCst);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    // ------------------------------------------------------------------ a run that rested

    /// Marks the task's run paused: written into the entry first, then Nanika is told and the thread gets
    /// its one line. Each part that does not go through is tried again at the next turn.
    pub(super) fn begin_pause(&self, task: &Task, run: &str) -> Outcome<()> {
        let seq = self.hold_seq();
        let by = match &self.inner().view {
            View::Known(record) => record.by.clone(),
            _ => self.state.meta().ok().and_then(|meta| meta.hold).and_then(|record| record.by),
        };
        self.state.update(&task.id, |entry| {
            entry.held = false;
            let changes = entry.pause.as_ref().filter(|pause| pause.run == run).map_or(0, |pause| pause.changes);
            entry.pause = Some(Pause { run: run.to_string(), paused: true, seq, by, changes: changes + 1, ..Pause::default() });
        })?;
        self.note(&cleaned!("{}: run {run} is paused: managed work is held", task.id));
        if let Some(pause) = self.state.get(&task.id)?.and_then(|entry| entry.pause) {
            self.report_pending(task, &pause)?;
        }
        Ok(())
    }

    /// Tells Nanika and the thread what this run's last transition was (paused, or going on again), for what
    /// was not told yet. The count was written before the call: a call whose answer was not read is sent
    /// again with the same number and never gives it to another report. A line in the thread goes with an
    /// identity made from the run and the count, and is owed until it went through.
    fn report_pending(&self, task: &Task, pause: &Pause) -> Outcome<()> {
        if !pause.reported {
            let call = if pause.resuming { self.nika.cli.run_resume(&pause.run, self.hold_seq(), pause.changes) } else { self.nika.cli.run_pause(&pause.run, pause.seq, pause.changes) };
            let done = match call {
                Ok(()) => true,
                // Nanika says the run is not there to pause or to resume (not running, or not paused there):
                // nothing is left to tell it. A nika that does not know the command never paused it.
                // Nanika answers a conflict to a resume only when the run is not running there any more: it is over.
                Err(HoldError::Conflict(_)) if pause.resuming => {
                    self.note(&cleaned!("Nanika says {} is not running, so it is not resumed", pause.run));
                    self.state.update(&task.id, |entry| {
                        if let Some(own) = entry.pause.as_mut() {
                            own.over = true;
                        }
                    })?;
                    return Ok(());
                }
                Err(HoldError::Conflict(_) | HoldError::NotAvailable(_)) => {
                    self.note(&cleaned!("Nanika has nothing to {} for {}", if pause.resuming { "resume" } else { "pause" }, pause.run));
                    true
                }
                Err(error) => {
                    self.note_limited("pause-report", &cleaned!("Nanika did not take the report about {}: {}", pause.run, self.nika.cli.redact(&error.to_string())));
                    false
                }
            };
            if !done {
                return Ok(());
            }
            self.state.update(&task.id, |entry| {
                if let Some(own) = entry.pause.as_mut() {
                    own.reported = true;
                }
            })?;
        }
        if !pause.said {
            let (line, id) = if pause.resuming {
                (cleaned!("Carrying on."), format!("hold-resume-{}-{}", pause.run, pause.changes))
            } else {
                (paused_line(pause.by.as_deref()), format!("hold-pause-{}-{}", pause.run, pause.changes))
            };
            if self.send_command(&send_args_with_id(&task.channel_id, &line.clip(MESSAGE_MAX), &task.thread_root, &id)).is_ok() {
                self.state.update(&task.id, |entry| {
                    if let Some(own) = entry.pause.as_mut() {
                        own.said = true;
                    }
                })?;
            }
        }
        Ok(())
    }

    /// A restart under a hold: the run is not carried on, and it is reported as paused.
    pub(super) fn pause_at_start(&self, task: &Task, run: &str) -> Outcome<bool> {
        self.begin_pause(task, run)?;
        Ok(true)
    }

    // ------------------------------------------------------------------ paused runs, each turn

    /// Looks at every paused run: tells what was not told, sees a stop first, then (when the gate
    /// allows) asks "Carry on or drop it?" once the hold is released and carries a run on when it was
    /// answered, or when someone let it carry on. True when something was done.
    ///
    /// With `stops_only` it looks only at stops, which is what runs before anything is recovered at start:
    /// a recovery that waits on a person must not keep a stop waiting.
    pub(super) fn poll_paused(&self, listing: &[Task], stops_only: bool) -> Outcome<Vec<String>> {
        if !self.hold_duty() {
            return Ok(Vec::new());
        }
        let mut handled: Vec<String> = Vec::new();
        for (id, entry) in self.state.all()? {
            let Some(pause) = entry.pause.clone().filter(|pause| pause.paused) else { continue };
            // A task that is being closed is not carried on or finished again: its closing is retried by `finish_closings`.
            if entry.closing.is_some() {
                continue;
            }
            if self.is_in_motion(&id) {
                continue;
            }
            let Some(task) = listing.iter().find(|task| task.id == id) else {
                self.note(&cleaned!("{id} was closed while its run was paused; forgetting it"));
                self.take_back_question(&pause);
                // The entry goes through the one place that takes back a question its run rested on.
                self.forget_entry(&id, None)?;
                continue;
            };
            // A stop comes first, before the gate and before anything else is told or asked.
            if let Some(stop) = self.stop_for(&pause.run, &entry) {
                if self.finish_paused_stop(task, &entry, &pause, stop)? {
                    handled.push(task.id.clone());
                }
                continue;
            }
            if stops_only {
                continue;
            }
            // A run at rest on a question it asked is not paused for the hold: the hold does not touch it (its question,
            // its answer and its carry-on are `poll_rests`'s). Only its stop was looked at above.
            if pause.asked.is_some() {
                continue;
            }
            // A resume that was reserved and then met a hold again goes back to paused, under a new count and
            // the current number, so Nanika and the thread are told it is paused again.
            let mut pause = pause;
            if pause.resuming && matches!(self.known(false), Known::Hold(hold) if hold.on && !hold.carry_on.contains(&pause.run)) {
                let seq = self.hold_seq();
                self.state.update(&task.id, |own| {
                    if let Some(own) = own.pause.as_mut() {
                        own.changes += 1;
                        own.seq = seq;
                        own.resuming = false;
                        own.reported = false;
                        own.said = false;
                    }
                })?;
                let Some(again) = self.state.get(&task.id)?.and_then(|entry| entry.pause) else { continue };
                pause = again;
            }
            // A pause is finished before anything else is done about its run: until the report was taken and
            // its line went through, nothing but a stop (looked at above) is done for it.
            if !pause.resuming {
                self.report_pending(task, &pause)?;
                let Some(now) = self.state.get(&task.id)?.and_then(|entry| entry.pause) else { continue };
                if !(now.reported && now.said) {
                    continue;
                }
            }
            let (on, let_through) = match self.known(false) {
                Known::Unreadable => continue,
                Known::NoHold => (false, false),
                Known::Hold(hold) => (hold.on, hold.carry_on.contains(&pause.run)),
            };
            // One run in motion at a time: a paused run that may go on waits for it, as it is (nothing is taken
            // back or told again each turn); a person's answer that was given is kept in its entry.
            if (let_through || (!on && pause.carry_on)) && self.cannot_start_now_for(&task.id) {
                continue;
            }
            if let_through {
                // Someone let it carry on from its card: the question is taken back.
                self.take_back_question(&pause);
                if self.resume_paused(task, &entry)? {
                    handled.push(task.id.clone());
                }
            } else if on {
                // Still held: it stays paused, with whatever was answered written down.
            } else if pause.carry_on {
                if self.resume_paused(task, &entry)? {
                    handled.push(task.id.clone());
                }
            } else {
                if self.release_question(task, &entry, &pause)? {
                    handled.push(task.id.clone());
                }
            }
        }
        Ok(handled)
    }

    /// The stop for a paused run, written already or listed by Nanika at the top of this turn.
    fn stop_for(&self, run: &str, entry: &Entry) -> Option<StopFrom> {
        if let Some(stop) = entry.stop.clone().filter(|stop| stop.is_for(Some(run))) {
            return Some(StopFrom::Written(stop));
        }
        self.inner().stops.iter().find(|stop| stop.run_id == run).cloned().map(StopFrom::Listed)
    }

    /// A stop for a run that waits its turn (carried on at a start while another run was in motion): written down if
    /// Nanika listed it, and the run finished as a stop finishes a paused one, with no worker, whatever else is in
    /// motion. True when one was finished.
    pub(super) fn finish_queued_stop(&self, task: &Task, entry: &Entry) -> Outcome<bool> {
        let Some(run) = entry.run.as_deref() else { return Ok(false) };
        let Some(from) = self.stop_for(run, entry) else { return Ok(false) };
        let stop = match from {
            StopFrom::Written(stop) => stop,
            StopFrom::Listed(asked) => match self.write_found_stop(task, super::stop::record_of(&asked)) {
                PreAsk::Stopped(stop) => stop,
                PreAsk::Hold | PreAsk::CarryOn => return Ok(false),
            },
        };
        self.carry_run(task, run, entry.carry.as_ref(), Some(&stop), true)?;
        Ok(true)
    }

    /// Ends a paused run a person stopped, without a worker: the resume is given a token that is
    /// already cancelled, which finishes the run as cancelled and closes the task with the words a stop
    /// has today. A stop that cannot be written down leaves everything as it is for the next turn.
    fn finish_paused_stop(&self, task: &Task, entry: &Entry, pause: &Pause, from: StopFrom) -> Outcome<bool> {
        let stop = match from {
            StopFrom::Written(stop) => stop,
            StopFrom::Listed(asked) => match self.write_found_stop(task, super::stop::record_of(&asked)) {
                PreAsk::Stopped(stop) => stop,
                PreAsk::Hold | PreAsk::CarryOn => return Ok(false),
            },
        };
        self.take_back_question(pause);
        // The question a run at rest on a question asked is taken back too (found in the thread when its id was never written).
        self.take_back_rest(&task.id, Some(task));
        self.carry_run(task, &pause.run, entry.carry.as_ref(), Some(&stop), true)?;
        Ok(true)
    }

    /// Ends the run in Nanika as failed with the reason (best effort: a Nanika that cannot be reached is noted).
    pub(super) fn end_run_in_nika(&self, run: &str, reason: &str) {
        match self.nika.cli.end_run(&RunId::from(run), reason) {
            Ok(_) => {}
            Err(fault) => self.note(&cleaned!("could not end {run} in Nanika: {}", self.nika.cli.redact(&fault.message))),
        }
    }

    /// Takes the release question back when the run was settled another way.
    fn take_back_question(&self, pause: &Pause) {
        if let Some(question) = &pause.question
            && !question.approval.is_empty()
        {
            self.withdraw(&question.approval);
        }
    }

    /// Takes a question back, once. Nanika answered (a refusal): that is final. Nanika not reached: it is kept as
    /// owed (in the state file, not in a task's entry, which may be gone) and tried again each turn.
    pub(super) fn withdraw(&self, id: &str) {
        // An answer record says so: a question taken back with no answer was withdrawn, whether or not Nanika took it yet.
        self.log_unanswered(id);
        // Once the loop is being stopped the question is still taken back (a loop that cannot carry on takes
        // its questions back as it goes); a Nanika that cannot be reached leaves it owed.
        let sent = if self.nika.cancel.is_cancelled() { self.nika.once_ignoring_cancel(&withdraw_args(id)) } else { self.nika.once(&withdraw_args(id)) };
        match sent {
            Ok(_) => {}
            Err(fault) if crate::nika::nika_answered(&fault.message) => self.note(&cleaned!("Nanika did not take {id} back: {}", self.nika.cli.redact(&fault.message))),
            Err(_) => {
                let _ = self.state.update_meta(|meta| {
                    if !meta.owed_withdrawals.iter().any(|owed| owed == id) {
                        meta.owed_withdrawals.push(id.to_string());
                    }
                });
            }
        }
    }

    /// Tries again the withdrawals that could not be made because Nanika was not reached.
    pub(super) fn pay_owed_withdrawals(&self) {
        let Ok(meta) = self.state.meta() else { return };
        for id in meta.owed_withdrawals {
            let settled = match self.nika.once(&withdraw_args(&id)) {
                Ok(_) => true,
                Err(fault) => crate::nika::nika_answered(&fault.message),
            };
            if settled {
                let _ = self.state.update_meta(|meta| meta.owed_withdrawals.retain(|owed| *owed != id));
            }
        }
        // A question that may exist in a thread, and could not be looked for: looked for now. Found, it is taken back; gone, the
        // debt is dropped; not known, it stays owed.
        // A debt older than a day is dropped, with a line in the loop's log.
        for look in meta.owed_looks {
            let paid = super::rest::pay_look(&|| self.listing_bounded(), &|id| self.withdraw(id), &look, now_ms());
            if let super::rest::Paid::Settled(line) = paid {
                if let Some(line) = line {
                    self.note(&cleaned!("{line}"));
                }
                let _ = self.state.update_meta(|meta| meta.owed_looks.retain(|owed| *owed != look));
            }
        }
    }

    /// The hold is off and the run is paused: asks "Carry on or drop it?" (written into the entry
    /// before it is asked, and not waited for), or looks for its answer.
    fn release_question(&self, task: &Task, entry: &Entry, pause: &Pause) -> Outcome<bool> {
        if pause.nobody {
            return Ok(false);
        }
        match &pause.question {
            None => {
                self.state.update(&task.id, |own| {
                    if let Some(own) = own.pause.as_mut() {
                        own.question = Some(PauseQuestion::default());
                    }
                })?;
                self.ask_release(task, &pause.run)
            }
            Some(question) if question.approval.is_empty() => self.ask_release(task, &pause.run),
            Some(question) => self.look_release(task, entry, pause, &question.approval.clone()),
        }
    }

    /// Puts the question, in the task's thread, aimed and asked as the task's other questions are.
    fn ask_release(&self, task: &Task, run: &str) -> Outcome<bool> {
        // One try, with the gate asked right before it: a failure is tried again at the next turn, which asks
        // the gate again, never after a wait inside this call.
        let Some(_step) = self.gate(None) else { return Ok(false) };
        // A question this run already has in its thread (an ask that made it and then failed to be written
        // down) is taken up, never asked again.
        // Asked only after a search that worked found none: a search that failed waits for the next turn.
        let listed = match self.nika.once(&approvals_args()).and_then(|out| parse_listed(&out)) {
            Ok(listed) => listed,
            Err(fault) => {
                self.note_limited("release-search", &cleaned!("could not look for the question about {run}, so it is not asked yet: {}", self.nika.cli.redact(&fault.message)));
                return Ok(false);
            }
        };
        if let Some(found) = listed.iter().rev().find(|q| names::is_titled(&q.title, CARRY_TITLE) && q.status == "pending" && q.thread_root.as_deref() == Some(task.thread_root.as_str())) {
            let id = found.id.clone();
            self.state.update(&task.id, |entry| {
                if let Some(question) = entry.pause.as_mut().and_then(|pause| pause.question.as_mut()) {
                    question.approval.clone_from(&id);
                }
            })?;
            self.log_asked(&task.id, Some(run), "hold", &id);
            self.note(&cleaned!("{} already has a question about run {run} ({id}); not asking again", task.id));
            return Ok(true);
        }
        // Nanika is given the name of the paused run's work in front of the title.
        let name = self.state.get(&task.id)?.map(|entry| names::entry_name(&entry)).unwrap_or_default();
        let card = self.takes_choices().then(crate::choices::release_card);
        let args = ask_args(&names::named(&name, CARRY_TITLE), &release_detail(run).clip(9_000), &[CARRY_ON, DROP_IT], card.as_ref(), &task.channel_id, &task.thread_root);
        let asked = match self.ask_naming_run(&args, run).and_then(|out| parse_asked(&out)) {
            Ok(asked) => asked,
            Err(fault) => {
                self.note_limited("release-ask", &cleaned!("could not ask whether to carry on or drop {run}: {}", self.nika.cli.redact(&fault.message)));
                return Ok(false);
            }
        };
        self.state.update(&task.id, |entry| {
            if let Some(question) = entry.pause.as_mut().and_then(|pause| pause.question.as_mut()) {
                question.approval.clone_from(&asked.id);
            }
        })?;
        self.log_asked(&task.id, Some(run), "hold", &asked.id);
        self.note(&cleaned!("{} asks whether to carry on or drop run {run}", task.id));
        Ok(true)
    }

    /// What became of the release question.
    fn look_release(&self, task: &Task, entry: &Entry, pause: &Pause, approval: &str) -> Outcome<bool> {
        let Some(found) = self.look_up(approval) else { return Ok(false) };
        let clear = || {
            self.state.update(&task.id, |own| {
                if let Some(question) = own.pause.as_mut().and_then(|pause| pause.question.as_mut()) {
                    question.approval.clear();
                }
            })
        };
        // A question Nanika does not list is no answer (the same care as the delivery question): it is
        // looked for again, never asked again because of one miss.
        let Some(question) = found else { return Ok(false) };
        match question.status.as_str() {
            "pending" => Ok(false),
            "answered" => {
                let Some(members) = self.fetch(&members_args(), parse_members) else { return Ok(false) };
                let agent = self.config.agent.trim_start_matches('@');
                let Some(me) = members.iter().find(|member| member.username == agent) else { return Ok(false) };
                let answerer = question.answered_by.as_ref().and_then(|id| members.iter().find(|member| &member.id == id));
                let Some(who) = answerer.filter(|who| self.may_ask(me, who)) else {
                    let name = answerer.map_or("someone", |member| member.username.as_str());
                    self.say(task, &cleaned!("{name} may not answer for this agent; asking again."));
                    self.log_answer(approval, question.answer.as_deref().unwrap_or_default().trim(), name, question.answered_at);
                    self.log_refused(approval, &format!("{name} may not answer for this agent"));
                    clear()?;
                    return Ok(true);
                };
                let answer = question.answer.clone().unwrap_or_default();
                let said = answer.trim();
                self.log_answer(approval, said, &who.username, question.answered_at);
                if said.eq_ignore_ascii_case(CARRY_ON) {
                    self.log_outcome(approval, crate::state::AnswerOutcome::of("carried_on", now_ms()));
                    self.note(&cleaned!("{}: {} said to carry on with {}", task.id, who.username, pause.run));
                    self.state.update(&task.id, |own| {
                        if let Some(own) = own.pause.as_mut() {
                            own.carry_on = true;
                        }
                    })?;
                    let mut now = entry.clone();
                    if let Some(own) = now.pause.as_mut() {
                        own.carry_on = true;
                    }
                    // Acted on only when the gate allows: held again by now, it waits.
                    self.resume_paused(task, &now)
                } else if said.eq_ignore_ascii_case(DROP_IT) {
                    self.log_outcome(approval, crate::state::AnswerOutcome::of("dropped", now_ms()));
                    let stop = Stop { by: Some(who.id.clone()), by_username: Some(who.username.clone()), at: now_ms(), run: Some(pause.run.clone()), dropped: true };
                    self.state.update(&task.id, |own| own.stop = Some(stop.clone()))?;
                    self.note(&cleaned!("{}: {} dropped {}", task.id, who.username, pause.run));
                    self.carry_run(task, &pause.run, entry.carry.as_ref(), Some(&stop), true)?;
                    Ok(true)
                } else {
                    self.log_refused(approval, "not one of the answers offered");
                    self.say(task, &cleaned!("I did not understand \"{}\". Answer `{CARRY_ON}` or `{DROP_IT}`.", clean(said).clip(100)));
                    clear()?;
                    Ok(true)
                }
            }
            // Withdrawn or cancelled (its person can no longer answer): asked once more; cancelled again, the
            // thread is told once that nobody who may answer can be asked, and it is not asked every turn.
            _ => {
                self.log_unanswered(approval);
                let cancelled = pause.cancelled + 1;
                if cancelled < 2 {
                    self.state.update(&task.id, |own| {
                        if let Some(own) = own.pause.as_mut() {
                            own.cancelled = cancelled;
                            if let Some(question) = own.question.as_mut() {
                                question.approval.clear();
                            }
                        }
                    })?;
                    return Ok(true);
                }
                self.state.update(&task.id, |own| {
                    if let Some(own) = own.pause.as_mut() {
                        own.cancelled = cancelled;
                    }
                })?;
                // `nobody` is written down only after its line went through; until then the cancelled question
                // is seen again each turn and the line is sent again (same identity, so never twice).
                let line = cleaned!("This run stays paused: nobody who may answer can be asked. Stop it, or let it carry on from its card.");
                let id = format!("hold-nobody-{}-{}", pause.run, pause.changes);
                if self.send_command(&send_args_with_id(&task.channel_id, &line.clip(MESSAGE_MAX), &task.thread_root, &id)).is_ok() {
                    self.state.update(&task.id, |own| {
                        if let Some(own) = own.pause.as_mut() {
                            own.nobody = true;
                            own.question = None;
                        }
                    })?;
                }
                Ok(true)
            }
        }
    }

    /// Carries a paused run on, when the gate allows. The count for the resume report is written into the
    /// entry before Nanika is called; the run is started only after the report was taken (or Nanika said there
    /// is nothing to resume) and its line "Carrying on." went through; when Nanika cannot be reached it waits
    /// for the next turn, and the same report is sent again with the same number.
    pub(crate) fn resume_paused(&self, task: &Task, entry: &Entry) -> Outcome<bool> {
        let Some(pause) = entry.pause.as_ref() else { return Ok(false) };
        let run = pause.run.clone();
        if self.draining() {
            return Ok(false);
        }
        // No place for it (every place is taken, or the Mac has no room beside the runs that go): this one waits for one,
        // nothing written or told yet.
        if self.cannot_start_now_for(&task.id) {
            return Ok(false);
        }
        let Some(_step) = self.gate(Some(&run)) else { return Ok(false) };
        if !pause.resuming {
            self.state.update(&task.id, |own| {
                if let Some(own) = own.pause.as_mut() {
                    own.changes += 1;
                    own.resuming = true;
                    own.reported = false;
                    own.said = false;
                }
            })?;
        }
        let Some(pause) = self.state.get(&task.id)?.and_then(|entry| entry.pause) else { return Ok(false) };
        self.report_pending(task, &pause)?;
        let Some(pause) = self.state.get(&task.id)?.and_then(|entry| entry.pause) else { return Ok(false) };
        if pause.over {
            // Over in Nanika: not started, and given up (nothing is left to end there).
            self.take_back_question(&pause);
            let line = crate::text::run_over_text();
            self.close(task, "error", Some(&line), &crate::text::cannot_resume_result(&run))?;
            return Ok(true);
        }
        if !(pause.reported && pause.said) {
            return Ok(false);
        }
        // Written down before anything of the run starts.
        self.state.update(&task.id, |own| {
            if let Some(own) = own.pause.as_mut() {
                own.paused = false;
                own.resuming = false;
                own.carry_on = false;
                own.question = None;
            }
        })?;
        // A question that was answered is not taken back (Nanika would refuse); one still open was taken back
        // where the run was let carry on from its card.
        self.carry_run(task, &run, entry.carry.as_ref(), None, true)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_says_hours_and_minutes_of_the_day_in_utc() {
        assert_eq!(clock(0), "00:00 UTC");
        assert_eq!(clock((14 * 3600 + 2 * 60 + 59) * 1000), "14:02 UTC");
        assert_eq!(clock(86_400_000 + 61_000), "00:01 UTC", "days do not show");
    }

    #[test]
    fn the_words_say_who_holds_and_that_nothing_of_the_run_is_running() {
        assert_eq!(paused_line(Some("joan")), "Paused: managed work is held by @joan. Nothing of this run is running.");
        assert_eq!(paused_line(None), "Paused: managed work is held. Nothing of this run is running.");
        assert_eq!(unreadable_words(14 * 3600 * 1000 + 120_000), "cannot read the hold from Nanika since 14:02 UTC: starting nothing");
        let detail = release_detail("run_a");
        assert!(detail.contains("`carry on`") && detail.contains("`drop it`") && detail.contains("run_a"), "{detail}");
    }
}
