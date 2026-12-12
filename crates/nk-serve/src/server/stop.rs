//! A person in Nanika stops a run.
//!
//! While a run goes on, a watcher thread of its own asks Nanika every `control_poll` what this agent
//! is asked to do about its runs (`nika run control --json`). When the answer names this task's
//! run, the watcher does three things, in this order, while holding the run's "over" lock so that a
//! stop can never be half-done beside the run's own end:
//!
//! 1. writes `stop { by, by_username, at, run }` into the task's entry of the state file, so a loop
//!    that is killed from here on still finds it at the next start and finishes the run. **If that
//!    write fails nothing else is done for this answer** (no cancel, no `stop-seen`): one note, and
//!    the next poll tries again, so Nanika is never told about a stop that could be lost;
//! 2. cancels the run's token by name, so the worker's process group starts to go at once;
//! 3. says `stop_seen` while it goes (a failure is noted and changes nothing; it is tried once more
//!    when the run's task is closed).
//!
//! **Which run.** When the entry has a run id, only a stop for that run id is obeyed: a stop that
//! names this task with another run id is noted once as a run this loop does not hold. Only an entry
//! with no run id yet is matched by its task. The `stop` in the state file keeps the run id it was
//! for, and a start finishes a run as stopped only when that id is the entry's run.
//!
//! **Before a run is carried on** at start, the loop asks once more (`ask_before_carrying_on`): a
//! person may have pressed Stop while the loop was down, and the run must not do any more work. The
//! question is asked up to three times, a second apart, when it fails; if it still fails the run is
//! carried on with its watcher, and one note says so. **A stop that was found is never followed by
//! work:** when the answer names the run and the stop cannot be written into the state file, the
//! write is tried three times a second apart, and if it still fails the task is left as it is
//! (working, not resumed, no watcher) with one note in the loop's log and **one message in the
//! task's thread**, so the person knows where they look; the next start asks again.
//!
//! A question that fails means nothing: it is not a stop and not a release, and it is noted at most
//! once a minute. A `nika` or a server that does not know `run control` is said once in the notes and
//! never asked again until the loop restarts. A stop for a run this loop does not hold is noted and
//! never answered with `stop_seen`. A stop that comes too late (the run returned before the watcher
//! saw it) changes nothing. A stop that was written down just as the run ended by itself wins over how
//! it ended: see `close_ended_stopped`.
//!
//! The run's token is a child of the loop's token, so Ctrl-C keeps its meaning (the run is left as it
//! is and carried on at the next start) and which of the two happened is read from the state file's
//! `stop`, not from a token.
//!
//! A stop that came with no names (the agent can no longer see the run) cancels with
//! `cancel_by("someone in Nanika")`, is written with no name, closes the task with "Stopped from
//! Nanika." (a line that cannot be posted, because the agent is no longer in the channel: a refused
//! closing message is noted once and never tried again), and tells the run's Nanika link, before the
//! run is cancelled, that the run's end goes up as one batch (see `nk-crew`).

use super::Server;
use crate::nika::{Task, send_args};
use crate::state::Stop;
use crate::text;
use nk_core::env::Clean;
use nk_core::{CancelToken, Event, EventKind, Outcome, RunId, cleaned};
use nk_nika::{ControlError, NikaLink, StopAsked};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A question that failed is noted at most once in this long.
const FAILURE_NOTE_EVERY: Duration = Duration::from_secs(60);

/// How many times the question before a run is carried on is asked when it fails, and the pause between.
/// The write of a stop that was found is tried as many times, as far apart.
const ASK_BEFORE_CARRYING_ON: u32 = 3;
const ASK_PAUSE: Duration = Duration::from_secs(1);

/// What the loop says in the task's thread when a stop was found and could not be written down.
const HOLD_SAID: &str = "A person asked to stop this run, but I could not record that on this Mac, so I have not carried the run on. It is finished as stopped the next time I start.";

/// Says the run is over when it goes, whether the run returned or panicked: from then a stop is too late and the run's
/// watcher and report threads end.
struct Over<'a> {
    over: &'a Mutex<bool>,
    done: &'a AtomicBool,
}

impl Drop for Over<'_> {
    fn drop(&mut self) {
        *self.over.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.done.store(true, Ordering::SeqCst);
    }
}

