//! The runs that go on beside the loop (one or more).
//!
//! A run used to be a step of the loop's own thread, from its first step to its last, so while it went on no
//! request was planned, no answer was taken and no stop for a paused run was seen. Now the loop **hands each run
//! to a thread of its own** (`work`, one thread for each place, spawned by `serve` beside the loop) and keeps
//! turning. **How many runs are in motion at once is a setting** ([`crate::ServeConfig::runs_at_once`], 1 to 4,
//! 1 by default): with 1 this behaves, to the letter, as the loop did when there was one slot.
//!
//! - What a run's thread does: the engine's call (a new run under the id the loop gave it, or one that is carried
//!   on), with the watcher beside it, as before (`watching`). It then hands the result back. A panic in the run
//!   is caught on its thread and is that run's failure: its place is free again and the others go on.
//! - What the loop's thread does: everything before (the gate, the parts, naming the run in the task's entry,
//!   [`Server::begin_run`]) and everything after ([`Server::take_ended`] on the first turn after a run ended,
//!   which is `finish_run`: the closing, the delivery question, the pause). Deliveries are made there, one after
//!   the other, whatever the number of places.
//! - **A task with a run in motion is touched by nobody else** (the turns that look at paused runs, held tasks,
//!   plans, recovery and closings skip it: [`Server::is_in_motion`]). A run at rest (paused by the hold, or
//!   waiting for a hold that cannot be read) is not in motion: it has ended, and the loop took its end.
//! - **The agent's state is the runs'** while any is in motion: the loop's other steps do not set it (`agent`),
//!   and the loop adds to the runs' words how many plans wait ([`Server::say_motion_note`]).
//! - **A place is free, or it is not** ([`Server::place_to_start`]): every way a run starts (an approved plan, a
//!   run carried on at a start, a paused run that may go on, a rested run that was answered) asks it, and a start
//!   **beside another run** also reads the Mac (`nk_room`: memory pressure, free disk). The first run is never
//!   held back by that, and a run in motion is never stopped for it.
//! - **Stopping the loop** asks every run to stop as it does today (their tokens hang under the loop's), waits for
//!   their threads, takes their ends, and only then leaves ([`Server::stop_motion`]).
//! - A run that was carried on at a start while no place was free waits for its turn (`queued`).

use super::{NOTE_MAX, RunParts, Server};
use crate::nika::Task;
use crate::text;
use crate::{HistoryFn, ResumeFn};
use nk_core::env::clean;
use nk_core::{CancelToken, Fault, MissionRunner, MissionSpec, Outcome, RunId, RunSummary, cleaned};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};


/// What the run's thread is asked to do.
pub(super) enum What {
    /// A new mission, under the id the loop gave it (when the runner can be given one).
    New { runner: Arc<dyn MissionRunner>, spec: MissionSpec, run: Option<RunId> },
    /// A run whose process stopped: carried on through the config's `resume`.
    Resume { run: String, resume: Arc<ResumeFn>, learn: Arc<HistoryFn> },
}

/// What the loop does when the run's end is taken.
pub(super) enum After {
    /// The usual end of a run (`finish_run`).
    New,
    /// The end of a run that was carried on (`after_resume`): `said` is true for a run that was paused for the
    /// hold, which says no line about a restart.
    Resumed { run: String, said: bool },
}

/// A run handed to its thread.
struct Job {
    task: Task,
    parts: RunParts,
    cancel: CancelToken,
    what: What,
}

/// What the run's thread hands back when the run is over.
struct Ended {
    result: Outcome<RunSummary>,
}

/// A run in motion, as the loop knows it.
struct InMotion {
    task: Task,
    parts: RunParts,
    cancel: CancelToken,
    repo: Option<PathBuf>,
    after: After,
    /// The order the runs began in (the screen and the note list them so).
    began: u64,
}

/// One run in motion, for the words that list them (`server/queue.rs`).
pub(super) struct Going {
    pub task: String,
}

/// The run's thread's side of the two channels.
pub(crate) struct Worker {
    jobs: Receiver<Job>,
    ended: Sender<Ended>,
}

/// One place: the thread of its own, the two channels to it, and the run in it, if any.
struct Slot {
    /// Where a run is sent. Taken (so that the thread ends) when the loop is leaving.
    jobs: Mutex<Option<Sender<Job>>>,
    /// Where the end of the run in this place arrives.
    ended: Mutex<Option<Receiver<Ended>>>,
    /// The run in motion in this place, if any.
    current: Mutex<Option<InMotion>>,
}

