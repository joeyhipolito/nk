//! nk-room: one limit on heavy work for the whole Mac.
//!
//! A heavy job (a build, a test suite, a release pipeline, a mission's CHECK command) asks for
//! **room**, waits its turn without anybody being told, and runs. Room is a number of slots,
//! one by default. A slot is a file that is locked for as long as its holder lives
//! (`nk_proc::HeldLock`), so the system frees it when the holder dies however it dies, and it
//! can never be handed out twice. Waiters take a ticket and are served in the order they came.
//! Before a waiter takes a free slot it reads the Mac's memory pressure and free disk
//! ([`Signals`]); at warning or worse, or under the disk floor, it waits. What already runs is
//! never stopped for it.
//!
//! The call is [`Room::acquire`]: it blocks, polling every 250 ms, and returns a [`Held`] that
//! says what happened and gives the slot back when dropped. It cannot wait for ever: after the
//! wait limit the job is run anyway, because a run is never lost to a slot. A job that holds room
//! starts its children with `NK_ROOM_HELD=1`, and a waiter that finds it set passes straight
//! through, so nothing waits on itself.
//!
//! **A run is never lost to the room either.** A fault of the room itself (its folder cannot be
//! made, a ticket or a slot file cannot be used, the disk is full, there is no home folder) is not
//! an error of the job: the job gets [`How::WithoutRoom`] with the reason, and runs. Only two
//! things stop a job: settings the room refuses (`room.json` that says something wrong, a
//! `FaultKind::Invalid`, with the key named) and a cancel.
//!
//! This crate writes no events. A wait that was long enough to matter is handed over as a
//! [`WaitNote`] on the calling thread ([`record_wait_note`], [`take_wait_notes`]), for the engine
//! to write on the phase.
#![forbid(unsafe_code)]
// Tests may unwrap and panic on a failed expectation.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod files;
mod guard;
mod ledger;
mod light;
mod settings;
mod signals;
mod status;

pub use light::{DEFAULT_LIGHT_PROGRAMS, default_light_programs, is_light, program_words};
pub use settings::{FILE as SETTINGS_FILE, MAX_DISK_GB, MAX_SIGNAL_WAIT_SECS, MAX_SLOTS, MAX_WAIT_SECS, Settings};
pub use signals::{FixedSignals, GIB, MacSignals, Pressure, READ_LIMIT, Signals};
pub use status::{SlotStatus, Status, WaiterStatus};

use files::{SlotTry, Ticket, Who};
use guard::SlotGuard;
use nk_core::{CancelToken, Fault, FaultKind, Outcome, now_ms};
use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The variable a holder's children are started with. A waiter that finds it set passes straight
/// through and takes nothing.
pub const HELD_VAR: &str = "NK_ROOM_HELD";
/// The off switch: with `NK_ROOM=off` every waiter runs at once and takes nothing.
pub const OFF_VAR: &str = "NK_ROOM";
/// Where the room's folder is, when it is not `~/.alluka/engine/room`.
pub const DIR_VAR: &str = "NK_ROOM_DIR";
/// `NK_ROOM_SIGNALS=fixed` reads a Mac that is always calm instead of the real one ([`FixedSignals`]).
/// Only for tests of the real program; not documented for people.
pub const SIGNALS_VAR: &str = "NK_ROOM_SIGNALS";

/// How often a waiter looks again.
const POLL: Duration = Duration::from_millis(250);
/// How often a waiter says that it is still waiting.
const REPORT_EVERY: Duration = Duration::from_secs(60);
/// A wait longer than this is written on the phase.
const NOTE_AFTER: Duration = Duration::from_secs(5);
/// How finely a sleep is cut, so that a cancel is seen at once.
const SLICE: Duration = Duration::from_millis(10);
/// The Mac's signals are read at most this often while a waiter is held back by them.
const SIGNAL_EVERY: Duration = Duration::from_secs(2);
/// A waiter that is behind others looks at who holds the slots this often (a look takes nothing).
const HOLDER_LOOK: Duration = Duration::from_secs(1);
/// A ticket its waiter has not touched for this long is passed over when counting who is ahead.
const TICKET_STALE: Duration = Duration::from_secs(30);
/// How often a holder looks whether its slot's file is still the one the name leads to.
const WATCH_EVERY: Duration = Duration::from_secs(1);

/// Whether the room is switched off and whether this process is already a holder's child, as the
/// environment says. Kept apart from the process's environment so that a test (and a caller that
/// holds its own) can say it without changing it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoomEnv {
    /// `NK_ROOM_HELD` is set: a holder started this process, so it passes straight through.
    pub held: bool,
    /// `NK_ROOM=off`: nobody waits and nobody takes a slot.
    pub off: bool,
}

