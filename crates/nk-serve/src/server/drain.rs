//! A loop that can finish what it is doing and leave.
//!
//! `nk serve drain` writes a file beside the state file (`world::drain_path`). The loop looks for it at
//! every turn. Once it has seen it the loop starts nothing new: no new plan, no new run, no run carried
//! on (a plan that was approved stays approved, in the state file, for the next start). The run in motion
//! goes on to its end and its end is taken as ever (the closing, the delivery card). When nothing is in
//! motion the loop leaves. A run at rest (waiting for a person) is not in motion and holds nothing up.

use super::{NOTE_MAX, Server};
use crate::text;
use nk_core::cleaned;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// What a run's gate needs to know about the drain, and what it tells the loop back. Shared between the loop and the gates it
/// gives its runs (a gate outlives a turn, so this is an `Arc`).
#[derive(Default)]
pub(crate) struct DrainFlags {
    /// The loop has seen the request. It stays true until the loop leaves.
    on: AtomicBool,
    /// How many runs wait IN PLACE for an answer from a person: they asked a question that could not be put to rest (the question
    /// was not taken, or this loop cannot carry a run on), so they are still in motion and hold the drain until the person answers.
    waiting: AtomicUsize,
    /// The tasks whose run is, right now, being put to rest on a question: reserved under this lock in the same step that counts the
    /// runs at rest, and given back when the question has been put (its pause is then in the state file and counts by itself). With
    /// several runs two can ask at the same moment; without this each would count the other as not yet at rest and both would rest
    /// past `rests_ahead`.
    resting: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl DrainFlags {
    /// Counts the runs at rest and, when `task` may rest too, reserves its place among them: both in one step under one lock. `at_rest`
    /// is the tasks the state file shows at rest (another task's reservation is counted with them, once). True when the question must
    /// wait in place instead (see `rest::waits_in_place`); false when `task` has the reservation, which [`DrainFlags::rested`] gives back.
    pub(crate) fn reserve_rest(&self, task: &str, at_rest: Option<Vec<String>>, rests_ahead: usize) -> bool {
        let mut reserved = self.resting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A state file that cannot be read counts as "over the limit" (the run waits in place, the safe side; a drain still rests it).
        let others = match &at_rest {
            Some(at_rest) => {
                let mut others: std::collections::HashSet<&str> = at_rest.iter().map(String::as_str).filter(|id| *id != task).collect();
                others.extend(reserved.iter().map(String::as_str).filter(|id| *id != task));
                others.len()
            }
            None => usize::MAX,
        };
        if super::rest::waits_in_place(others, rests_ahead, self.draining()) {
            return true;
        }
        reserved.insert(task.to_string());
        false
    }

    /// Gives back the place [`DrainFlags::reserve_rest`] reserved for `task`: the question has been put (and is counted from the state
    /// file) or nothing came of it.
    pub(crate) fn rested(&self, task: &str) {
        self.resting.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(task);
    }

    /// Whether the loop was asked to drain: a question that is asked now is put to rest whatever `rests_ahead` says.
    pub(crate) fn draining(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    /// Marks one run as waiting in place for an answer until the returned guard is dropped.
    pub(crate) fn waiting_in_place(self: &Arc<Self>) -> WaitingInPlace {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        WaitingInPlace(Arc::clone(self))
    }

    /// How many runs wait in place for an answer from a person.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }
}

/// A run that waits in place for an answer; it stops counting when this is dropped.
pub(crate) struct WaitingInPlace(Arc<DrainFlags>);

impl Drop for WaitingInPlace {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The gate a run gets when it cannot rest on its questions (the loop cannot carry a run on): the Nanika link, which waits in place,
/// counted for the drain.
pub(crate) struct CountingGate {
    pub link: Arc<nk_nika::NikaLink>,
    pub flags: Arc<DrainFlags>,
}

impl nk_core::HumanGate for CountingGate {
    fn ask(&self, run: &nk_core::RunId, ask: &nk_core::HumanAsk, cancel: &nk_core::CancelToken) -> nk_core::Outcome<nk_core::HumanAnswer> {
        let _waiting = self.flags.waiting_in_place();
        self.link.ask(run, ask, cancel)
    }
}

/// What the loop knows about a request to drain.
pub(crate) struct DrainState {
    /// The file that asks for it.
    path: PathBuf,
    /// Whether it was seen, and how many runs wait in place for a person (see [`DrainFlags`]).
    flags: Arc<DrainFlags>,
    /// The run's words and the number of runs waiting in place that the loop last replaced with its own note, so that it says its
    /// note again when the run has said something new or the count changed, and not before.
    told: Mutex<Option<(String, String, usize)>>,
    /// The loop has said that a run waits for a person and holds the drain (once).
    said_waiting: AtomicBool,
}

impl DrainState {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, flags: Arc::default(), told: Mutex::new(None), said_waiting: AtomicBool::new(false) }
    }

    /// What a run's gate is given.
    pub(crate) fn flags(&self) -> Arc<DrainFlags> {
        Arc::clone(&self.flags)
    }
}

impl Server<'_> {
    /// Looks for the request, once a turn. The first time it is there it is said in the loop's log.
    pub(crate) fn look_for_drain(&self) {
        if self.drain.flags.draining() || !self.drain.path.exists() {
            return;
        }
        self.drain.flags.on.store(true, Ordering::SeqCst);
        let waits = self.runs_in_motion();
        self.note(&cleaned!("asked to drain: {}", text::drain_runs_text(waits)));
        self.say_waiting_for_a_person();
    }