/// What the loop knows about the Mac when a run is to start beside another (see [`Server::room_holds_back`]).
#[derive(Default)]
struct RoomLook {
    /// The last reading: the turn it was made at, and why a start must wait (`None`: go ahead). One reading a turn.
    read: Option<(u64, Option<String>)>,
    /// The reason the loop last said in its log, so that the same reason is said once.
    logged: Option<String>,
    /// The room could not be read at the last try, and the loop said so (once, until a read works again).
    unreadable: bool,
    /// The reason a start waited at this turn, for the agent's note; empty again at the next turn.
    now: Option<String>,
}

/// What the loop remembers about the runs in motion.
pub(crate) struct Motion {
    /// The places, one thread each: as many as the setting allows.
    slots: Vec<Slot>,
    /// The tasks whose run was carried on at a start while no place was free: each waits for its turn.
    /// With the time (milliseconds) each was queued: the order they became ready in.
    queued: Mutex<HashMap<String, u64>>,
    /// How many ends the runs' threads have handed back (counted AFTER the end was sent) and how many the loop has taken. The
    /// loop's wait ends at once while `ends_sent` is ahead of `ends_taken`. Two counters and no flag: a flag that the loop
    /// clears before it has taken anything swallows the wake-up of an end that is on its way, and with several runs one clear
    /// swallows another run's.
    ends_sent: AtomicU64,
    ends_taken: AtomicU64,
    /// When the loop first saw a paused run that may go on (kept in memory): the time it became ready.
    seen: Mutex<HashMap<String, u64>>,
    /// What the loop last gave the agent while runs were in motion (the runs' words with how many plans wait), so that it
    /// is not given again; `None` when the loop has added nothing to the runs' own words.
    told: Mutex<Option<(String, String)>>,
    /// Counts the runs begun (the order they began in).
    began: AtomicU64,
    /// Counts the turns of the loop: the Mac is read once a turn at most.
    turn: AtomicU64,
    room: Mutex<RoomLook>,
    /// The listing of the last turn, for the lines that show the queue.
    pub(super) listing: Mutex<Vec<Task>>,
}

impl Motion {
    /// The loop's side, and the sides of the threads of `places` places (at least one).
    pub(crate) fn new(places: usize) -> (Self, Vec<Worker>) {
        let mut slots = Vec::new();
        let mut workers = Vec::new();
        for _ in 0..places.max(1) {
            let (job_tx, job_rx) = channel();
            let (end_tx, end_rx) = channel();
            slots.push(Slot { jobs: Mutex::new(Some(job_tx)), ended: Mutex::new(Some(end_rx)), current: Mutex::new(None) });
            workers.push(Worker { jobs: job_rx, ended: end_tx });
        }
        let motion = Self {
            slots,
            queued: Mutex::new(HashMap::new()),
            ends_sent: AtomicU64::new(0),
            ends_taken: AtomicU64::new(0),
            seen: Mutex::new(HashMap::new()),
            told: Mutex::new(None),
            began: AtomicU64::new(0),
            turn: AtomicU64::new(0),
            room: Mutex::new(RoomLook::default()),
            listing: Mutex::new(Vec::new()),
        };
        (motion, workers)
    }

    /// Whether a wait for the next turn is over because a run has ended: an end was handed back that the loop has not taken.
    /// It counts only while a run is in motion: with nothing in motion there is nothing to take, and it shortens nothing.
    fn ends_the_wait(&self, in_motion: bool) -> bool {
        in_motion && self.ends_sent.load(Ordering::SeqCst) > self.ends_taken.load(Ordering::SeqCst)
    }

    /// A run's thread handed its end back (called after the end was sent).
    fn end_sent(&self) {
        self.ends_sent.fetch_add(1, Ordering::SeqCst);
    }

    /// The loop took an end that a run's thread had handed back.
    fn end_taken(&self) {
        self.ends_taken.fetch_add(1, Ordering::SeqCst);
    }

    /// The loop starts a new turn: the Mac is read again, and what the agent's note says about a wait for room is said anew.
    pub(super) fn new_turn(&self) {
        self.turn.fetch_add(1, Ordering::SeqCst);
        locked(&self.room).now = None;
    }