impl RoomEnv {
    /// What this process's environment says.
    pub fn from_process() -> RoomEnv {
        RoomEnv::from_vars(&|name| std::env::var(name).ok())
    }

    /// What the variables `get` gives say: `NK_ROOM_HELD` is set to anything but empty or `0`;
    /// `NK_ROOM` is `off`, in any case.
    pub fn from_vars(get: &dyn Fn(&str) -> Option<String>) -> RoomEnv {
        let held = get(HELD_VAR).is_some_and(|v| !v.is_empty() && v != "0");
        let off = get(OFF_VAR).is_some_and(|v| v.eq_ignore_ascii_case("off"));
        RoomEnv { held, off }
    }
}

/// Where the room says what it must say while no command is there to say it (a holder's slot file
/// that was deleted). Stderr unless a caller chose another.
#[derive(Clone)]
pub(crate) struct NoticeFn(Arc<dyn Fn(&str) + Send + Sync>);

pub(crate) type Notice = Arc<dyn Fn(&str) + Send + Sync>;

impl std::fmt::Debug for NoticeFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Notice")
    }
}

/// One Mac's room. Cheap to clone; clones share the same folder and the same way of reading the
/// Mac. Nothing is read or made until a job asks for room.
#[derive(Clone, Debug)]
pub struct Room {
    /// The room's folder, or why it cannot be found.
    dir: Result<PathBuf, String>,
    signals: Arc<dyn Signals>,
    env: RoomEnv,
    poll: Duration,
    report_every: Duration,
    note_after: Duration,
    signal_every: Duration,
    ticket_stale: Duration,
    watch_every: Duration,
    notice: NoticeFn,
    /// Overrides the settings' wait limit (`--wait-secs`).
    wait_limit: Option<Duration>,
    /// Overrides the settings' `signal_wait_secs` (for tests, which cannot wait whole seconds).
    signal_wait: Option<Duration>,
}

impl Room {
    /// The room this process is meant to use: `NK_ROOM_DIR`, else `~/.alluka/engine/room`, read
    /// through the real Mac's signals, with the off switch and the holder's variable as the
    /// environment says. When no folder can be found the room still exists and says so when it is asked
    /// for room (the job then runs without room and the note says why).
    pub fn from_env() -> Room {
        Room::from_vars(&|name| std::env::var(name).ok())
    }

    /// [`Room::from_env`] for the variables `get` gives instead of this process's own.
    pub fn from_vars(get: &dyn Fn(&str) -> Option<String>) -> Room {
        let given = get(DIR_VAR).filter(|d| !d.is_empty());
        let home = get("HOME").filter(|h| !h.is_empty());
        let dir = match (given, home) {
            (Some(dir), _) => Ok(PathBuf::from(dir)),
            (None, Some(home)) => Ok(Path::new(&home).join(".alluka").join("engine").join("room")),
            (None, None) => Err(format!("cannot find the room's folder: HOME is not set and {DIR_VAR} is not given")),
        };
        let room = Room::new(dir).with_env(RoomEnv::from_vars(get));
        if get(SIGNALS_VAR).is_some_and(|v| v == "fixed") { room.with_signals(Arc::new(FixedSignals)) } else { room }
    }

    /// A room in `dir`, read through the real Mac's signals, whatever this process's environment
    /// says (not off, not a holder's child). For callers and tests that choose their own folder.
    pub fn at(dir: impl Into<PathBuf>) -> Room {
        Room::new(Ok(dir.into()))
    }

    fn new(dir: Result<PathBuf, String>) -> Room {
        Room {
            dir,
            signals: Arc::new(MacSignals),
            env: RoomEnv::default(),
            poll: POLL,
            report_every: REPORT_EVERY,
            note_after: NOTE_AFTER,
            signal_every: SIGNAL_EVERY,
            ticket_stale: TICKET_STALE,
            watch_every: WATCH_EVERY,
            notice: NoticeFn(Arc::new(|line| {
                let _ = writeln!(std::io::stderr(), "{line}");
            })),
            wait_limit: None,
            signal_wait: None,
        }
    }

    /// Reads the Mac through `signals` instead of the real one. For tests.
    #[must_use]
    pub fn with_signals(mut self, signals: Arc<dyn Signals>) -> Room {
        self.signals = signals;
        self
    }

    /// Takes the off switch and the holder's variable from `env`.
    #[must_use]
    pub fn with_env(mut self, env: RoomEnv) -> Room {
        self.env = env;
        self
    }

    /// How often a waiter looks again (250 ms by default).
    #[must_use]
    pub fn with_poll(mut self, poll: Duration) -> Room {
        self.poll = poll;
        self
    }