/// What the question before a run is carried on came to.
pub(super) enum PreAsk {
    /// Nothing is asked of this run (or Nanika could not be asked): carry it on, with its watcher.
    CarryOn,
    /// A person pressed Stop and it is written down: finish the run as stopped, with no work.
    Stopped(Stop),
    /// A person pressed Stop and it could not be written down: leave the task as it is, for the
    /// next start. No work follows a stop that was found.
    Hold,
}

/// What the loop remembers, across tasks, about asking Nanika for stops.
#[derive(Default)]
pub(crate) struct StopState {
    /// Set once this `nika`, or its server, said it does not know `run control`: not asked again
    /// until the loop restarts.
    no_control: AtomicBool,
    /// When a failed question was last noted.
    control_noted: Mutex<Option<Instant>>,
    /// The runs Nanika named that this loop does not hold, so each is noted once.
    unheld: Mutex<HashSet<String>>,
    /// The runs whose stop was said seen in this start, so it is said once per start.
    seen_said: Mutex<HashSet<String>>,
}

impl StopState {
    /// Whether this `nika`, or its server, said it has no `run control`: then there is no hold to read either.
    pub(super) fn control_unavailable(&self) -> bool {
        self.no_control.load(Ordering::SeqCst)
    }
}

/// What a stopped run left, as its log says it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Kept {
    /// The run's branch; `None` for a mission with no repository or a log with no workspace.
    pub branch: Option<String>,
    /// The run's folder.
    pub folder: Option<String>,
    /// At least one phase was recorded on the branch.
    pub recorded: bool,
    /// The engine said it left the workspace's folder in place (its note says no more than that).
    pub left_in_place: bool,
    /// The log could not be read, or there was none to read: nothing can be said of what was kept.
    pub unreadable: bool,
}

impl Kept {
    /// Nothing is known: the engine gave no summary, so there is no log to read.
    pub(crate) fn unknown() -> Self {
        Self { unreadable: true, ..Self::default() }
    }
}

/// What a run's log says it kept. A log that cannot be read says nothing was proved.
pub(crate) fn kept_in_log(log: &Path) -> Kept {
    let Ok(contents) = std::fs::read_to_string(log) else { return Kept::unknown() };
    let mut kept = Kept::default();
    for event in contents.lines().filter_map(|line| serde_json::from_str::<Event>(line).ok()) {
        match event.kind {
            EventKind::WorkspaceReady { path, branch, .. } => {
                kept.branch = Some(branch).filter(|branch| !branch.is_empty());
                kept.folder = Some(path.display().to_string());
            }
            EventKind::ChangeRecorded { .. } => kept.recorded = true,
            EventKind::Note { message, .. } if message.starts_with("workspace ") && message.contains(" was left in place") => kept.left_in_place = true,
            _ => {}
        }
    }
    kept
}

/// The username of a stop, without `@`, when it has one.
fn username(stop: &Stop) -> Option<&str> {
    stop.by_username.as_deref().map(|name| name.trim().trim_start_matches('@')).filter(|name| !name.is_empty())
}

/// The one line the task is closed with when a person stopped its run: who, and what was kept. It
/// says only what the log proves: when the log could not be read it says so and nothing else about
/// what was kept.
pub(crate) fn stopped_line(stop: &Stop, kept: &Kept) -> Clean {
    let who = match username(stop) {
        Some(name) if stop.dropped => cleaned!("Dropped by @{name}."),
        Some(name) => cleaned!("Stopped by @{name}."),
        None => cleaned!("Stopped from Nanika."),
    };
    if kept.unreadable {
        return cleaned!("{who} What it kept could not be read; see the run's log.");
    }
    let work = match (&kept.branch, kept.recorded) {
        (Some(branch), true) => cleaned!("Its finished work is on branch {branch}."),
        _ => cleaned!("Nothing had been recorded."),
    };
    match (&kept.folder, kept.left_in_place) {
        (Some(folder), true) => cleaned!("{who} {work} Its folder was left in place: {folder}."),
        _ => cleaned!("{who} {work}"),
    }
}