    /// A turn is over: a wait for room that nothing wanted at this turn is not said as still going on.
    pub(super) fn end_turn(&self) {
        let mut room = locked(&self.room);
        if room.now.is_none() {
            room.logged = None;
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a start beside another run must wait for the Mac, from what `nk_room` reads: the memory pressure (a word: `normal`, `warning`,
/// `critical` or `unknown`), the free disk in whole gigabytes and the floor the room keeps. At warning or worse, or under the floor, a
/// start waits; a reading that could not be taken (`unknown`, `None`) counts as fine, as it does for the room's own waiters. The words
/// are the room's.
pub(crate) fn room_reason(pressure: &str, free_gb: Option<u64>, floor_gb: u64) -> Option<String> {
    if pressure != "normal" && pressure != "unknown" {
        return Some(format!("memory pressure is {pressure}"));
    }
    if floor_gb > 0
        && let Some(free) = free_gb
        && free < floor_gb
    {
        return Some(format!("free disk is {free} GB, under the {floor_gb} GB floor"));
    }
    None
}

/// What a run or plan that waits for a place waits as (see [`Server::ready_line`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Waits {
    /// An approved plan.
    Approved,
    /// A run carried on at a start (or a hold's release) while no place was free.
    CarriedOn,
    /// A run at rest whose question was answered.
    Answered,
    /// A run the hold paused that may go on.
    Paused,
}

/// One thing that waits for a place, with when it became ready.
pub(super) struct Ready {
    pub task: String,
    /// When it became ready (milliseconds).
    pub at: u64,
    /// When its task was asked for (breaks a tie).
    pub created: u64,
    pub kind: Waits,
}

/// What a run that wants to start is told.
pub(super) enum Start {
    /// A place is free (and the Mac has room, when it is beside another run): start it.
    Free,
    /// Every place is taken.
    Full,
    /// A place is free, but the Mac has no room beside the run in motion: the reason.
    Room(String),
}

impl Server<'_> {
    /// How many runs are in motion now.
    pub(super) fn runs_in_motion(&self) -> usize {
        self.motion.slots.iter().filter(|slot| locked(&slot.current).is_some()).count()
    }

    /// Whether a run is in motion now (any).
    pub(super) fn in_motion(&self) -> bool {
        self.motion.slots.iter().any(|slot| locked(&slot.current).is_some())
    }

    /// How many runs may be in motion at once.
    pub(super) fn places(&self) -> usize {
        self.motion.slots.len()
    }

    /// Whether a place is free: fewer runs are in motion than the setting allows.
    pub(super) fn place_free(&self) -> bool {
        self.runs_in_motion() < self.places()
    }

    /// How many runs wait their turn (carried on at a start while no place was free): they go before any new plan.
    pub(super) fn queued_runs(&self) -> usize {
        locked(&self.motion.queued).len()
    }

    /// Whether a run may take a place now. Every start asks this. Every place taken is [`Start::Full`]. A start beside another
    /// run in motion reads the Mac first and may be told to wait for room ([`Start::Room`]); the first run, taken while nothing is
    /// in motion, is never held back by it, and nothing in motion is ever stopped for it.
    pub(super) fn place_to_start(&self) -> Start {
        if !self.place_free() {
            return Start::Full;
        }
        if !self.in_motion() {
            return Start::Free;
        }
        match self.room_holds_back() {
            Some(why) => Start::Room(why),
            None => {
                locked(&self.motion.room).logged = None;
                Start::Free
            }
        }
    }

    /// True when no run may take a place now; a wait for room is said (once, in the loop's log) and kept for the agent's note.
    pub(super) fn cannot_start_now(&self) -> bool {
        match self.place_to_start() {
            Start::Free => false,
            Start::Full => true,
            Start::Room(why) => {
                self.say_room_waits(&why);
                true
            }
        }
    }

    /// [`Server::place_to_start`] for the run or plan of this task: with more than one place, a task that has another ready
    /// before it in the line ([`Server::ready_line`]) is told [`Start::Full`] whatever is free, so that what became ready first goes
    /// first. With one place the line is not asked (the order is the old fixed one).
    pub(super) fn place_to_start_for(&self, task: &str) -> Start {
        if self.behind_another(task) {
            return Start::Full;
        }
        self.place_to_start()
    }

    /// [`Server::cannot_start_now`] for the run or plan of this task (see [`Server::place_to_start_for`]).
    pub(super) fn cannot_start_now_for(&self, task: &str) -> bool {
        match self.place_to_start_for(task) {
            Start::Free => false,
            Start::Full => true,
            Start::Room(why) => {
                self.say_room_waits(&why);
                true
            }
        }
    }

    /// Whether another run or plan became ready before this task's and has not started: with more than one place, runs and plans
    /// that wait for a place go in the order they became ready . Always false with one place.
    pub(super) fn behind_another(&self, task: &str) -> bool {
        if self.places() < 2 {
            return false;
        }
        self.ready_line().iter().position(|ready| ready.task == task).is_some_and(|at| at > 0)
    }

    /// Everything that waits for a place, in the order it became ready: approved plans (the time of the yes), runs at rest whose
    /// question was answered (the time of the answer), runs carried on that wait (the time they were queued) and paused runs that
    /// may go on (the time the loop first saw them so). Nothing that is in motion, being closed, or not listed in Nanika.
    pub(super) fn ready_line(&self) -> Vec<Ready> {
        let Ok(all) = self.state.all() else { return Vec::new() };
        let listing = locked(&self.motion.listing).clone();
        let queued = locked(&self.motion.queued).clone();
        let unchecked = self.unchecked.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let let_through = self.carry_on_listed();
        let mut line: Vec<Ready> = Vec::new();
        for (id, entry) in &all {
            if entry.closing.is_some() || self.is_in_motion(id) {
                continue;
            }
            let Some(task) = listing.iter().find(|task| &task.id == id) else { continue };
            let item = if let Some(&at) = queued.get(id).filter(|_| task.state == "working") {
                Some((at, Waits::CarriedOn))
            } else if let Some((_, asked)) = super::rest::resting(entry) {
                (!super::rest::waits_for_answer(asked)).then(|| (asked.answer.as_ref().map(|said| said.at).or(asked.lost).unwrap_or(0), Waits::Answered))
            } else if let Some(carry) = super::plans::before_run(entry).filter(|carry| carry.approved && carry.plan.is_some()) {
                (!unchecked.contains(id)).then_some((carry.approved_at, Waits::Approved))
            } else if let Some(pause) = entry.pause.as_ref().filter(|pause| pause.paused && pause.asked.is_none() && (pause.carry_on || let_through.contains(&pause.run))) {
                let _ = pause;
                Some((*locked(&self.motion.seen).entry(id.clone()).or_insert_with(nk_core::now_ms), Waits::Paused))
            } else {
                None
            };
            if let Some((at, kind)) = item {
                line.push(Ready { task: id.clone(), at, created: task.created_at, kind });
            }
        }
        line.sort_by(|a, b| (a.at, a.created, &a.task).cmp(&(b.at, b.created, &b.task)));
        line
    }

    /// Why a run waited for room on this Mac at the turn that is going on, from the reading made at THIS turn. The loop reads the
    /// Mac only where a start beside another run is wanted ([`Server::room_holds_back`]); the words that tell a person why something
    /// waits use what was read, and never read it again. `None` when nothing was read this turn, or the Mac has room.
    pub(super) fn room_read_this_turn(&self) -> Option<String> {
        let turn = self.motion.turn.load(Ordering::SeqCst);
        locked(&self.motion.room).read.as_ref().filter(|(at, _)| *at == turn).and_then(|(_, why)| why.clone())
    }

    /// Reads the Mac once a turn: why a run must not start beside another one. Called only where a start beside another run is
    /// wanted. `None` with no room given, with the room turned off (`NK_ROOM=off`), and when the room cannot be read (which is said
    /// once in the loop's log: the check is then not made).
    pub(super) fn room_holds_back(&self) -> Option<String> {
        let room = self.config.room.as_ref()?;
        if room.is_off() {
            return None;
        }
        let turn = self.motion.turn.load(Ordering::SeqCst);
        if let Some((at, why)) = &locked(&self.motion.room).read
            && *at == turn
        {
            return why.clone();
        }
        let why = match room.status() {
            Ok(status) => {
                locked(&self.motion.room).unreadable = false;
                room_reason(&status.memory_pressure, status.free_disk_gb, status.min_free_disk_gb)
            }
            Err(fault) => {
                let first = !std::mem::replace(&mut locked(&self.motion.room).unreadable, true);
                if first {
                    self.note(&cleaned!("the room on this Mac cannot be read ({}), so a run is not held back for it; it is tried again at every start beside another run", clean(&fault.message).clip(200)));
                }
                None
            }
        };
        locked(&self.motion.room).read = Some((turn, why.clone()));
        why
    }

    /// A run waits for room on this Mac: said once in the loop's log for each reason, and kept for the agent's note.
    pub(super) fn say_room_waits(&self, why: &str) {
        let first = {
            let mut room = locked(&self.motion.room);
            room.now = Some(why.to_string());
            room.logged.as_deref() != Some(why)
        };
        if first {
            locked(&self.motion.room).logged = Some(why.to_string());
            self.note(&cleaned!("a run waits for room on this Mac before it starts beside another: {why}; the Mac is read again at every turn"));
        }
    }

    /// Why a run waited for room at this turn, when one did.
    pub(super) fn room_waiting_now(&self) -> Option<String> {
        locked(&self.motion.room).now.clone()
    }

    /// The recorders of the runs in motion, for the lines they owe the loop's log (see [`Server::say_run_notes`]).
    pub(super) fn motion_recorders(&self) -> Vec<Arc<super::Recorder>> {
        self.motion.slots.iter().filter_map(|slot| locked(&slot.current).as_ref().map(|current| Arc::clone(&current.parts.recorder))).collect()
    }

    /// Writes into the loop's log the lines the run's thread owes it (the log belongs to the loop's thread: the run's thread
    /// only keeps the lines).
    pub(super) fn say_run_notes(&self, recorder: &super::Recorder) {
        let lines: Vec<String> = recorder.notes.lock().map(|mut notes| std::mem::take(&mut *notes)).unwrap_or_default();
        for line in lines {
            self.note(&clean(&line));
        }
    }

    /// Whether the run in motion is this task's: nobody else touches the task meanwhile.
    pub(super) fn is_in_motion(&self, task: &str) -> bool {
        self.motion.slots.iter().any(|slot| locked(&slot.current).as_ref().is_some_and(|current| current.task.id == task))
    }

    /// The runs in motion, in the order they began.
    pub(super) fn going(&self) -> Vec<Going> {
        let mut going: Vec<(u64, Going)> = self
            .motion
            .slots
            .iter()
            .filter_map(|slot| locked(&slot.current).as_ref().map(|current| (current.began, Going { task: current.task.id.clone() })))
            .collect();
        going.sort_by_key(|(began, _)| *began);
        going.into_iter().map(|(_, going)| going).collect()
    }

    /// A task whose run was carried on at a start waits for a place.
    pub(super) fn queue_run(&self, task: &str) {
        let new = {
            let mut queued = locked(&self.motion.queued);
            let new = !queued.contains_key(task);
            if new {
                queued.insert(task.to_string(), nk_core::now_ms());
            }
            new
        };
        if new {
            if self.places() == 1 {
                self.note(&cleaned!("{task}: another run is in motion, so its run waits for its turn"));
            } else {
                self.note(&cleaned!("{task}: its run cannot start yet (every place is taken, or this Mac has no room beside the runs that go), so it waits for its turn"));
            }
        }
    }

    /// Carries on, in order, the runs that waited for a place (see [`Server::queue_run`]), in the order their tasks were asked
    /// for. True when one was taken up.
    ///
    /// Each task's entry is read again before anything is done for it: one that no longer names a run, or that has a
    /// delivery, a closing or a paused run (it was dealt with another way) is dropped from the list and nothing is
    /// started. A stop pressed for a run on the list is finished at once, also while every place is taken (it
    /// starts no worker, as for a paused run). A carry-on that answers "not now" puts the task back on the list.
    pub(super) fn start_queued_runs(&self, listing: &[Task]) -> Outcome<bool> {
        if self.draining() || locked(&self.motion.queued).is_empty() {
            return Ok(false);
        }
        // A task Nanika no longer lists working is not carried on.
        locked(&self.motion.queued).retain(|id, _| listing.iter().any(|task| &task.id == id && task.state == "working"));
        let mut tasks: Vec<&Task> = listing.iter().filter(|task| locked(&self.motion.queued).contains_key(&task.id)).collect();
        // The order they were queued in; with more than one place, what else became ready before them goes first too (`behind_another`).
        tasks.sort_by_key(|task| (locked(&self.motion.queued).get(&task.id).copied().unwrap_or(0), task.created_at));
        let mut handled = false;
        for task in tasks {
            if self.nika.cancel.is_cancelled() {
                break;
            }
            let entry = self.state.get(&task.id)?;
            let Some(entry) = entry.filter(|entry| entry.run.is_some() && entry.delivery.is_none() && entry.closing.is_none() && !entry.pause.as_ref().is_some_and(|pause| pause.paused)) else {
                locked(&self.motion.queued).remove(&task.id);
                continue;
            };
            if self.finish_queued_stop(task, &entry)? {
                locked(&self.motion.queued).remove(&task.id);
                handled = true;
                continue;
            }
            if self.cannot_start_now_for(&task.id) {
                continue;
            }
            let queued_at = locked(&self.motion.queued).remove(&task.id).unwrap_or_else(nk_core::now_ms);
            match self.carry_on(task, &entry)? {
                Some(true) => handled = true,
                // Not now (the hold cannot be read, Nanika did not answer): it waits on the list for the next turn, with its place in the order.
                Some(false) => {
                    locked(&self.motion.queued).insert(task.id.clone(), queued_at);
                }
                None => {}
            }
        }
        Ok(handled)
    }

    /// Whether the loop holds this run: a task's entry names it (it is in motion, waits its turn or is paused).
    pub(super) fn holds_run(&self, run: &str) -> bool {
        self.state.all().is_ok_and(|all| all.iter().any(|(_, entry)| entry.run.as_deref() == Some(run) || entry.pause.as_ref().is_some_and(|pause| pause.run == run)))
    }

    /// Hands a run to a thread of its own: it is in motion from here, the agent's screen and the hold's count of steps in
    /// progress are kept for it, and the loop goes on. The caller has asked the gate, asked [`Server::place_to_start`] and made the parts.
    pub(super) fn begin_run(&self, task: &Task, parts: RunParts, cancel: CancelToken, repo: Option<PathBuf>, after: After, what: What) -> Outcome<()> {
        // Started, so it no longer waits for its turn, whoever started it.
        locked(&self.motion.queued).remove(&task.id);
        let began = self.motion.began.fetch_add(1, Ordering::SeqCst);
        // The first place that is free: taken in the same step that finds it, so no other can take it.
        let mut taken = None;
        for (at, slot) in self.motion.slots.iter().enumerate() {
            let mut current = locked(&slot.current);
            if current.is_none() {
                *current = Some(InMotion { task: task.clone(), parts: parts.clone(), cancel: cancel.clone(), repo: repo.clone(), after, began });
                taken = Some(at);
                break;
            }
        }
        let Some(at) = taken else { return Err(Fault::internal("no place is free, so no run is started")) };
        let slot = &self.motion.slots[at];
        let sender = locked(&slot.jobs).clone();
        *locked(&self.motion.told) = None;
        // The run's step is in progress until its end is taken (`nika hold seen` counts it).
        self.step_begin();
        self.screen.begin();
        self.screen.run_begins(&task.id);
        let sent = sender.ok_or_else(|| Fault::internal("the loop is leaving, so no run is started")).and_then(|sender| {
            sender.send(Job { task: task.clone(), parts, cancel, what }).map_err(|_| Fault::internal("the thread that runs missions is gone"))
        });
        if let Err(fault) = sent {
            locked(&slot.current).take();
            self.step_end();
            self.screen.run_ends(&task.id);
            self.screen.end();
            return Err(fault);
        }
        Ok(())
    }

    /// No more runs are given to the runs' threads: each ends once the run it has is over.
    pub(crate) fn close_jobs(&self) {
        for slot in &self.motion.slots {
            locked(&slot.jobs).take();
        }
    }

    /// A run's thread: takes a run, calls the engine with the watcher beside it, hands the result back, and
    /// waits for the next one. It ends when the loop leaves (the sender is dropped).
    ///
    /// A panic of the run is caught here and is that run's failure (`the run's thread panicked`): its place is
    /// free again at the next turn, and the other runs, and the loop, go on.
    pub(crate) fn work(&self, worker: Worker) {
        while let Ok(Job { task, parts, cancel, what }) = worker.jobs.recv() {
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match what {
                What::New { runner, spec, run } => self.watching(&task, &parts.link, &cancel, || match &run {
                    Some(run) => runner.run_as(&spec, run, &cancel),
                    None => runner.run(&spec, &cancel),
                }),
                What::Resume { run, resume, learn } => self.watching(&task, &parts.link, &cancel, || resume(&run, parts.reporter.clone(), parts.gate.clone(), learn, &cancel)),
            }));
            let result = ran.unwrap_or_else(|payload| Err(Fault::internal(format!("the run's thread panicked: {}", panic_words(payload.as_ref())))));
            // The end is counted AFTER it was sent: a loop that looks for it before it is there changes nothing, and the next wait
            // ends the moment it is counted.
            if worker.ended.send(Ended { result }).is_err() {
                return;
            }
            self.motion.end_sent();
        }
    }