    /// How often a waiter says that it is still waiting (a minute by default).
    #[must_use]
    pub fn with_report_every(mut self, every: Duration) -> Room {
        self.report_every = every;
        self
    }

    /// How long a wait must last to be written on the phase (5 seconds by default).
    #[must_use]
    pub fn with_note_after(mut self, after: Duration) -> Room {
        self.note_after = after;
        self
    }

    /// The longest a job waits, in place of the settings' `wait_secs` (`--wait-secs`).
    #[must_use]
    pub fn with_wait_limit(mut self, limit: Duration) -> Room {
        self.wait_limit = Some(limit);
        self
    }

    /// How long a waiter that is first in line waits for the Mac's signals before it takes the free
    /// slot anyway, in place of the settings' `signal_wait_secs`. `Duration::ZERO` means a signal
    /// never holds a start back. For tests.
    #[must_use]
    pub fn with_signal_wait_limit(mut self, limit: Duration) -> Room {
        self.signal_wait = Some(limit);
        self
    }

    /// How seldom the Mac's signals are read again while a waiter is held back by them (2 seconds
    /// by default).
    #[must_use]
    pub fn with_signal_every(mut self, every: Duration) -> Room {
        self.signal_every = every;
        self
    }

    /// How long a waiter's ticket may go untouched before the waiters behind it stop counting it
    /// (30 seconds by default).
    #[must_use]
    pub fn with_ticket_stale(mut self, after: Duration) -> Room {
        self.ticket_stale = after;
        self
    }

    /// How often a holder looks whether its slot's file is still the one the name leads to (a
    /// second by default).
    #[must_use]
    pub fn with_watch_every(mut self, every: Duration) -> Room {
        self.watch_every = every;
        self
    }

    /// Says what a holder must say when its slot's file was deleted, in place of a line on stderr.
    #[must_use]
    pub fn with_notice(mut self, say: impl Fn(&str) + Send + Sync + 'static) -> Room {
        self.notice = NoticeFn(Arc::new(say));
        self
    }

    /// Whether the off switch is on.
    pub fn is_off(&self) -> bool {
        self.env.off
    }

    /// Whether this process is a holder's child (`NK_ROOM_HELD`), so that it passes straight through.
    pub fn is_held(&self) -> bool {
        self.env.held
    }

    /// The off switch and the holder's variable this room was given.
    pub fn env(&self) -> RoomEnv {
        self.env
    }

    /// The room's folder, or the plain reason it cannot be found.
    pub fn dir(&self) -> Outcome<&Path> {
        self.dir.as_deref().map_err(|reason| Fault::invalid(reason.clone()))
    }

    /// The room's settings: `room.json`, or the defaults when there is none. A file that is
    /// wrong is a fault that names the key, never a silent fall back to the defaults.
    pub fn settings(&self) -> Outcome<Settings> {
        Settings::load(self.dir()?)
    }

    /// Whether `command` (the text of a shell command) is light by the room's settings: every program it starts is in the
    /// list of light programs, which is `light_programs` in `room.json` or the default. A light check takes no room. Settings that
    /// cannot be read or are refused make the answer "no": a command is heavy whenever the room cannot tell, and a heavy job meets the
    /// refusal when it asks for room.
    pub fn is_light(&self, command: &str) -> bool {
        match self.settings() {
            Ok(settings) => is_light(command, &settings.light()),
            Err(_) => false,
        }
    }

    /// Waits for room for a job called `name` that works in the current folder, and returns what
    /// it got. Says nothing while it waits (see [`Room::acquire_in`]).
    pub fn acquire(&self, name: &str, cancel: &CancelToken) -> Outcome<Held> {
        let folder = std::env::current_dir().unwrap_or_default();
        self.acquire_in(name, &folder, cancel, &mut |_| {})
    }