    /// While draining, says once in the log that a run waits in place for an answer from a person, and that the drain therefore waits
    /// for that person. Such a run cannot be put to rest (its question was not taken, or this loop cannot carry a run on).
    pub(super) fn say_waiting_for_a_person(&self) {
        if self.drain.flags.waiting() > 0 && !self.drain.said_waiting.swap(true, Ordering::SeqCst) {
            self.note(&cleaned!("{}", text::drain_waits_for_a_person_text(self.drain.flags.waiting())));
        }
    }

    /// Whether the loop was asked to drain: it starts nothing new.
    pub(crate) fn draining(&self) -> bool {
        self.drain.flags.draining()
    }

    /// Whether the loop was asked to drain and has nothing left to finish: it may leave.
    pub(crate) fn drained(&self) -> bool {
        self.draining() && !self.in_motion()
    }

    /// While a run is in motion and the loop drains, the agent's note says so (and replaces the words of the
    /// run, which are given by the run's own link and come back at the run's next word).
    pub(super) fn say_draining_note(&self, words: super::Said) {
        self.say_waiting_for_a_person();
        let waiting = self.drain.flags.waiting();
        let note = text::draining_note_with(self.runs_in_motion(), waiting).clip(NOTE_MAX);
        let seen = (words.state.to_string(), words.note.clone(), waiting);
        {
            let mut told = self.drain.told.lock().unwrap_or_else(PoisonError::into_inner);
            if told.as_ref() == Some(&seen) {
                return;
            }
            *told = Some(seen);
        }
        self.agent_send(words.state, words.reason, &note, None, None);
    }
}

#[cfg(test)]
mod tests {
    use super::super::rest::waits_in_place;
    use super::*;
    use crate::text;

    #[test]
    fn while_draining_a_question_rests_whatever_rests_ahead_says_and_otherwise_the_limit_stands() {
        // Not draining: at the limit (3 rest, the limit is 3) and with the limit at 0 a question waits in place, below it it rests.
        assert!(waits_in_place(3, 3, false));
        assert!(waits_in_place(0, 0, false), "rests_ahead 0 turns resting off");
        assert!(!waits_in_place(2, 3, false));
        // Draining: it rests in every case, so that the run does not hold the drain until somebody answers.
        assert!(!waits_in_place(3, 3, true), "over the limit, it rests while the loop drains");
        assert!(!waits_in_place(0, 0, true), "with resting turned off, it rests while the loop drains");
        assert!(!waits_in_place(7, 1, true));
    }

    #[test]
    fn a_run_that_waits_in_place_for_a_person_is_counted_until_it_is_answered() {
        let flags: Arc<DrainFlags> = Arc::default();
        assert_eq!(flags.waiting(), 0);
        assert!(!flags.draining());
        let first = flags.waiting_in_place();
        let second = flags.waiting_in_place();
        assert_eq!(flags.waiting(), 2);
        drop(first);
        assert_eq!(flags.waiting(), 1, "an answered run stops counting");
        drop(second);
        assert_eq!(flags.waiting(), 0);
        // The loop's state hands its gates the very flags it reads.
        let state = DrainState::new(PathBuf::from("/nowhere/state.drain"));
        let gate_side = state.flags();
        let _held = gate_side.waiting_in_place();
        assert_eq!(state.flags().waiting(), 1, "one set of flags, shared");
    }

    #[test]
    fn the_note_and_the_log_say_the_drain_waits_for_an_answer_from_a_person_only_when_one_does() {
        assert_eq!(text::draining_note_with(1, 0).to_string(), "draining for a restart; 1 run to finish");
        assert_eq!(text::draining_note_with(1, 1).to_string(), "draining for a restart; 1 run waits for an answer from a person");
        assert_eq!(text::draining_note_with(2, 1).to_string(), "draining for a restart; 2 runs to finish, 1 wait for an answer from a person");
        let line = text::drain_waits_for_a_person_text(1);
        assert!(line.contains("waits in place for an answer from a person") && line.contains("the drain waits"), "{line}");
        assert!(text::drain_waits_for_a_person_text(2).contains("2 runs wait"));
    }
}