    /// The first thing of a turn: every run that has ended is finished here, on the loop's thread, one after the other (its
    /// closing, its delivery question, its pause). True when one was.
    pub(super) fn take_ended(&self) -> Outcome<bool> {
        if !self.in_motion() {
            return Ok(false);
        }
        let mut any = false;
        for at in 0..self.motion.slots.len() {
            if locked(&self.motion.slots[at].current).is_none() {
                continue;
            }
            let got = locked(&self.motion.slots[at].ended).as_ref().map(Receiver::try_recv);
            any |= match got {
                Some(Ok(ended)) => self.settle_motion(at, Some(ended))?,
                // The run's thread is gone without handing anything back: the run is ended as failed.
                Some(Err(TryRecvError::Disconnected)) | None => self.settle_motion(at, None)?,
                Some(Err(TryRecvError::Empty)) => false,
            };
        }
        Ok(any)
    }

    /// The run in place `at` is over: it is no longer in motion, and what is left to do for it is done.
    fn settle_motion(&self, at: usize, ended: Option<Ended>) -> Outcome<bool> {
        // No longer in motion before anything is said: from here the loop's words about the agent go out again.
        let Some(current) = locked(&self.motion.slots[at].current).take() else { return Ok(false) };
        *locked(&self.motion.told) = None;
        self.step_end();
        // The run's part of the screen goes: what the closing of the run says goes with the loop's lines.
        self.screen.run_ends(&current.task.id);
        let result = match ended {
            Some(ended) => {
                self.motion.end_taken();
                ended.result
            }
            None => Err(Fault::internal("the thread that runs the mission ended without a result")),
        };
        let InMotion { task, parts, repo, after, .. } = current;
        let done = match after {
            After::New => self.finish_run(&task, &parts, result, repo.as_deref()),
            After::Resumed { run, said } => self.after_resume(&task, &parts, &run, said, result, repo.as_deref()),
        };
        self.screen.end();
        done.map(|()| true)
    }