    /// Waits for room for a job called `name` that works in `folder`.
    ///
    /// - A holder's child (`NK_ROOM_HELD`) and an off room return at once, taking nothing.
    /// - Otherwise the job joins the line, and takes a slot when it is the oldest waiter that is
    ///   still alive, a slot is free, and the Mac's signals are fine. Meanwhile `on_wait` is called
    ///   with what is being waited for: at the start, and every `report_every` after.
    /// - After the wait limit the job takes a free slot if there is one (despite the Mac's signals,
    ///   [`How::Despite`]), and otherwise gets [`How::WithoutRoom`]. Either way it runs.
    /// - A fault of the room itself gives [`How::WithoutRoom`] with the reason, at once.
    ///
    /// Faults: settings that are refused (`FaultKind::Invalid`, naming the key), and a cancel
    /// (`Cancelled`), which ends a wait within a few milliseconds.
    pub fn acquire_in(&self, name: &str, folder: &Path, cancel: &CancelToken, on_wait: &mut dyn FnMut(&Waiting)) -> Outcome<Held> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if self.env.held {
            return Ok(Held::plain(How::PassedThrough, self.note_after));
        }
        if self.env.off {
            return Ok(Held::plain(How::Off, self.note_after));
        }
        let dir = match self.dir() {
            Ok(dir) => dir,
            Err(fault) => return Ok(self.unusable(&fault.message)),
        };
        let settings = match Settings::load(dir) {
            Ok(settings) => settings,
            // Settings the room refuses are the one thing that stops a job (with the key named).
            Err(fault) if fault.kind == FaultKind::Invalid => return Err(fault),
            Err(fault) => return Ok(self.unusable(&fault.message)),
        };
        let limit = self.wait_limit.unwrap_or(Duration::from_secs(settings.wait_secs));
        let signal_wait = self.signal_wait.unwrap_or(Duration::from_secs(settings.signal_wait_secs));
        let who = Who { pid: std::process::id(), name: clean(name), folder: folder.display().to_string(), at_ms: now_ms() };
        let began = Instant::now();
        let ticket = match Ticket::create(dir, &who) {
            Ok(ticket) => ticket,
            Err(fault) => return Ok(self.unusable(&fault.message)),
        };
        let mut last_report: Option<Instant> = None;
        // What the last look found in the way, in the words of a note: "held by X; 2 ahead in the line".
        let mut because: Option<String> = None;
        let mut holder: Option<Holder> = None;
        let mut holder_looked: Option<Instant> = None;
        let mut signals_read: Option<(Instant, Option<String>)> = None;
        // When this waiter first found a free slot at the front of the line: the Mac's signals may hold a start back for
        // `signal_wait` counted from here, and no longer.
        let mut free_since: Option<Instant> = None;
        loop {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            // The ticket says that this waiter is still here.
            ticket.touch();
            let ahead = ticket.ahead(dir, self.ticket_stale);
            let at_limit = began.elapsed() >= limit;
            let mut held_back = None;
            if ahead == 0 || at_limit {
                match files::try_slots(dir, settings.heavy_slots) {
                    SlotTry::Taken(index, lock) => {
                        // At the front of the line the Mac's signals decide, but for `signal_wait` at most (0: never);
                        // at the limit, behind others, the line does.
                        let since = *free_since.get_or_insert_with(Instant::now);
                        let reason = if ahead > 0 {
                            Some(format!("{ahead} ahead in the line"))
                        } else if signal_wait.is_zero() {
                            None
                        } else {
                            self.held_back_now(&settings, &mut signals_read)
                        };
                        match reason {
                            None => return Ok(self.granted(dir, index, lock, &who, ticket, how_long(began, because, How::Granted, self.note_after))),
                            Some(reason) if at_limit || (ahead == 0 && since.elapsed() >= signal_wait) => {
                                // Its last word: it did not wait for what held it back, and says so.
                                let waited = began.elapsed();
                                on_wait(&Waiting { waited, holder: None, ahead, held_back: None, despite: Some(reason.clone()) });
                                let how = How::Despite { reason: reason.clone(), signal: ahead == 0 };
                                return Ok(self.granted(dir, index, lock, &who, ticket, how_long(began, Some(reason), how, self.note_after)));
                            }
                            Some(reason) => {
                                drop(lock);
                                held_back = Some(reason);
                                holder = None;
                            }
                        }
                    }
                    SlotTry::Full(holders) => {
                        // The slot is really held: the time a signal may hold a start back is counted from the next free look.
                        free_since = None;
                        holder = holders.into_iter().next().map(|who| Holder::from(who.as_ref()));
                    }
                    SlotTry::Unusable(why) => return Ok(self.unusable(&why)),
                }
            } else if holder_looked.is_none_or(|at| at.elapsed() >= HOLDER_LOOK) {
                // Behind others: only a look at who holds the slots, now and then (a look takes nothing).
                holder_looked = Some(Instant::now());
                holder = files::held_by(dir, settings.heavy_slots).into_iter().next().map(|who| Holder::from(who.as_ref()));
            }
            let mut parts = Vec::new();
            if let Some(holder) = &holder {
                parts.push(format!("held by {}", holder.name));
            }
            if ahead > 0 {
                parts.push(format!("{ahead} ahead in the line"));
            }
            if let Some(reason) = &held_back {
                parts.push(reason.clone());
            }
            if !parts.is_empty() {
                because = Some(parts.join("; "));
            }
            let waited = began.elapsed();
            if at_limit {
                let held_by = because.clone().unwrap_or_else(|| "nobody that could be found".to_string());
                let ledger = Some(Ledgered { room: dir.to_path_buf(), name: who.name.clone(), pid: who.pid, start_ms: now_ms() });
                return Ok(Held { how: How::WithoutRoom { held_by }, waited, because, note_after: self.note_after, slot: None, slot_index: None, ledger });
            }
            if last_report.is_none_or(|at| at.elapsed() >= self.report_every) {
                last_report = Some(Instant::now());
                on_wait(&Waiting { waited, holder: holder.clone(), ahead, held_back, despite: None });
            }
            sleep_unless_cancelled(self.poll, cancel);
        }
    }

    /// A job that runs without room because the room itself cannot be used: it waited for nothing,
    /// and the note says why.
    fn unusable(&self, why: &str) -> Held {
        let how = How::WithoutRoom { held_by: format!("the room could not be used: {why}") };
        Held { how, waited: Duration::ZERO, because: None, note_after: self.note_after, slot: None, slot_index: None, ledger: None }
    }

    /// The slot is the job's: it is written down who has it, from now, and watched.
    fn granted(&self, dir: &Path, index: u32, lock: nk_proc::HeldLock, who: &Who, ticket: Ticket, mut held: Held) -> Held {
        // The slot says when its holder got it, not when it began to wait.
        let given = Who { at_ms: now_ms(), ..who.clone() };
        let path = files::slot_path(dir, index);
        files::write_who(&path, &given);
        drop(ticket);
        let notice = self.notice.0.clone();
        held.ledger = Some(Ledgered { room: dir.to_path_buf(), name: given.name.clone(), pid: given.pid, start_ms: given.at_ms });
        held.slot_index = Some(index);
        held.slot = Some(SlotGuard::start(lock, path, given, self.watch_every, notice));
        held
    }

    /// Why a waiter that could take a free slot must not: the Mac's memory pressure is warning or
    /// worse, or the home volume has less free than the floor. `None` means go ahead. A reading
    /// that cannot be taken counts as fine. A reason is kept for `signal_every`, so that a waiter
    /// that is held back does not read the Mac at every look.
    fn held_back_now(&self, settings: &Settings, read: &mut Option<(Instant, Option<String>)>) -> Option<String> {
        if let Some((at, Some(reason))) = read
            && at.elapsed() < self.signal_every
        {
            return Some(reason.clone());
        }
        let reason = self.hold_back(settings);
        *read = Some((Instant::now(), reason.clone()));
        reason
    }

    /// The Mac's signals, once: see [`Room::held_back_now`].
    fn hold_back(&self, settings: &Settings) -> Option<String> {
        if let Some(pressure) = self.signals.memory_pressure()
            && pressure != Pressure::Normal
        {
            return Some(format!("memory pressure is {}", pressure.word()));
        }
        let floor = settings.min_free_disk_gb;
        if floor > 0
            && let Some(free) = self.signals.free_disk_bytes()
            && free < floor.saturating_mul(GIB)
        {
            return Some(format!("free disk is {} GB, under the {floor} GB floor", status::whole_gb(free)));
        }
        None
    }

    /// The slots, the waiters in order, and the Mac's signals, in one look. It never waits, never
    /// takes a slot (a free slot is tried and given back at once) and removes nothing. Refuses, like
    /// a job would, when the settings are wrong.
    pub fn status(&self) -> Outcome<Status> {
        let dir = self.dir()?;
        let settings = self.settings()?;
        let now = now_ms();
        let slots = (0..settings.heavy_slots)
            .map(|slot| match files::look_at_slot(dir, slot) {
                files::SlotLook::Free => SlotStatus { slot, free: true, name: None, pid: None, folder: None, since_ms: None, held_secs: None },
                files::SlotLook::Held(who) => SlotStatus {
                    slot,
                    free: false,
                    name: Some(who.as_ref().map_or_else(|| "someone".to_string(), Who::shown)),
                    pid: who.as_ref().map(|w| w.pid),
                    folder: who.as_ref().map(|w| w.folder.clone()),
                    since_ms: who.as_ref().map(|w| w.at_ms).filter(|at| *at > 0),
                    held_secs: who.as_ref().filter(|w| w.at_ms > 0).map(|w| now.saturating_sub(w.at_ms) / 1000),
                },
            })
            .collect();
        let waiters = files::live_waiters(dir)
            .into_iter()
            .enumerate()
            .map(|(i, who)| WaiterStatus {
                position: i as u32 + 1,
                name: who.shown(),
                pid: who.pid,
                folder: who.folder.clone(),
                since_ms: who.at_ms,
                waited_secs: now.saturating_sub(who.at_ms) / 1000,
            })
            .collect();
        Ok(Status {
            room_dir: dir.display().to_string(),
            enabled: !self.env.off,
            heavy_slots: settings.heavy_slots,
            wait_secs: settings.wait_secs,
            min_free_disk_gb: settings.min_free_disk_gb,
            signal_wait_secs: settings.signal_wait_secs,
            slots,
            waiters,
            memory_pressure: self.signals.memory_pressure().map_or("unknown", Pressure::word).to_string(),
            swap_used_mb: self.signals.swap_used_bytes().map(|b| b / (1024 * 1024)),
            free_disk_gb: self.signals.free_disk_bytes().map(status::whole_gb),
        })
    }
}