/// The sentence added to the usual closing line of a run that ended by itself (accepted or failed)
/// while a stop that was written down was being carried out.
pub(crate) fn ended_sentence(stop: &Stop, kept: &Kept) -> Clean {
    let who = match username(stop) {
        Some(name) => cleaned!("@{name} asked"),
        None => cleaned!("Someone in Nanika asked"),
    };
    match &kept.branch {
        Some(branch) => cleaned!("{who} to stop it as it ended, so nothing is delivered; its work is on branch {branch}."),
        None => cleaned!("{who} to stop it as it ended, so nothing is delivered."),
    }
}

/// The name a stop cancels the run's token with.
fn cancel_name(username: Option<&str>) -> String {
    match username {
        Some(name) => format!("@{name} in Nanika"),
        None => "someone in Nanika".to_string(),
    }
}

/// The record of a stop Nanika listed, for the state file: for the run it names.
pub(crate) fn record_of(stop: &StopAsked) -> Stop {
    Stop { by: stop.by.clone(), by_username: stop.username().map(|name| name.trim_start_matches('@').to_string()), at: stop.at, run: Some(stop.run_id.clone()), dropped: false }
}

impl Server<'_> {
    /// Runs `work` (the run) while a watcher thread asks Nanika for a stop of `task`'s run. The
    /// watcher ends when the run does; the loop never waits for it longer than one question's own
    /// limit. With `control_poll` at zero, or once Nanika has said it has no `run control`, it is just
    /// `work()`.
    pub(super) fn watching<T>(&self, task: &Task, link: &NikaLink, run_cancel: &CancelToken, work: impl FnOnce() -> T) -> T {
        let every = self.config.control_poll;
        if every.is_zero() || self.stop.no_control.load(Ordering::SeqCst) {
            return work();
        }
        let over = Mutex::new(false);
        let done = AtomicBool::new(false);
        // The request to read at once is this run's own: a report thread of another run can never take it.
        let read_now = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| self.watch(task, link, run_cancel, every, &over, &done, &read_now));
            scope.spawn(|| self.report_loop(run_cancel, &done, &read_now));
            // From the end of the run a stop is too late: the watcher does nothing once it sees this. The guard says it
            // also when the run panics, or the scope would wait for the watcher for ever and the run's place with it.
            let _over = Over { over: &over, done: &done };
            work()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn watch(&self, task: &Task, link: &NikaLink, run_cancel: &CancelToken, every: Duration, over: &Mutex<bool>, done: &AtomicBool, read_now: &AtomicBool) {
        loop {
            if done.load(Ordering::SeqCst) || self.stop.no_control.load(Ordering::SeqCst) {
                return;
            }
            if self.look(task, link, run_cancel, over) {
                return;
            }
            let started = Instant::now();
            while started.elapsed() < every {
                if done.load(Ordering::SeqCst) {
                    return;
                }
                if read_now.swap(false, Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10).min(every));
            }
        }
    }

    /// Says, once, that this `nika` has no `run control`, and stops all asking until a restart.
    pub(super) fn note_no_control(&self) {
        if !self.stop.no_control.swap(true, Ordering::SeqCst) {
            self.note(&cleaned!("this nika has no \"run control\", so a stop from Nanika cannot be seen; it is not asked again until the loop restarts"));
        }
    }

    /// One question to Nanika. True when a stop for this run was found and carried out.
    fn look(&self, task: &Task, link: &NikaLink, run_cancel: &CancelToken, over: &Mutex<bool>) -> bool {
        let control = match self.nika.cli.control() {
            Ok(control) => control,
            Err(ControlError::NotAvailable(_)) => {
                self.note_no_control();
                return false;
            }
            Err(ControlError::Failed(fault)) => {
                let mut noted = self.stop.control_noted.lock().unwrap_or_else(PoisonError::into_inner);
                if noted.is_none_or(|at| at.elapsed() >= FAILURE_NOTE_EVERY) {
                    *noted = Some(Instant::now());
                    self.note(&cleaned!("could not ask Nanika whether {} was asked to stop: {}", task.id, self.nika.cli.redact(&fault.message)));
                }
                // A hold that cannot be read is not "released": the run rests at its next boundary.
                self.watch_unreadable(run_cancel);
                return false;
            }
        };
        let run = self.state.get(&task.id).ok().flatten().and_then(|entry| entry.run);
        for stop in &control.stops {
            // When the entry has a run id, only a stop for that run is this run's. Only an entry with
            // no run id yet is matched by its task.
            let mine = match run.as_deref() {
                Some(run) => stop.run_id == run,
                None => stop.task_id.as_deref() == Some(task.id.as_str()),
            };
            if mine {
                return self.obey(task, link, run_cancel, over, stop);
            }
            // A run the loop holds (it waits its turn, or is paused) is dealt with by the loop's next turn: nothing to say.
            if !self.holds_run(&stop.run_id) && self.stop.unheld.lock().unwrap_or_else(PoisonError::into_inner).insert(stop.run_id.clone()) {
                self.note(&cleaned!("Nanika says {} should stop, but this loop does not hold it; not answering", stop.run_id));
            }
        }
        // No stop for this run: the same answer carries the hold. A held run is asked to rest (it stops
        // before its next step and stays as it is), a released one, or one let carry on, is woken.
        self.watch_hold(&control, run.as_deref(), run_cancel);
        false
    }

    /// Carries out a stop for this task's run: write it down, cancel the run, say it was seen. True
    /// when it was carried out (the watcher is done); false when it could not be written down, which
    /// leaves everything as it was for the next poll.
    fn obey(&self, task: &Task, link: &NikaLink, run_cancel: &CancelToken, over: &Mutex<bool>, stop: &StopAsked) -> bool {
        let over = over.lock().unwrap_or_else(PoisonError::into_inner);
        if *over {
            self.note(&cleaned!("a stop for {} came after its run had ended; it changes nothing", task.id));
            return true;
        }
        let record = record_of(stop);
        let name = username(&record).map(str::to_string);
        // (a) Written down first. Not acknowledged, and the run not cancelled, unless it is.
        let written = self.state.update(&task.id, |entry| {
            if entry.stop.is_none() {
                entry.stop = Some(record);
            }
        });
        if let Err(fault) = written {
            self.note(&cleaned!("could not write down the stop of {}, so it is neither cancelled nor said seen yet; the next look tries again: {}", task.id, self.nika.cli.redact(&fault.message)));
            return false;
        }
        // A stop with no names is for a run the agent can no longer see: only its end can go up.
        if name.is_none() {
            link.run_unseen(&RunId::from(stop.run_id.as_str()));
        }
        // (b) The run is cancelled, by name: its worker's group starts to go at once.
        run_cancel.cancel_by(cancel_name(name.as_deref()));
        self.note(&cleaned!("{} was stopped from Nanika ({}); cancelling its run", task.id, cancel_name(name.as_deref())));
        // (c) Nanika is told while it goes. A failure changes nothing: it is tried again at the close.
        self.say_seen(&stop.run_id);
        true
    }

    /// Tells Nanika the request to stop `run` was seen, once per start. A failure is noted, changes
    /// nothing else, and is tried once more when the task is closed.
    pub(super) fn say_seen(&self, run: &str) {
        if self.stop.seen_said.lock().unwrap_or_else(PoisonError::into_inner).contains(run) {
            return;
        }
        match self.nika.cli.stop_seen(run) {
            Ok(()) => {
                self.stop.seen_said.lock().unwrap_or_else(PoisonError::into_inner).insert(run.to_string());
            }
            Err(error) => self.note(&cleaned!("could not tell Nanika that the stop of {run} was seen: {}", self.nika.cli.redact(&error.to_string()))),
        }
    }

    /// Before a run is carried on at start: has a person pressed Stop while the loop was down? Asks
    /// `control()` once (up to three times, a second apart, when the question fails). An answer that
    /// names the run is a stop: it is written down ([`PreAsk::Stopped`]) and the run is then finished
    /// as cancelled, with no worker started. If the stop cannot be written down, the write is tried
    /// three times a second apart; if it still fails the run is not carried on in this start
    /// ([`PreAsk::Hold`]): no work follows a stop that was found. "Not available" carries on as
    /// today. A question that still fails after three tries carries the run on with its watcher, and
    /// one note says so.
    pub(super) fn ask_before_carrying_on(&self, task: &Task, run: &str) -> PreAsk {
        if self.config.control_poll.is_zero() || self.stop.no_control.load(Ordering::SeqCst) {
            return PreAsk::CarryOn;
        }
        let mut last = String::new();
        for attempt in 0..ASK_BEFORE_CARRYING_ON {
            match self.nika.cli.control() {
                Ok(control) => {
                    let Some(found) = control.stops.iter().find(|stop| stop.run_id == run) else { return PreAsk::CarryOn };
                    return self.write_found_stop(task, record_of(found));
                }
                Err(ControlError::NotAvailable(_)) => {
                    self.note_no_control();
                    return PreAsk::CarryOn;
                }
                Err(ControlError::Failed(fault)) => {
                    last = self.nika.cli.redact(&fault.message).to_string();
                    if attempt + 1 < ASK_BEFORE_CARRYING_ON && !self.nika.sleep(ASK_PAUSE) {
                        return PreAsk::CarryOn;
                    }
                }
            }
        }
        self.note(&cleaned!("could not ask Nanika whether {} was stopped before carrying it on, so it is carried on and its watcher keeps asking: {last}", task.id));
        PreAsk::CarryOn
    }

    /// Writes a stop that was found into the task's entry, trying three times a second apart. When it
    /// still fails the task is left as it is, with one note in the loop's log and one message in the
    /// task's thread (so the person knows where they look), for the next start.
    pub(super) fn write_found_stop(&self, task: &Task, record: Stop) -> PreAsk {
        let mut last = String::new();
        for attempt in 0..ASK_BEFORE_CARRYING_ON {
            let kept = record.clone();
            match self.state.update(&task.id, |entry| entry.stop = Some(kept)) {
                Ok(()) => return PreAsk::Stopped(record),
                Err(fault) => {
                    last = self.nika.cli.redact(&fault.message).to_string();
                    if attempt + 1 < ASK_BEFORE_CARRYING_ON && !self.nika.sleep(ASK_PAUSE) {
                        break;
                    }
                }
            }
        }
        self.note(&cleaned!(
            "a person stopped the run of {} but the stop could not be written down ({last}), so the task is left as it is and the run is not carried on; the next start asks again",
            task.id
        ));
        self.say(task, &cleaned!("{HOLD_SAID}"));
        PreAsk::Hold
    }

    /// Closes a task whose run a person stopped: Nanika is told the request was seen (also at a start
    /// that finishes a stopped run), the line says who and what was kept, the task is closed
    /// `cancelled`, and the agent goes idle. No delivery is offered. The line is not retried when the
    /// stop came with no names: the agent is no longer in the channel, so the post is refused, which
    /// is noted once.
    pub(super) fn close_stopped(&self, task: &Task, stop: &Stop, kept: &Kept, run: Option<&str>) -> Outcome<()> {
        let line = stopped_line(stop, kept);
        self.note(&cleaned!("closing {}: {line}", task.id));
        // A drop is not a stop: nobody asked Nanika for one, so none is said seen.
        if let Some(run) = run.filter(|_| !stop.dropped) {
            self.say_seen(run);
        }
        if username(stop).is_some() {
            self.close(task, "cancelled", Some(&line), &line)?;
        } else {
            self.close_with(task, "cancelled", &line, &|| self.say_once(task, &line))?;
        }
        Ok(())
    }

    /// Closes a task whose run ended by itself (accepted or failed) while a stop that was written
    /// down was being carried out: the stop wins. No delivery step runs and no delivery question is
    /// asked. The task is closed with the state its end has and the usual closing line for that end,
    /// with one more sentence (see [`ended_sentence`]).
    pub(super) fn close_ended_stopped(&self, task: &Task, state: &str, usual: &Clean, stop: &Stop, kept: &Kept, run: &str) -> Outcome<()> {
        let said = cleaned!("{usual}\n{}", ended_sentence(stop, kept));
        self.note(&cleaned!("{} ended by itself ({state}) as a stop for it was being carried out; closing it without delivering", task.id));
        if !stop.dropped {
            self.say_seen(run);
        }
        self.close(task, state, Some(&said), &said)?;
        Ok(())
    }

    /// Posts in the task's thread once, with no retry. A refusal is noted and never tried again.
    fn say_once(&self, task: &Task, line: &Clean) {
        let args = send_args(&task.channel_id, &line.clip(text::MESSAGE_MAX), &task.thread_root);
        if let Err(fault) = self.nika.once_ignoring_cancel(&args) {
            self.note(&cleaned!("could not post the closing line in the thread of {}: {}; it is not tried again", task.id, self.nika.cli.redact(&fault.message)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> Stop {
        Stop { by: Some("mem_joan".into()), by_username: Some(name.into()), at: 1, run: Some("run_1".into()), dropped: false }
    }

    #[test]
    fn the_closing_line_says_who_and_what_was_kept() {
        let kept = Kept { branch: Some("nk/run_1".into()), folder: Some("/wt/run_1".into()), recorded: true, left_in_place: false, unreadable: false };
        assert_eq!(stopped_line(&named("joan"), &kept), "Stopped by @joan. Its finished work is on branch nk/run_1.");
        let nothing = Kept { recorded: false, ..Kept { branch: Some("nk/run_1".into()), folder: Some("/wt/run_1".into()), ..Kept::default() } };
        assert_eq!(stopped_line(&named("@joan"), &nothing), "Stopped by @joan. Nothing had been recorded.");
        let left = Kept { left_in_place: true, ..kept };
        assert_eq!(stopped_line(&named("joan"), &left), "Stopped by @joan. Its finished work is on branch nk/run_1. Its folder was left in place: /wt/run_1.");
        let blind = Stop { by: None, by_username: None, at: 1, run: None, dropped: false };
        assert_eq!(stopped_line(&blind, &Kept::default()), "Stopped from Nanika. Nothing had been recorded.");
    }

    #[test]
    fn a_log_that_cannot_be_read_says_so_and_claims_nothing_about_what_was_kept() {
        assert_eq!(stopped_line(&named("joan"), &Kept::unknown()), "Stopped by @joan. What it kept could not be read; see the run's log.");
        let blind = Stop { by: None, by_username: None, at: 1, run: None, dropped: false };
        assert_eq!(stopped_line(&blind, &Kept::unknown()), "Stopped from Nanika. What it kept could not be read; see the run's log.");
    }

    #[test]
    fn the_sentence_for_a_run_that_ended_as_it_was_stopped_names_who_asked_and_the_branch_when_there_is_one() {
        let kept = Kept { branch: Some("nk/run_1".into()), ..Kept::default() };
        assert_eq!(ended_sentence(&named("joan"), &kept), "@joan asked to stop it as it ended, so nothing is delivered; its work is on branch nk/run_1.");
        let blind = Stop { by: None, by_username: None, at: 1, run: None, dropped: false };
        assert_eq!(ended_sentence(&blind, &Kept::default()), "Someone in Nanika asked to stop it as it ended, so nothing is delivered.");
    }

    #[test]
    fn what_a_run_kept_is_read_from_its_log_and_an_unreadable_log_proves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.jsonl");
        let event = |seq: u64, kind: EventKind| serde_json::to_string(&Event { seq, at_ms: seq, run: "run_1".into(), phase: None, attempt: None, kind }).unwrap();
        let lines = [
            event(1, EventKind::WorkspaceReady { path: "/wt/run_1".into(), branch: "nk/run_1".into(), base_commit: "abc".into() }),
            event(2, EventKind::ChangeRecorded { commit: "def".into(), files_changed: 1, insertions: 1, deletions: 0 }),
            event(3, EventKind::Note { level: nk_core::Level::Warn, message: "workspace /wt/run_1 was left in place: it has uncommitted changes".into() }),
        ];
        std::fs::write(&log, lines.join("\n")).unwrap();
        assert_eq!(
            kept_in_log(&log),
            Kept { branch: Some("nk/run_1".into()), folder: Some("/wt/run_1".into()), recorded: true, left_in_place: true, unreadable: false }
        );
        assert_eq!(kept_in_log(&dir.path().join("none.jsonl")), Kept::unknown());
    }

    #[test]
    fn the_token_is_cancelled_by_name_or_by_someone() {
        assert_eq!(cancel_name(Some("joan")), "@joan in Nanika");
        assert_eq!(cancel_name(None), "someone in Nanika");
    }

    #[test]
    fn a_stop_nika_listed_is_recorded_for_the_run_it_names() {
        let asked = StopAsked { run_id: "run_7".into(), task_id: Some("task_1".into()), by: Some("mem_a".into()), by_username: Some("@ana".into()), at: 9, seen_at: None };
        let record = record_of(&asked);
        assert_eq!((record.run.as_deref(), record.by_username.as_deref(), record.at), (Some("run_7"), Some("ana"), 9));
    }
}