    /// The loop is leaving: no run is started any more, the runs in motion are waited for (their tokens hang under
    /// the loop's, so a stop of the loop has asked them to stop as it does today), and their ends are taken as any turn
    /// would. `leaving_whole` is false when the loop leaves because of a fault: the runs are asked to stop too, and
    /// their ends are not finished (the state file cannot be trusted).
    pub(crate) fn stop_motion(&self, leaving_whole: bool) -> Outcome<()> {
        // The threads end once the runs they have are over.
        self.close_jobs();
        // EVERY run is asked to stop first, and only then are they waited for, so that the runs wind down together and the whole stop
        // takes as long as the slowest run and not the sum of them (the Ctrl-C grace is one for the whole loop). A loop that leaves whole
        // has asked them already (their tokens hang under its own).
        if !leaving_whole {
            for slot in &self.motion.slots {
                if let Some(cancel) = locked(&slot.current).as_ref().map(|current| current.cancel.clone()) {
                    cancel.cancel();
                }
            }
        }
        // Every end is received before any is settled: settling a run (its closing, its last screen update) is the slow part, and it
        // must not hold up the others from being waited for.
        let mut ends: Vec<(usize, Option<Ended>)> = Vec::new();
        for at in 0..self.motion.slots.len() {
            if locked(&self.motion.slots[at].current).is_none() {
                continue;
            }
            let got = locked(&self.motion.slots[at].ended).take().map(|receiver| receiver.recv());
            ends.push((at, got.and_then(Result::ok)));
        }
        let mut first_fault: Option<Fault> = None;
        for (at, ended) in ends {
            if leaving_whole {
                if let Err(fault) = self.settle_motion(at, ended) {
                    first_fault.get_or_insert(fault);
                }
                continue;
            }
            if let Some(current) = locked(&self.motion.slots[at].current).take() {
                self.step_end();
                self.screen.run_ends(&current.task.id);
                self.screen.end();
            }
        }
        first_fault.map_or(Ok(()), Err)
    }