/// A `Held` that has not got its slot guard yet, with the wait so far.
fn how_long(began: Instant, because: Option<String>, how: How, note_after: Duration) -> Held {
    Held { how, waited: began.elapsed(), because, note_after, slot: None, slot_index: None, ledger: None }
}

/// What a job got when it asked for room. It holds the slot until it is dropped.
#[derive(Debug)]
pub struct Held {
    how: How,
    waited: Duration,
    because: Option<String>,
    note_after: Duration,
    /// The slot's lock, and the thread that watches its file; dropping it gives the slot back.
    slot: Option<SlotGuard>,
    /// The slot's number, for the ledger.
    slot_index: Option<u32>,
    /// What the ledger gets when this is dropped (`None` for a job that took nothing).
    ledger: Option<Ledgered>,
}

/// What a `Held` knows for its line in the ledger.
#[derive(Debug)]
struct Ledgered {
    room: PathBuf,
    name: String,
    pid: u32,
    start_ms: u64,
}

impl Drop for Held {
    fn drop(&mut self) {
        let Some(l) = self.ledger.take() else { return };
        let how = match &self.how {
            How::Granted => "granted",
            How::Despite { .. } => "despite",
            How::WithoutRoom { .. } => "without_room",
            How::PassedThrough | How::Off => return,
        };
        // The slot is given back first, so a waiter is not held up by the ledger.
        drop(self.slot.take());
        let entry = ledger::Entry {
            name: l.name,
            slot: self.slot_index,
            how,
            waited_ms: u64::try_from(self.waited.as_millis()).unwrap_or(u64::MAX),
            start_ms: l.start_ms,
            end_ms: now_ms().max(l.start_ms),
            pid: l.pid,
        };
        ledger::append(&l.room, &entry);
    }
}

/// How a job came by its room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum How {
    /// A slot is held, after waiting for it (`Held::waited`, which is near zero when it was free).
    Granted,
    /// `NK_ROOM_HELD` was set, so a holder already has room for this job. Nothing was taken.
    PassedThrough,
    /// `NK_ROOM=off`. Nothing was taken.
    Off,
    /// The job runs and holds no slot: the wait limit passed and every slot was held, or the room
    /// itself could not be used. `held_by` says what was in the way: who held the slot, the waiters
    /// ahead, the Mac's signal, or the fault of the room (`the room could not be used: ...`).
    WithoutRoom { held_by: String },
    /// The wait limit passed and a slot was free, which the job took although something held it
    /// back: `reason` is the Mac's signal (`memory pressure is warning`, `signal` is true) or the
    /// waiters ahead (`2 ahead in the line`, `signal` is false). A slot is held.
    Despite { reason: String, signal: bool },
}

impl Held {
    fn plain(how: How, note_after: Duration) -> Held {
        Held { how, waited: Duration::ZERO, because: None, note_after, slot: None, slot_index: None, ledger: None }
    }

    /// How the job came by its room.
    pub fn how(&self) -> &How {
        &self.how
    }

    /// How long the job waited.
    pub fn waited(&self) -> Duration {
        self.waited
    }

    /// Whether a slot is held (and is given back when this is dropped).
    pub fn holds_a_slot(&self) -> bool {
        self.slot.is_some()
    }

    /// What is worth writing on the phase: a wait of more than 5 seconds, a job that ran
    /// without room, and a job that took a slot despite the Mac's signals. `None` for a short
    /// wait, which leaves no trace.
    pub fn note(&self) -> Option<WaitNote> {
        let waited = human(self.waited.as_secs());
        let cause = self.because.as_ref().map(|c| format!(" ({c})")).unwrap_or_default();
        match &self.how {
            How::WithoutRoom { held_by } => Some(WaitNote {
                without_room: true,
                text: format!("waited {waited} for room on this Mac ({held_by}), then ran without it"),
            }),
            How::Despite { reason, signal: true } => Some(WaitNote { without_room: true, text: format!("waited {waited} for room on this Mac, ran despite: {reason}") }),
            How::Despite { reason, signal: false } => {
                Some(WaitNote { without_room: true, text: format!("waited {waited} for room on this Mac ({reason}), then took the free slot at the wait limit") })
            }
            How::Granted if self.waited > self.note_after => Some(WaitNote { without_room: false, text: format!("waited {waited} for room on this Mac{cause}") }),
            _ => None,
        }
    }
}