    /// Waits for the next turn: `total` (the usual rate, whether a run is in motion or not), and not at all once a
    /// run in motion says it has ended. False when the loop is stopped.
    pub(crate) fn wait(&self, total: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < total {
            if self.nika.cancel.is_cancelled() {
                return false;
            }
            if self.motion.ends_the_wait(self.in_motion()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5).min(total));
        }
        !self.nika.cancel.is_cancelled()
    }

    // ------------------------------------------------------------------ what the agent says

    /// What the runs say about themselves on the agent while they are in motion (as its events say it, the way the Nanika link
    /// words it): the state, the reason that goes with `blocked`, and the note. One run in motion is in its own words; with more,
    /// the words say how many runs go (`2 runs in motion`). `None` when no run is in motion.
    pub(super) fn motion_words(&self) -> Option<super::Said> {
        let mut words: Vec<super::Said> = Vec::new();
        for slot in &self.motion.slots {
            let current = locked(&slot.current);
            if let Some(current) = current.as_ref() {
                words.push(current.parts.recorder.words().unwrap_or_else(|| super::Said { state: "working", reason: None, note: format!("running {}", current.task.title) }));
            }
        }
        match words.len() {
            0 => None,
            1 => words.pop(),
            // The agent has ONE state, worked out here from all the runs: blocked while any run asks a person (with that run's
            // question), else working. The note names the count. (The runs' own links do not set the agent's state: see `run_parts`.)
            n => {
                let count = text::runs_in_motion_text(n);
                Some(match words.into_iter().find(|said| said.state == "blocked") {
                    Some(blocked) => super::Said { state: "blocked", reason: blocked.reason, note: format!("{}; {count}", blocked.note) },
                    None => super::Said { state: "working", reason: None, note: count.to_string() },
                })
            }
        }
    }

    /// While runs are in motion the state is theirs. The loop adds to the runs' words how many plans wait for
    /// an answer and how many approved plans wait their turn ("...; 1 plan waits for an answer; 1 plan is next");
    /// when none do any more, the runs' own words are given back. What the loop has not added, it leaves alone.
    pub(super) fn say_motion_note(&self, words: super::Said, waiting: usize, next: usize, resting: usize) {
        let mut note = clean(&words.note);
        if waiting > 0 {
            note = cleaned!("{note}; {}", text::plans_wait_text(waiting));
        }
        if next > 0 {
            note = cleaned!("{note}; {}", text::plans_next_text(next));
        }
        // The runs that rest on a question they asked and wait for its answer.
        if resting > 0 {
            note = cleaned!("{note}; {}", text::runs_wait_text(resting));
        }
        // A run that waits for room on this Mac before it starts beside another.
        let room = self.room_waiting_now();
        if let Some(why) = &room {
            note = cleaned!("{note}; {}", text::room_wait_note(why));
        }
        // With more than one place the loop OWNS the agent's state (the runs' links do not set it), so what it says is always its own.
        let added = waiting > 0 || next > 0 || resting > 0 || room.is_some() || self.places() > 1;
        let desired = note.clip(NOTE_MAX);
        let want = (words.state.to_string(), desired.to_string());
        {
            let told = locked(&self.motion.told);
            // Nothing of the loop's to take back: the runs' own words stand.
            if !added && told.is_none() || told.as_ref() == Some(&want) {
                return;
            }
            // The loop's own state that the agent already has is not sent again.
            if self.places() > 1 && locked(&self.agent_told).as_ref() == Some(&want) {
                return;
            }
        }
        self.agent_send(words.state, words.reason, &desired, None, None);
        // Remembered only after Nanika took it (`agent_send` remembers what it was given then).
        let given = locked(&self.agent_told).clone();
        if given.as_ref() == Some(&want) {
            *locked(&self.motion.told) = if added { Some(want) } else { None };
        }
    }
}