/// A wait worth writing on a phase of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitNote {
    /// The job ran without room, or took a slot despite the Mac's signals (a warning); otherwise it
    /// waited and then got room (information).
    pub without_room: bool,
    /// `waited 2m 10s for room on this Mac (held by <name>)`, and for a job that ran anyway,
    /// `waited 1h 0m 0s for room on this Mac (<who or what was in the way>), then ran without it`
    /// (or `then ran despite the Mac's signals` when it took a free slot at the limit).
    pub text: String,
}

thread_local! {
    static NOTES: RefCell<Vec<WaitNote>> = const { RefCell::new(Vec::new()) };
}

/// Leaves a note for the engine. The checker calls this on the thread that is running a check,
/// and the engine takes the notes on that same thread right after (see [`take_wait_notes`]).
/// (The `Checker` trait of `nk-core` has no way to hand a note back, and it is frozen.)
pub fn record_wait_note(note: WaitNote) {
    NOTES.with(|notes| notes.borrow_mut().push(note));
}

/// Takes every note left on this thread since the last call.
pub fn take_wait_notes() -> Vec<WaitNote> {
    NOTES.with(|notes| std::mem::take(&mut *notes.borrow_mut()))
}

/// Who holds a slot, as a waiter saw them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub name: String,
    /// How long they have had it, when the slot's file says.
    pub held: Option<Duration>,
}

impl Holder {
    /// What a slot file says about the holder (`None`: held, but the file is not readable).
    fn from(who: Option<&Who>) -> Holder {
        match who {
            Some(who) => Holder {
                name: who.shown(),
                held: (who.at_ms > 0).then_some(Duration::from_millis(now_ms().saturating_sub(who.at_ms))),
            },
            None => Holder { name: "someone".to_string(), held: None },
        }
    }
}

/// What a waiter is waiting for, at the moment it says so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    /// How long it has waited.
    pub waited: Duration,
    /// Who has the slot, when the last look found it held.
    pub holder: Option<Holder>,
    /// How many live waiters are ahead of it.
    pub ahead: usize,
    /// Why it did not take a free slot: the Mac's memory pressure or disk.
    pub held_back: Option<String>,
    /// Set in the last print of a waiter that stopped waiting for what held it back and took the slot
    /// anyway: what it ran despite (`memory pressure is warning`).
    pub despite: Option<String>,
}

impl std::fmt::Display for Waiting {
    /// `waiting for room on this Mac: <holder's name> has it (4m 10s); 2 ahead of this`, with the
    /// Mac's reason (`memory pressure is warning`) when that is what holds it back. The holder
    /// comes first and the line after it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(reason) = &self.despite {
            return write!(f, "no longer waiting for room on this Mac: ran despite: {reason}");
        }
        let mut parts = Vec::new();
        if let Some(holder) = &self.holder {
            match holder.held {
                Some(held) => parts.push(format!("{} has it ({})", holder.name, human(held.as_secs()))),
                None => parts.push(format!("{} has it", holder.name)),
            }
        }
        if self.ahead > 0 {
            parts.push(format!("{} ahead of this", self.ahead));
        }
        if let Some(reason) = &self.held_back {
            parts.push(reason.clone());
        }
        if parts.is_empty() {
            write!(f, "waiting for room on this Mac")
        } else {
            write!(f, "waiting for room on this Mac: {}", parts.join("; "))
        }
    }
}

/// `45s`, `4m 10s`, `1h 2m 3s`.
pub fn human(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m {}s", secs / 3600, secs % 3600 / 60, secs % 60),
    }
}

/// A name that can go on one line: control characters become spaces, and it is cut at 80 characters.
fn clean(name: &str) -> String {
    let cleaned: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() { "unnamed".to_string() } else { trimmed.chars().take(80).collect() }
}

fn cancelled() -> Fault {
    Fault::new(FaultKind::Cancelled, "waiting for room was cancelled")
}

/// Sleeps for `total`, in short slices, and stops early when `cancel` trips.
fn sleep_unless_cancelled(total: Duration, cancel: &CancelToken) {
    let end = Instant::now() + total;
    loop {
        let now = Instant::now();
        if now >= end || cancel.is_cancelled() {
            return;
        }
        std::thread::sleep(SLICE.min(end - now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_said_the_way_the_waiting_line_says_them() {
        assert_eq!(human(0), "0s");
        assert_eq!(human(59), "59s");
        assert_eq!(human(250), "4m 10s");
        assert_eq!(human(3723), "1h 2m 3s");
    }

    #[test]
    fn the_waiting_line_names_the_holder_the_line_and_the_macs_reason() {
        let waiting = Waiting {
            waited: Duration::from_secs(1),
            holder: Some(Holder { name: "lane-a".into(), held: Some(Duration::from_secs(250)) }),
            ahead: 2,
            held_back: None,
            despite: None,
        };
        assert_eq!(waiting.to_string(), "waiting for room on this Mac: lane-a has it (4m 10s); 2 ahead of this");
        let pressed = Waiting { waited: Duration::ZERO, holder: None, ahead: 0, held_back: Some("memory pressure is warning".into()), despite: None };
        assert_eq!(pressed.to_string(), "waiting for room on this Mac: memory pressure is warning");
        let unknown = Waiting { waited: Duration::ZERO, holder: Some(Holder { name: "process 42".into(), held: None }), ahead: 0, held_back: None, despite: None };
        assert_eq!(unknown.to_string(), "waiting for room on this Mac: process 42 has it");
        let last = Waiting { waited: Duration::ZERO, holder: None, ahead: 0, held_back: None, despite: Some("memory pressure is warning".into()) };
        assert_eq!(last.to_string(), "no longer waiting for room on this Mac: ran despite: memory pressure is warning");
    }

    #[test]
    fn a_name_goes_on_one_line() {
        assert_eq!(clean("a\nb\tc"), "a b c");
        assert_eq!(clean("   "), "unnamed");
        assert_eq!(clean(&"x".repeat(200)).chars().count(), 80);
    }

    #[test]
    fn notes_left_on_a_thread_are_taken_once_and_only_on_that_thread() {
        let _ = take_wait_notes();
        record_wait_note(WaitNote { without_room: false, text: "a".into() });
        let other = std::thread::spawn(take_wait_notes).join().unwrap_or_default();
        assert!(other.is_empty(), "another thread sees none of them");
        assert_eq!(take_wait_notes().len(), 1);
        assert!(take_wait_notes().is_empty(), "taken means gone");
    }

    fn vars<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_string())
    }

    #[test]
    fn the_off_switch_is_nk_room_off_in_any_case_and_nothing_else() {
        for yes in ["off", "OFF", "Off"] {
            assert!(RoomEnv::from_vars(&vars(&[("NK_ROOM", yes)])).off, "{yes} is off");
        }
        for no in ["on", "", "0", "1", "offline", "false"] {
            assert!(!RoomEnv::from_vars(&vars(&[("NK_ROOM", no)])).off, "{no:?} is not off");
        }
        assert!(!RoomEnv::from_vars(&vars(&[])).off, "not set is on");
    }

    #[test]
    fn a_holders_variable_is_anything_but_empty_or_zero() {
        for yes in ["1", "yes", "true"] {
            assert!(RoomEnv::from_vars(&vars(&[("NK_ROOM_HELD", yes)])).held, "{yes} is held");
        }
        for no in ["", "0"] {
            assert!(!RoomEnv::from_vars(&vars(&[("NK_ROOM_HELD", no)])).held, "{no:?} is not held");
        }
        assert!(!RoomEnv::from_vars(&vars(&[])).held);
    }

    #[test]
    fn the_room_is_found_from_the_variables_it_is_given() {
        let given = Room::from_vars(&vars(&[("NK_ROOM_DIR", "/r"), ("HOME", "/h")]));
        assert_eq!(given.dir().unwrap(), Path::new("/r"), "NK_ROOM_DIR wins");
        let home = Room::from_vars(&vars(&[("HOME", "/h")]));
        assert_eq!(home.dir().unwrap(), Path::new("/h/.alluka/engine/room"));
        assert!(Room::from_vars(&vars(&[])).dir().is_err(), "no HOME and no NK_ROOM_DIR: no folder");
    }

    #[test]
    fn with_no_home_the_job_runs_without_room_and_says_why() {
        let room = Room::from_vars(&vars(&[]));
        let held = room.acquire("job", &CancelToken::new()).unwrap();
        assert!(!held.holds_a_slot());
        let How::WithoutRoom { held_by } = held.how() else { panic!("without room: {:?}", held.how()) };
        assert!(held_by.contains("the room could not be used") && held_by.contains("HOME is not set"), "{held_by}");
        let note = held.note().unwrap();
        assert!(note.without_room && note.text.contains("then ran without it"), "{}", note.text);
    }
}