/// What a panic said, in a line.
fn panic_words(payload: &(dyn std::any::Any + Send)) -> String {
    let said = payload.downcast_ref::<&str>().map(|text| (*text).to_string()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_else(|| "no words".to_string());
    said.lines().next().unwrap_or_default().chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_that_was_handed_back_with_no_run_in_motion_does_not_shorten_a_wait() {
        let (motion, _workers) = Motion::new(1);
        motion.end_sent();
        assert!(!motion.ends_the_wait(false), "nothing is in motion: nothing is to be taken, so the loop waits its time");
        assert!(motion.ends_the_wait(true), "a run in motion that handed its end back ends the wait at once");
        motion.end_taken();
        assert!(!motion.ends_the_wait(true), "once the end is taken the wait is a wait again");
    }

    #[test]
    fn runs_in_motion_a_look_that_takes_nothing_leaves_the_wake_up_of_an_end_on_its_way_and_each_end_is_counted_once() {
        let (motion, _workers) = Motion::new(2);
        // The run's thread hands its end back. A turn of the loop that looks at the places and takes nothing (the end was not
        // there when it looked) must change nothing: the next wait still ends at once. (With the old flag, cleared at the top of the
        // look, that wait slept a whole poll interval.)
        motion.end_sent();
        let before = (motion.ends_sent.load(Ordering::SeqCst), motion.ends_taken.load(Ordering::SeqCst));
        assert!(motion.ends_the_wait(true), "an end is waiting to be taken");
        assert_eq!((motion.ends_sent.load(Ordering::SeqCst), motion.ends_taken.load(Ordering::SeqCst)), before, "asking changes nothing");
        // Two places, two ends: taking one leaves the other's wake-up.
        motion.end_sent();
        motion.end_taken();
        assert!(motion.ends_the_wait(true), "the second run's end is still to be taken");
        motion.end_taken();
        assert!(!motion.ends_the_wait(true));
        // The loop took an end a moment before its thread counted it: the counting then makes no wake-up of its own.
        motion.end_taken();
        motion.end_sent();
        assert!(!motion.ends_the_wait(true), "an end that was taken before it was counted is not an end to take");
    }

    #[test]
    fn runs_in_motion_the_mac_holds_a_start_back_at_warning_or_worse_and_under_the_disk_floor_and_a_reading_it_cannot_take_is_fine() {
        assert_eq!(room_reason("normal", Some(500), 40), None);
        assert_eq!(room_reason("warning", Some(500), 40).as_deref(), Some("memory pressure is warning"));
        assert_eq!(room_reason("critical", Some(500), 40).as_deref(), Some("memory pressure is critical"));
        assert_eq!(room_reason("normal", Some(39), 40).as_deref(), Some("free disk is 39 GB, under the 40 GB floor"));
        assert_eq!(room_reason("normal", Some(40), 40), None, "at the floor is not under it");
        assert_eq!(room_reason("normal", Some(1), 0), None, "a floor of 0 is no floor");
        assert_eq!(room_reason("unknown", None, 40), None, "a reading that cannot be taken counts as fine");
    }

    #[test]
    fn runs_in_motion_a_motion_has_as_many_places_as_it_is_asked_for_and_never_fewer_than_one() {
        let (motion, workers) = Motion::new(3);
        assert_eq!((motion.slots.len(), workers.len()), (3, 3));
        let (motion, workers) = Motion::new(0);
        assert_eq!((motion.slots.len(), workers.len()), (1, 1));
    }
}
