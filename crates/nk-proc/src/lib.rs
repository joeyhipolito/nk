//! Starting a child program in a session of its own, ending it with everything it started,
//! and holding a lock that dies with its holder.
//!
//! Every program the engine starts (an agent, a check command, git) must be cut off from the
//! terminal `nk` was started in. A child that only leads its own process group still has that
//! terminal as its controlling terminal, and it is a background job there: the moment it, or
//! anything it starts, changes the terminal's settings (`stty` in a shell start-up file is
//! enough), the system stops the whole group and the run hangs with nothing running. That
//! happened on the first run started from a real terminal (2026-11-11): Claude Code's shell
//! ran `stty`, was stopped, and `nk serve` waited on it for ever.
//!
//! A new session has no controlling terminal, so the child cannot be stopped that way and
//! cannot read the person's keys. It also leads a new process group whose id is its own pid,
//! so one signal to `-pid` still reaches it and everything it started.
//!
//! This is the one place in the engine with `unsafe`: Rust's standard library has no safe way
//! to ask for a new session, and the workspace forbids `unsafe` everywhere else.
#![deny(unsafe_op_in_unsafe_fn)]

use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

mod room_support;
pub use room_support::{free_bytes_on, run_shielded};

/// Adds [`OwnSession::own_session`] to [`Command`].
pub trait OwnSession {
    /// The child starts in a session of its own: no controlling terminal, and the leader of a
    /// new process group whose id is the child's pid. Do not also call `process_group`: a
    /// group leader cannot start a session, and the child would fail to start.
    fn own_session(&mut self) -> &mut Command;
}

impl OwnSession for Command {
    fn own_session(&mut self) -> &mut Command {
        // SAFETY: the closure runs in the child between fork and exec, where only
        // async-signal-safe calls are allowed. It calls `setsid` (async-signal-safe by POSIX)
        // and reads `errno`; it allocates nothing, takes no lock and touches no memory shared
        // with the parent. `io::Error::last_os_error` only reads `errno` into a plain value.
        unsafe {
            self.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            })
        }
    }
}

// ------------------------------------------------------------------ ending a plain program at once

/// Ends the process group led by `leader`, and the leader, at once and without reading the
/// process table. For a caller that cannot wait (a program that is itself about to exit) and
/// whose child is a plain program that starts nothing in a session of its own.
pub fn kill_group(leader: u32) {
    let Ok(leader) = i32::try_from(leader) else { return };
    signal_group(leader, libc::SIGKILL);
    signal(leader, libc::SIGKILL);
}

// ------------------------------------------------------------------ what the engine owns

/// The start of the name of the variable that marks what the engine started.
const OWNED_PREFIX: &str = "NK_OWNED_";
/// How many times the list of processes is read while what carries a tag is ended.
const SWEEPS: usize = 8;

/// What the engine knows about a program it started with [`start_owned`]: enough to end it
/// and everything it started, now, or after the engine itself died and was started again.
///
/// A process id is not enough for that. Once a program is gone its number is given to
/// something else, and so is the number of a session or a group it led; a parent that has
/// exited can no longer be followed to its children. So a process is ended only when it is
/// proven to be the engine's, in one of four ways, and it is always named by its number
/// together with its start, never by its number alone:
///
/// 1. it is the program itself: the same number and the same start;
/// 2. it carries the tag: the program is started with a variable in its environment whose
///    name holds `tag`, a number made for this one start, and what it starts inherits the
///    variable, whatever session it moves to and whoever its parent is by then. The system
///    lets another process read this for programs that are not the system's own (an agent,
///    a build, a server under test), and hides it for its own (`/bin/sh`, `sleep`);
/// 3. its parent, in the same listing of processes, is proven;
/// 4. a proven process is, in the same listing, in the same session: the program leads a
///    session of its own, a process can only ever move to a new one, so a session with one
///    of the engine's processes in it was made under the program and all of it is its;
/// 5. it is in the session the program led, while the program has ended and has not been
///    collected by the process that started it: until then the program's number cannot be
///    given to anything else, so that session is certainly still the one it led. This is why
///    a caller ends ([`Watch::end`], [`end_owned`]) before it collects (`wait`), and looks
///    for the end with [`has_ended`], which does not collect.
///
/// What is not found: a system program that cut every tie (two forks and a new session,
/// or an emptied environment and a parent that is gone) between two looks of a [`Watch`],
/// or with no watch at all; anything, while the system's list of processes cannot be read,
/// beyond the program and what a watch had already seen.
///
/// What this rests on, said plainly:
/// - A process id is not given to a new process within the couple of milliseconds of one
///   look, nor in the instant between a last check and a signal. The system hands ids out
///   in order, so that would take about a hundred thousand process starts in that time.
///   Within a look, only processes that were already running when the look began are
///   considered, so every row of it describes processes that ran at the same moment.
/// - Nobody copies a tag into the environment of a program of their own on purpose. A tag is
///   a random number that only the program and what it starts ever see.
/// - This process and the processes it descends from are never ended, whatever a record
///   says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Owned {
    pub pid: u32,
    /// When the program started, as the system has it (on a Mac, microseconds since 1970);
    /// 0 when it could not be read. Compared, never read as a time: with `pid` it tells
    /// whether a process found later is still this program.
    pub started: u64,
    /// The number in the name of the variable that everything it starts inherits.
    pub tag: u64,
}

impl Owned {
    /// The name of the variable that marks what was started under this tag.
    pub fn variable(&self) -> String {
        owned_variable(self.tag)
    }
}

/// What [`end_owned`] and [`Watch::end`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ended {
    /// How many processes were sent the signal that ends them.
    pub ended: usize,
    /// How many were still proven to be the engine's at the last look. 0 means that nothing
    /// that could be found is left; it does not speak for what cannot be found (see [`Owned`]).
    pub left: usize,
    /// Whether the processes could be listed. When they could not, only the program itself
    /// and what a watch had seen were ended, each while it was still the one, and `left`
    /// says nothing.
    pub looked: bool,
}

fn owned_variable(tag: u64) -> String {
    format!("{OWNED_PREFIX}{tag:016x}")
}

/// A number for one start: eight bytes from the system's random source, never 0.
///
/// A caller that writes its starts down gets the tag first, writes it down, and then starts
/// the program with [`start_owned_tagged`]: if it dies between the two, the next engine can
/// still find the program by the tag. [`start_owned`] does both at once for a caller that
/// keeps no record.
pub fn new_tag() -> u64 {
    let mut bytes = [0u8; 8];
    let random = std::fs::File::open("/dev/urandom").and_then(|mut source| source.read_exact(&mut bytes)).is_ok();
    let tag = u64::from_ne_bytes(bytes);
    if random && tag != 0 {
        return tag;
    }
    // No random source: the time and this process's id still make a number nothing else has.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |since| since.as_nanos());
    let now = u64::try_from(now % u128::from(u64::MAX)).unwrap_or(1);
    (now ^ (u64::from(std::process::id()) << 32)) | 1
}

/// Starts `command` in a session of its own, marked as the engine's (see [`Owned`]), under a
/// tag made for it. Do not also call [`OwnSession::own_session`] on it.
pub fn start_owned(command: &mut Command) -> io::Result<(Child, Owned)> {
    start_owned_tagged(command, new_tag())
}

/// [`start_owned`] under a tag the caller already has from [`new_tag`] (and has written
/// down). A tag of 0 is refused: it marks nothing.
///
/// The variable is added to whatever environment the command was given. Variables of the
/// same kind that this process carries itself are passed on as well, also when the command's
/// environment was cleared: an engine that was started by another engine's agent is then
/// still ended, with everything under it, when that agent is.
pub fn start_owned_tagged(command: &mut Command, tag: u64) -> io::Result<(Child, Owned)> {
    if tag == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a tag of 0 marks nothing"));
    }
    for (name, value) in std::env::vars_os() {
        if name.to_string_lossy().starts_with(OWNED_PREFIX) {
            command.env(name, value);
        }
    }
    command.env(owned_variable(tag), "1");
    let child = command.own_session().spawn()?;
    let pid = child.id();
    let started = i32::try_from(pid).ok().and_then(started_of).unwrap_or(0);
    Ok((child, Owned { pid, started, tag }))
}

/// Ends a program that was started with [`start_owned`], and everything that is proven to
/// be its (see [`Owned`]), whether or not the program itself is still there. Call it before
/// the program is collected (`wait`): see the fifth proof. Safe to call
/// long after, by another process, with an [`Owned`] read back from a log. A record with no
/// process id or no start (0) is one that was written before the program was started: then
/// only the tag is gone by.
///
/// With nothing remembered from while the program ran, this finds the program and what
/// descends from it if it is still there, everything that shows the tag, and what follows
/// from those. What only a [`Watch`] could have seen is not found.
///
/// The caller still reaps the program if it holds its `Child`.
pub fn end_owned(owned: &Owned) -> Ended {
    finish(owned, Vec::new())
}

/// Whether the program has ended. It is not collected by this: its number stays its own
/// until the caller's `wait`, and so does the session it led (see [`Owned`], the fifth
/// proof). Only the process that started the program can ask; anyone else gets `false`.
pub fn has_ended(owned: &Owned) -> bool {
    let pid: libc::id_t = owned.pid;
    if pid <= 1 {
        return false;
    }
    // SAFETY: `siginfo_t` is plain numbers, so all zeroes is a valid value; `waitid` writes
    // into it and touches no other memory. `WNOWAIT` leaves the program to be collected
    // later, `WNOHANG` returns at once when it has not ended.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let asked = unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    // With `WNOHANG`, a program that has not ended leaves the process id in `info` at 0.
    asked == 0 && unsafe { info.si_pid() } != 0
}

/// A process named so that it cannot be mistaken for a later one: its number and its start.
type Known = (i32, u64);

/// The program of `owned` as a [`Known`], when the record has both its number and its start.
fn program_of(owned: &Owned) -> Option<Known> {
    i32::try_from(owned.pid).ok().filter(|&pid| pid > 1 && owned.started != 0).map(|pid| (pid, owned.started))
}

/// Whether `known` still names the process it named: the same number with the same start.
fn still_runs(known: Known) -> bool {
    started_of(known.0) == Some(known.1)
}

/// Ends everything proven to be `owned`'s, starting from the processes in `ours` that a
/// watch saw. The processes are listed, the proofs are followed to their end in that one
/// listing, and what they name is killed; then again ([`SWEEPS`] times at most) until a
/// listing finds nothing, which catches what was being started during the one before. One
/// more look after the last round only counts what is left.
fn finish(owned: &Owned, mut ours: Vec<Known>) -> Ended {
    let variable = owned.variable();
    let own_session = session_of(0);
    let program = program_of(owned);
    let mine = my_line();
    let mut block = Vec::new();
    let mut ended: Vec<Known> = Vec::new();
    let mut left = 0;
    let mut looked = false;
    for sweep in 0..=SWEEPS {
        let Some(look) = Look::take() else { break };
        looked = true;
        look.prove(&mut ours, program, own_session, &still_runs);
        // The fifth proof: the program has ended and is not collected, so its number is still
        // its own and the session it led holds nothing but what it started.
        // (The system tells nothing about a process that has ended, not even its start, so
        // this goes by the one thing that is certain: it is this process's own child, it has
        // ended, and nobody but this process can collect it.)
        // It needs no start: a program that ended at once may never have had one read.
        if has_ended(owned)
            && let Ok(led) = i32::try_from(owned.pid)
            && Some(led) != own_session
        {
            for row in &look.rows {
                if row.session == led && !ours.contains(&row.known()) && !look.mine.contains(&row.pid) {
                    ours.push(row.known());
                }
            }
            look.spread(&mut ours, own_session);
        }
        if owned.tag != 0 {
            for row in &look.rows {
                if !ours.contains(&row.known()) && !look.mine.contains(&row.pid) && carries(row.pid, &variable, &mut block) {
                    ours.push(row.known());
                }
            }
            look.spread(&mut ours, own_session);
        }
        left = ours.len();
        if ours.is_empty() || sweep == SWEEPS {
            break;
        }
        for &known in &ours {
            if kill_known(known, Some(known) == program, &mine) && !ended.contains(&known) {
                ended.push(known);
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !looked {
        // No listing to go by: the program and what a watch saw, each while it is still the one.
        if let Some(program) = program
            && !ours.contains(&program)
        {
            ours.push(program);
        }
        for &known in &ours {
            if kill_known(known, Some(known) == program, &mine) {
                ended.push(known);
            }
        }
        left = 0;
    }
    Ended { ended: ended.len(), left, looked }
}

/// Kills the process `known` names, if it is still that process and is neither this process
/// nor one it descends from. `with_group`: its process group too, at once, so that what
/// shares it starts nothing more (only for the program itself, which leads a group of its
/// own number). Says whether a signal was sent.
fn kill_known(known: Known, with_group: bool, mine: &[i32]) -> bool {
    let (pid, _) = known;
    if pid <= 1 || mine.contains(&pid) || !still_runs(known) {
        return false;
    }
    if with_group {
        signal_group(pid, libc::SIGKILL);
    }
    signal(pid, libc::SIGKILL);
    true
}

/// This process and the processes it descends from, by number, asked for one by one.
fn my_line() -> Vec<i32> {
    let mut line = Vec::new();
    let mut pid = i32::try_from(std::process::id()).unwrap_or(0);
    while pid > 1 && line.len() < 64 && !line.contains(&pid) {
        line.push(pid);
        pid = parent_of(pid).unwrap_or(0);
    }
    line
}

/// One look at the running processes of this user: those that were already running when the
/// look began, so that every row describes processes that ran at the same moment.
struct Look {
    rows: Vec<Listed>,
    /// This process and the processes it descends from: never the engine's to end.
    mine: Vec<i32>,
}

impl Look {
    /// `None` when the system's list cannot be had.
    fn take() -> Option<Look> {
        let began = now_micros();
        let mut rows = processes()?;
        rows.retain(|row| row.started <= began);
        Some(Look { rows, mine: my_line() })
    }

    /// `ours` keeps what still runs (asked for process by process, so that a list with a row
    /// missing forgets nothing), gains the program while it is still the one that was
    /// started, and then everything this look proves from those.
    fn prove(&self, ours: &mut Vec<Known>, program: Option<Known>, own_session: Option<i32>, still_runs: &dyn Fn(Known) -> bool) {
        ours.retain(|&known| !self.mine.contains(&known.0) && still_runs(known));
        if let Some(program) = program
            && !ours.contains(&program)
            && !self.mine.contains(&program.0)
            && still_runs(program)
        {
            ours.push(program);
        }
        self.spread(ours, own_session);
    }

    /// Adds to `ours` every row whose parent is in `ours`, or that shares a session (never
    /// this program's own) with a row in `ours`, until nothing more is added. Never this
    /// process or one it descends from.
    fn spread(&self, ours: &mut Vec<Known>, own_session: Option<i32>) {
        loop {
            let mut grew = false;
            for row in &self.rows {
                if ours.contains(&row.known()) || self.mine.contains(&row.pid) {
                    continue;
                }
                let by_parent = self.rows.iter().any(|parent| parent.pid == row.parent && ours.contains(&parent.known()));
                let by_session = row.session > 1
                    && Some(row.session) != own_session
                    && self.rows.iter().any(|member| member.session == row.session && ours.contains(&member.known()));
                if by_parent || by_session {
                    ours.push(row.known());
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
    }
}

/// Now, in the unit a process's start is kept in.
fn now_micros() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_micros());
    u64::try_from(now).unwrap_or(u64::MAX)
}

/// How often a [`Watch`] looks at the processes.
const WATCH_EVERY: Duration = Duration::from_millis(200);

/// Looks at the processes for as long as a program started with [`start_owned`] runs, and
/// remembers what is proven to be its (see [`Owned`]), each by its number and its start. So
/// what the program leaves behind can still be ended after the program, and the command
/// that started the leftover, are gone: by then no parent leads to it, and a system
/// program does not show its tag.
///
/// A look reads the system's list directly (no program is run for it) and asks nothing
/// about environments, so it is cheap. A process is remembered only while it runs; nothing
/// is ever remembered by a session's number alone, since that number is given to something
/// else once the session is empty.
pub struct Watch {
    owned: Owned,
    shared: Arc<Watching>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Watching {
    ours: Mutex<Vec<Known>>,
    over: Mutex<bool>,
    wake: Condvar,
}

impl Watch {
    /// Starts watching what `owned` starts. When the thread for it cannot be started,
    /// [`Watch::end`] still ends what [`end_owned`] would.
    pub fn start(owned: &Owned) -> Watch {
        Watch::start_every(owned, WATCH_EVERY)
    }

    fn start_every(owned: &Owned, every: Duration) -> Watch {
        let shared = Arc::new(Watching { ours: Mutex::new(Vec::new()), over: Mutex::new(false), wake: Condvar::new() });
        let program = program_of(owned);
        let watching = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("nk-proc-watch".into())
            .spawn(move || {
                let own_session = session_of(0);
                loop {
                    if let Some(look) = Look::take()
                        && let Ok(mut ours) = watching.ours.lock()
                    {
                        look.prove(&mut ours, program, own_session, &still_runs);
                    }
                    let Ok(over) = watching.over.lock() else { return };
                    if *over {
                        return;
                    }
                    match watching.wake.wait_timeout(over, every) {
                        Ok((over, _)) if !*over => {}
                        _ => return,
                    }
                }
            })
            .ok();
        Watch { owned: *owned, shared, thread }
    }

    /// Whether this watch is looking. `false` when the thread for it could not be started:
    /// then [`Watch::end`] ends only what [`end_owned`] would.
    pub fn is_looking(&self) -> bool {
        self.thread.is_some()
    }

    /// Ends the program and everything proven to be its: what [`end_owned`] finds, and what
    /// this watch saw while the program ran and that still runs. Call it before the program
    /// is collected (`wait`).
    pub fn end(mut self) -> Ended {
        self.stop();
        let ours = self.shared.ours.lock().map(|ours| ours.clone()).unwrap_or_default();
        finish(&self.owned, ours)
    }

    fn stop(&mut self) {
        if let Ok(mut over) = self.shared.over.lock() {
            *over = true;
        }
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Watch {
    /// A watch that is dropped without [`Watch::end`] stops looking and ends nothing.
    fn drop(&mut self) {
        self.stop();
    }
}

/// One process of this user, as the system listed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Listed {
    pid: i32,
    /// When it started, read in the same call as its parent.
    started: u64,
    parent: i32,
    /// The session it is in. Read in a call of its own, and kept only when the process still
    /// had the same start after it.
    session: i32,
}

impl Listed {
    fn known(&self) -> Known {
        (self.pid, self.started)
    }
}

/// What the system keeps about one process. `None` when there is no such process or it may
/// not be asked about.
#[cfg(target_os = "macos")]
fn bsd_info(pid: i32) -> Option<libc::proc_bsdinfo> {
    // SAFETY: `proc_bsdinfo` is plain numbers and byte arrays, so all zeroes is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: the buffer is a `proc_bsdinfo` this function owns and `size` is its size, which
    // is the most `PROC_PIDTBSDINFO` writes. The call reads no other memory.
    let written = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, std::ptr::addr_of_mut!(info).cast(), size) };
    (written == size).then_some(info)
}

#[cfg(target_os = "macos")]
fn start_in(info: &libc::proc_bsdinfo) -> u64 {
    info.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(info.pbi_start_tvusec)
}

/// When the process `pid` started, as a number that is only ever compared. `None` when there
/// is no such process.
#[cfg(target_os = "macos")]
fn started_of(pid: i32) -> Option<u64> {
    bsd_info(pid).map(|info| start_in(&info))
}


/// When the process `pid` started, as a number that is only ever compared. `None` when there
/// is no such process.
#[cfg(not(target_os = "macos"))]
fn started_of(pid: i32) -> Option<u64> {
    // The 22nd field of `/proc/<pid>/stat`, counted after the name in brackets (which may
    // itself hold spaces and brackets).
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = &stat[stat.rfind(')')? + 1..];
    after_name.split_whitespace().nth(19)?.parse().ok()
}

/// The parent of the process `pid`, asked for alone. `None` when there is no such process.
#[cfg(target_os = "macos")]
fn parent_of(pid: i32) -> Option<i32> {
    bsd_info(pid).and_then(|info| i32::try_from(info.pbi_ppid).ok())
}

/// The parent of the process `pid`, asked for alone. `None` when there is no such process.
#[cfg(not(target_os = "macos"))]
fn parent_of(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = &stat[stat.rfind(')')? + 1..];
    after_name.split_whitespace().nth(1)?.parse().ok()
}

/// What the system calls a process that has ended and waits to be collected.
#[cfg(target_os = "macos")]
const ZOMBIE: u32 = 5;

/// Every running process of this user, each with its start, its parent and its session, read
/// from the system directly (no program is run for it). `None` when the list cannot be had.
#[cfg(target_os = "macos")]
fn processes() -> Option<Vec<Listed>> {
    // SAFETY: with no buffer the call writes nothing and answers how many there are.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let count = usize::try_from(count).ok().filter(|&count| count > 0)?;
    // Room for what is started while the list is taken. A list that fills its room may have
    // been cut short: it is asked for again with more, and given up as unreadable after that.
    let mut room = count + 256;
    let mut pids: Vec<libc::pid_t> = Vec::new();
    for attempt in 0..3 {
        pids = vec![0; room];
        let bytes = libc::c_int::try_from(pids.len() * std::mem::size_of::<libc::pid_t>()).ok()?;
        // SAFETY: the buffer is `bytes` long and owned by this function; the call writes
        // process ids into it and answers how many it wrote.
        let written = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let written = usize::try_from(written).ok().filter(|&written| written > 0)?;
        if written < pids.len() {
            pids.truncate(written);
            break;
        }
        if attempt == 2 {
            return None;
        }
        room *= 2;
    }
    // SAFETY: `getuid` takes nothing and cannot fail.
    let user = unsafe { libc::getuid() };
    let listed = pids.into_iter().filter(|&pid| pid > 1).filter_map(|pid| {
        let info = bsd_info(pid)?;
        // A process that has ended and only waits to be collected runs nothing.
        if info.pbi_uid != user || info.pbi_status == ZOMBIE {
            return None;
        }
        let started = start_in(&info);
        let session = session_of(pid)?;
        // The session was asked for separately: it is kept only if the number still names the
        // same process, so that one row never holds the parts of two.
        (started_of(pid) == Some(started)).then(|| Listed { pid, started, parent: i32::try_from(info.pbi_ppid).unwrap_or(0), session })
    });
    Some(listed.collect())
}

/// Elsewhere the list is not read: only the program itself and its group can be ended.
#[cfg(not(target_os = "macos"))]
fn processes() -> Option<Vec<Listed>> {
    None
}

/// Whether the process `pid` was started with `variable` in its environment. `block` is
/// room this function may use, so that one sweep does not ask for memory once per process.
#[cfg(target_os = "macos")]
fn carries(pid: i32, variable: &str, block: &mut Vec<u8>) -> bool {
    let Some(size) = arguments_and_environment(pid, block) else { return false };
    environment_in(&block[..size]).is_some_and(|environment| has_variable(environment, variable))
}

/// The environment in what the system keeps for a process: after the count of its
/// arguments, the program's path with the zero bytes that pad it, and that many arguments,
/// each ended by a zero byte. `None` when the block is not laid out like that (cut short,
/// or a program whose environment the system does not show ends right after its arguments,
/// which gives an empty environment).
fn environment_in(block: &[u8]) -> Option<&[u8]> {
    let count = i32::from_ne_bytes(block.get(..4)?.try_into().ok()?);
    let count = usize::try_from(count).ok()?;
    let mut rest = block.get(4..)?;
    rest = &rest[rest.iter().position(|&byte| byte == 0)?..];
    rest = &rest[rest.iter().position(|&byte| byte != 0)?..];
    for _ in 0..count {
        rest = &rest[rest.iter().position(|&byte| byte == 0)? + 1..];
    }
    Some(rest)
}

/// Whether one entry of `environment` (entries are ended by zero bytes) sets `variable`.
fn has_variable(environment: &[u8], variable: &str) -> bool {
    environment.split(|&byte| byte == 0).any(|entry| entry.strip_prefix(variable.as_bytes()).is_some_and(|value| value.first() == Some(&b'=')))
}

#[cfg(not(target_os = "macos"))]
fn carries(_pid: i32, _variable: &str, _block: &mut Vec<u8>) -> bool {
    false
}

/// Reads what the process `pid` was started with into `block` and says how many bytes that
/// is. `None` for a process that is gone, is another user's, or may not be asked.
#[cfg(target_os = "macos")]
fn arguments_and_environment(pid: i32, block: &mut Vec<u8>) -> Option<usize> {
    if block.is_empty() {
        let mut most: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>();
        let mut name = [libc::CTL_KERN, libc::KERN_ARGMAX];
        // SAFETY: `name` holds two numbers; the answer is one `c_int`, which `most` is, and
        // `size` is its size.
        let asked = unsafe { libc::sysctl(name.as_mut_ptr(), 2, std::ptr::addr_of_mut!(most).cast(), &mut size, std::ptr::null_mut(), 0) };
        let most = usize::try_from(most).ok().filter(|&most| asked == 0 && most > 0)?;
        block.resize(most, 0);
    }
    let mut size = block.len();
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: `name` holds three numbers; `block` is `size` bytes and owned by the caller;
    // the call writes at most `size` bytes into it and sets `size` to how many it wrote.
    let asked = unsafe { libc::sysctl(name.as_mut_ptr(), 3, block.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
    (asked == 0 && size <= block.len()).then_some(size)
}

// ------------------------------------------------------------------ one holder at a time

/// A lock on a file, held for as long as this value lives and dropped by the system the
/// moment the process that holds it dies, however it dies. Unlike a file that says "taken",
/// it cannot be left behind.
///
/// The file is opened so that programs this process starts do not get it (the standard
/// library opens every file that way), so a program left running by a holder that died does
/// not keep the lock.
///
/// The lock is on the file, not on its name. If the name is given to another file while the
/// lock is held (somebody removed or replaced the lock file), a second taker locks that
/// other file and both believe they hold it. A holder that must stay the only one asks
/// [`HeldLock::names_the_held_file`] from time to time.
#[derive(Debug)]
pub struct HeldLock {
    file: std::fs::File,
    path: PathBuf,
}

impl HeldLock {
    /// Takes the lock on `path` without waiting; the file is made when it is missing, and the
    /// holder's process id is written in it for whoever is refused. `Ok(None)` when another
    /// holder has it (another process, or another `HeldLock` in this one).
    pub fn try_take(path: &Path) -> io::Result<Option<HeldLock>> {
        // A lock on a file that is no longer the one the path names is worth nothing, so the
        // path is looked at again once the lock is had, and the taking is done over when it
        // names another file by then.
        for _ in 0..4 {
            // A link under the lock's name is never followed: the file that is locked and
            // written to is the one of that name, or nothing is.
            let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).custom_flags(libc::O_NOFOLLOW).open(path)?;
            // SAFETY: `flock` takes a file descriptor this function owns and two flags; it
            // touches no memory of this process.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                let error = io::Error::last_os_error();
                return if error.kind() == io::ErrorKind::WouldBlock { Ok(None) } else { Err(error) };
            }
            if !names(path, &file) {
                continue;
            }
            file.set_len(0)?;
            file.rewind()?;
            writeln!(file, "{}", std::process::id())?;
            file.flush()?;
            return Ok(Some(HeldLock { file, path: path.to_path_buf() }));
        }
        Err(io::Error::other(format!("the lock file {} was replaced again and again while it was being taken", path.display())))
    }

    /// Takes the lock on `path`, waiting for it for at most `limit`. `Ok(Ok(lock))` when it was
    /// taken; `Ok(Err(holder))` when the limit passed with another holder still having it, with
    /// the process id that holder wrote in the file when it can be read (it is what that holder
    /// wrote, not a proof that it still runs); `Err` when the file cannot be opened or locked. The
    /// holder is looked at again on every try, so that a holder that died is never waited for: the
    /// system dropped its lock the moment it died.
    pub fn take_waiting(path: &Path, limit: Duration) -> io::Result<Result<HeldLock, Option<u32>>> {
        let started = std::time::Instant::now();
        loop {
            if let Some(lock) = HeldLock::try_take(path)? {
                return Ok(Ok(lock));
            }
            if started.elapsed() >= limit {
                return Ok(Err(HeldLock::holder(path)));
            }
            std::thread::sleep(Duration::from_millis(20).min(limit.saturating_sub(started.elapsed()).max(Duration::from_millis(1))));
        }
    }

    /// Whether the path this lock was taken on still names the file that is locked. `false`
    /// means that the lock file was removed or replaced, and that another taker can hold a
    /// lock on the new one.
    pub fn names_the_held_file(&self) -> bool {
        names(&self.path, &self.file)
    }

    /// The process id written in the lock file at `path` by whoever took it last, when it can
    /// be read. It is what that holder wrote, not a proof that it still runs or still holds.
    pub fn holder(path: &Path) -> Option<u32> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }
}

/// Whether `path` names the very file that is open as `file`.
fn names(path: &Path, file: &std::fs::File) -> bool {
    match (std::fs::metadata(path), file.metadata()) {
        (Ok(at_path), Ok(open)) => at_path.dev() == open.dev() && at_path.ino() == open.ino(),
        _ => false,
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        // SAFETY: as in `try_take`. Closing the file would drop the lock too; this drops it
        // even when a copy of the descriptor is still open somewhere.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// The session `pid` is in; 0 asks about this process. `None` when there is no such process.
fn session_of(pid: i32) -> Option<i32> {
    // SAFETY: `getsid` takes one integer, touches no memory of this process, and answers -1
    // for a process that is not there.
    let session = unsafe { libc::getsid(pid) };
    (session > 0).then_some(session)
}

/// Sends a signal to one process. Never to this process, and never to pid 0 or 1.
fn signal(pid: i32, signal_number: i32) {
    if pid <= 1 || u32::try_from(pid) == Ok(std::process::id()) {
        return;
    }
    // SAFETY: `kill` takes two integers and touches no memory of this process. A pid that is
    // gone, or one this user may not signal, gives an error that is ignored on purpose. Which
    // process the number names is the caller's business: see `kill_known` and `kill_group`.
    unsafe {
        libc::kill(pid, signal_number);
    }
}

/// Sends a signal to a whole process group. Never to this process's own group.
fn signal_group(group: i32, signal_number: i32) {
    // SAFETY: `getpgrp` takes nothing and returns this process's group id.
    let own = unsafe { libc::getpgrp() };
    if group <= 1 || group == own {
        return;
    }
    // SAFETY: as for `signal`; a negative first argument names a process group.
    unsafe {
        libc::kill(-group, signal_number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::Instant;

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 sends nothing; it only says whether the process is there.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn gone_within(pid: i32, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        while alive(pid) {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// Kills what a test started when the test ends, also when it fails. Each process is
    /// noted with its start, so that a number that was given to something else by the time
    /// the test ends is left alone.
    struct Cleanup(Vec<Known>);

    impl Cleanup {
        /// For processes that are running now.
        fn of(pids: Vec<i32>) -> Cleanup {
            Cleanup(pids.into_iter().filter_map(|pid| Some((pid, started_of(pid)?))).collect())
        }
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for &(pid, started) in &self.0 {
                if started_of(pid) == Some(started) {
                    signal(pid, libc::SIGKILL);
                }
            }
        }
    }

    fn leader(script: &str) -> Child {
        Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .own_session()
            .spawn()
            .unwrap_or_else(|error| panic!("the leader starts: {error}"))
    }

    /// The first `count` numbers the leader prints, one on a line.
    fn told(leader: &mut Child, count: usize) -> Vec<i32> {
        let out = leader.stdout.take().unwrap_or_else(|| panic!("the leader's output"));
        BufReader::new(out).lines().take(count).filter_map(|line| line.ok()?.trim().parse().ok()).collect()
    }

    /// Whether the leader is reaped within three seconds. Bounded, so that a kill that does
    /// not work fails the test instead of passing when the leader's own `sleep` ends.
    fn reaped(leader: &mut Child) -> bool {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            match leader.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
                _ => return false,
            }
        }
    }

    /// Waits until `pid` leads a group of its own (three seconds at most).
    fn leads_its_own_group(pid: i32) -> bool {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            // SAFETY: `getpgid` takes one integer and touches no memory of this process.
            if unsafe { libc::getpgid(pid) } == pid {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn one_signal_to_the_leaders_group_leaves_a_child_in_a_group_of_its_own_running() {
        // Why a group's number is not enough: this is all the engine once did.
        let script = r#"perl -e 'setpgrp(0,0); exec "sleep", "300"' & echo $!
sleep 300"#;
        let mut leader = leader(script);
        let pids = told(&mut leader, 1);
        let _cleanup = Cleanup::of(pids.iter().copied().chain(i32::try_from(leader.id())).collect());
        let pid = *pids.first().unwrap_or_else(|| panic!("the child told its pid"));
        assert!(leads_its_own_group(pid), "the child made itself the leader of a group");

        signal_group(i32::try_from(leader.id()).unwrap_or(0), libc::SIGKILL);

        assert!(reaped(&mut leader), "the leader is gone");
        std::thread::sleep(Duration::from_millis(200));
        assert!(alive(pid), "the child in its own group outlived a signal to the leader's group");
    }

    #[test]
    fn killing_a_group_ends_the_leader_and_what_shares_its_group_at_once() {
        let mut leader = leader("sleep 300 & echo $!\nsleep 300");
        let pids = told(&mut leader, 1);
        let _cleanup = Cleanup::of(pids.iter().copied().chain(i32::try_from(leader.id())).collect());
        let child = *pids.first().unwrap_or_else(|| panic!("the child told its pid"));
        assert!(alive(child));
        kill_group(leader.id());
        assert!(reaped(&mut leader), "the leader is gone");
        assert!(gone_within(child, Duration::from_secs(3)), "the child in the leader's group is gone");
    }

    fn said(script: &str) -> String {
        let out = Command::new("/bin/sh").args(["-c", script]).stdin(Stdio::null()).stderr(Stdio::null()).own_session().output();
        String::from_utf8_lossy(&out.map(|o| o.stdout).unwrap_or_default()).trim().to_string()
    }

    #[test]
    fn the_child_leads_its_own_group_so_one_signal_reaches_all_of_it() {
        // `$$` is the shell's pid; its group id must be the same number, and a grandchild
        // must be in that group too.
        let words: Vec<String> = said("echo $$; ps -o pgid= -p $$; sh -c 'ps -o pgid= -p $$'").split_whitespace().map(str::to_string).collect();
        assert_eq!(words.len(), 3, "{words:?}");
        assert_eq!(words[0], words[1], "the child is its group's leader");
        assert_eq!(words[0], words[2], "what it starts is in its group");
    }

    #[test]
    fn the_child_has_no_controlling_terminal() {
        // Opening /dev/tty needs a controlling terminal; in a new session there is none, so
        // this fails whether or not the test itself was started from a terminal.
        assert_eq!(said("if (exec 3</dev/tty) 2>/dev/null; then echo terminal; else echo none; fi"), "none");
        assert_eq!(said("ps -o tty= -p $$"), "??");
    }

    #[test]
    fn a_program_that_is_not_there_still_fails_to_start_plainly() {
        let started = Command::new("/no/such/program-nk-proc").own_session().spawn().map(|_| ());
        assert_eq!(started.map_err(|error| error.kind()), Err(io::ErrorKind::NotFound));
    }

    // ---------------------------------------------------------------- what the engine owns

    fn start_script(script: &str) -> (Child, Owned) {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        start_owned(&mut command).unwrap_or_else(|error| panic!("the owned program starts: {error}"))
    }

    fn carries_now(pid: i32, owned: &Owned) -> bool {
        carries(pid, &owned.variable(), &mut Vec::new())
    }

    fn pid_of(owned: &Owned) -> i32 {
        i32::try_from(owned.pid).unwrap_or_else(|_| panic!("a pid"))
    }

    /// This test program, which is not one of the system's own, so its environment can be read.
    fn this_program() -> PathBuf {
        std::env::current_exe().unwrap_or_else(|error| panic!("this test program: {error}"))
    }

    /// The pid a helper told on a line of its own. The test program prints the test's name
    /// before the helper's line, on the same line.
    fn told_by_helper(out: impl Read) -> Option<i32> {
        BufReader::new(out).lines().take(40).find_map(|line| line.ok()?.rsplit("left ").next()?.trim().parse().ok())
    }

    /// Not a test of its own: a program that is not the system's and only waits (other tests
    /// start this same test program for it). Without the variable it does nothing.
    #[test]
    fn waiting_helper() {
        if std::env::var_os("NK_PROC_TEST_WAITS").is_none() {
            return;
        }
        println!("left {}", std::process::id());
        std::thread::sleep(Duration::from_secs(60));
    }

    /// A program that starts a command in a session of its own (what an agent's shell command
    /// is). That command leaves a `sleep` behind and ends; then the program ends by itself.
    const LEAVES_ONE_BEHIND: &str = r#"perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 & echo \$!; sleep 0.5"' &
sleep 0.8"#;

    /// A look made of rows a test wrote down, and what runs according to them.
    fn look_of(rows: Vec<Listed>) -> (Look, Box<dyn Fn(Known) -> bool>) {
        let running: Vec<Known> = rows.iter().map(Listed::known).collect();
        (Look { rows, mine: Vec::new() }, Box::new(move |known| running.contains(&known)))
    }

    #[test]
    fn what_is_proven_spreads_by_parent_and_by_session_within_one_look_and_never_by_a_number_alone() {
        let row = |pid, started, parent, session| Listed { pid, started, parent, session };
        // 10 is the program (it leads session 10). 11 is its child; 12 its child in a session
        // of its own (12) with a child 13; 14 was left in session 12 by something that is gone
        // (its parent is the system). 20 and 21 are somebody else's, in session 20. 30 is in
        // this program's own session (99) and happens to be listed.
        let all = [
            row(10, 100, 1, 10),
            row(11, 110, 10, 10),
            row(12, 120, 10, 12),
            row(13, 130, 12, 12),
            row(14, 140, 1, 12),
            row(20, 200, 1, 20),
            row(21, 210, 20, 20),
            row(30, 300, 1, 99),
        ];
        let (look, runs) = look_of(all.to_vec());
        let mut ours = Vec::new();
        look.prove(&mut ours, Some((10, 100)), Some(99), &runs);
        ours.sort_unstable();
        assert_eq!(ours, [(10, 100), (11, 110), (12, 120), (13, 130), (14, 140)], "the program, its descendants, and what shares a session with one of them");

        // The program's number with another start is another process: nothing follows from it.
        let mut ours = Vec::new();
        look.prove(&mut ours, Some((10, 101)), Some(99), &runs);
        assert!(ours.is_empty(), "{ours:?}");

        // The program and its children are gone; 14 was seen before and still runs. A new
        // process has number 12 now and leads a new session 12 with a child of its own.
        let (later, runs) = look_of(vec![row(14, 140, 1, 12), row(12, 999, 1, 12), row(15, 150, 12, 12), row(20, 200, 1, 20)]);
        let mut ours = vec![(10, 100), (11, 110), (12, 120), (13, 130), (14, 140)];
        later.prove(&mut ours, Some((10, 100)), Some(99), &runs);
        ours.sort_unstable();
        // 14 is still in session 12, which cannot have been given away while 14 is in it, so
        // the others in it are the program's too. The old (12, 120) is gone and is not kept.
        assert_eq!(ours, [(12, 999), (14, 140), (15, 150)]);

        // The same without 14: session 12 was emptied and given to somebody else. Nothing is
        // remembered by a session's number, so nothing in it is touched.
        let (reused, runs) = look_of(vec![row(12, 999, 1, 12), row(15, 150, 12, 12), row(20, 200, 1, 20)]);
        let mut ours = vec![(10, 100), (11, 110), (12, 120), (13, 130), (14, 140)];
        reused.prove(&mut ours, Some((10, 100)), Some(99), &runs);
        assert!(ours.is_empty(), "a number that was given to something else proves nothing: {ours:?}");

        // A process of ours in this program's own session never makes that session ours.
        let (own, _) = look_of(vec![row(30, 300, 1, 99), row(31, 310, 1, 99)]);
        let mut ours = vec![(30, 300)];
        own.spread(&mut ours, Some(99));
        assert_eq!(ours, [(30, 300)]);
    }

    #[test]
    fn a_list_with_a_row_missing_forgets_nothing_that_still_runs() {
        let row = |pid, started, parent, session| Listed { pid, started, parent, session };
        // 14 was seen before and still runs, but this list came without its row.
        let cut = Look { rows: vec![row(20, 200, 1, 20)], mine: Vec::new() };
        let mut ours = vec![(14, 140), (13, 130)];
        cut.prove(&mut ours, None, Some(99), &|known| known == (14, 140));
        assert_eq!(ours, [(14, 140)], "what still runs is kept, what is gone is dropped");
    }

    #[test]
    fn this_process_and_what_it_descends_from_are_never_the_engines_to_end() {
        let row = |pid, started, parent, session| Listed { pid, started, parent, session };
        // A record that names this engine's own parent (40) as the program: 41 is this
        // process, 42 another child of 40, 43 a child of this process.
        let rows = vec![row(40, 400, 1, 40), row(41, 410, 40, 40), row(42, 420, 40, 40), row(43, 430, 41, 43)];
        let look = Look { rows, mine: vec![41, 40] };
        let mut ours = Vec::new();
        look.prove(&mut ours, Some((40, 400)), Some(40), &|_| true);
        assert!(ours.is_empty(), "nothing follows from a record that names what this process descends from: {ours:?}");
        // The same when a process of the line was remembered or shows a tag.
        let mut ours = vec![(41, 410)];
        look.prove(&mut ours, None, Some(40), &|_| true);
        assert!(ours.is_empty(), "{ours:?}");
        assert!(!kill_known((40, 400), true, &[41, 40]), "and no signal is ever sent along the line");

        // The real line: this process first, then its parent.
        let line = my_line();
        // SAFETY: `getppid` takes nothing and cannot fail.
        let parent = unsafe { libc::getppid() };
        assert_eq!(line.first().copied(), i32::try_from(std::process::id()).ok());
        assert_eq!(line.get(1).copied(), Some(parent));
    }

    #[test]
    fn the_tag_is_looked_for_in_the_environment_and_not_among_the_arguments() {
        // What the system keeps for a process: the count of arguments, the program's path,
        // zero bytes, the arguments, the environment.
        let block = |arguments: &[&str], environment: &[&str]| {
            let mut bytes = i32::try_from(arguments.len()).unwrap_or(0).to_ne_bytes().to_vec();
            bytes.extend_from_slice(b"/bin/program\0\0\0\0");
            for piece in arguments.iter().chain(environment) {
                bytes.extend_from_slice(piece.as_bytes());
                bytes.push(0);
            }
            bytes
        };
        let name = "NK_OWNED_00000000000000aa";
        let carried = block(&["program", "-x"], &["PATH=/bin", "NK_OWNED_00000000000000aa=1", "HOME=/h"]);
        assert!(environment_in(&carried).is_some_and(|environment| has_variable(environment, name)));
        let as_argument = block(&["program", "NK_OWNED_00000000000000aa=1"], &["PATH=/bin"]);
        assert!(!environment_in(&as_argument).is_some_and(|environment| has_variable(environment, name)), "an argument is not the environment");
        let longer_name = block(&["program"], &["NK_OWNED_00000000000000aabb=1"]);
        assert!(!environment_in(&longer_name).is_some_and(|environment| has_variable(environment, name)), "another variable that begins the same is not it");
        let hidden = block(&["program", "-x"], &[]);
        assert!(!environment_in(&hidden).is_some_and(|environment| has_variable(environment, name)), "no environment shown, no tag");
        assert!(environment_in(&[1, 0]).is_none(), "a block that was cut short has none");

        // And for real: a program of this user that has the variable only as an argument.
        let mut other = Command::new(this_program());
        other
            .args(["--exact", "tests::waiting_helper", "--test-threads=1", "NK_OWNED_00000000000000aa=1"])
            .env("NK_PROC_TEST_WAITS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .own_session();
        let mut other = other.spawn().unwrap_or_else(|error| panic!("the other program starts: {error}"));
        let other_pid = i32::try_from(other.id()).unwrap_or_else(|_| panic!("a pid"));
        let _cleanup = Cleanup::of(vec![other_pid]);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!carries(other_pid, name, &mut Vec::new()), "an argument is not the environment");
        let ended = end_owned(&Owned { pid: 0, started: 0, tag: 0xaa });
        assert_eq!(ended, Ended { ended: 0, left: 0, looked: true });
        assert!(alive(other_pid), "it was not touched");
        signal(other_pid, libc::SIGKILL);
        assert!(reaped(&mut other));
    }

    #[test]
    fn a_program_whose_start_was_never_written_down_is_found_by_the_tag_that_was() {
        // The caller gets the tag first and writes it down. Here the program is this test
        // program (not the system's own), and the record never got its number or its start.
        let tag = new_tag();
        assert_ne!(tag, 0);
        let mut command = Command::new(this_program());
        command
            .args(["--exact", "tests::waiting_helper", "--test-threads=1"])
            .env("NK_PROC_TEST_WAITS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut program, owned) = start_owned_tagged(&mut command, tag).unwrap_or_else(|error| panic!("the program starts: {error}"));
        let _cleanup = Cleanup::of(vec![pid_of(&owned)]);
        assert_eq!(owned.tag, tag);
        std::thread::sleep(Duration::from_millis(200));

        let ended = end_owned(&Owned { pid: 0, started: 0, tag });

        assert_eq!((ended.ended, ended.left, ended.looked), (1, 0, true));
        assert!(reaped(&mut program), "the program is gone");
        assert!(start_owned_tagged(&mut Command::new("/bin/sleep"), 0).is_err(), "a tag of 0 is refused");
    }

    #[test]
    fn the_listing_has_this_process_with_its_parent_its_session_and_its_start() {
        let all = processes().unwrap_or_else(|| panic!("the processes can be listed"));
        let me = i32::try_from(std::process::id()).unwrap_or_else(|_| panic!("a pid"));
        let row = all.iter().find(|row| row.pid == me).unwrap_or_else(|| panic!("this process is listed"));
        // SAFETY: `getppid` takes nothing and cannot fail.
        assert_eq!(row.parent, unsafe { libc::getppid() });
        assert_eq!(Some(row.session), session_of(0));
        assert_eq!(Some(row.started), started_of(me));
        assert!(row.started > 0);
    }

    #[test]
    fn a_program_that_is_not_the_systems_own_carries_the_tag_wherever_it_goes_and_a_system_program_does_not_show_it() {
        // The program is a shell (the system's own) that starts this test program as a daemon:
        // two forks and a new session, so that nothing leads from the program to it.
        let script = r#"perl -MPOSIX -e 'exit if fork; setsid(); exit if fork; exec $ENV{NK_PROC_TEST_EXE}, "--exact", "tests::waiting_helper", "--nocapture", "--test-threads=1"'
sleep 300"#;
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .env("NK_PROC_TEST_EXE", this_program())
            .env("NK_PROC_TEST_WAITS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let (mut program, owned) = start_owned(&mut command).unwrap_or_else(|error| panic!("the owned program starts: {error}"));
        let _cleanup = Cleanup::of(vec![pid_of(&owned)]);
        let daemon = told_by_helper(program.stdout.take().unwrap_or_else(|| panic!("the program's output")));
        let _daemon_cleanup = Cleanup::of(daemon.into_iter().collect());
        let daemon = daemon.unwrap_or_else(|| panic!("the daemon told its pid"));
        assert!(owned.started > 0 && owned.tag != 0, "{owned:?}");
        assert_eq!(owned.variable().len(), "NK_OWNED_".len() + 16, "{}", owned.variable());
        assert_ne!(session_of(daemon), session_of(pid_of(&owned)), "the daemon is in a session of its own");
        assert!(carries_now(daemon, &owned), "the daemon carries the tag");
        assert!(!carries_now(pid_of(&owned), &owned), "the shell is the system's own program: its environment is not shown");
        assert!(!carries_now(i32::try_from(std::process::id()).unwrap_or(0), &owned), "this process does not carry it");
        // Two starts never share a tag.
        let (mut second, second_owned) = start_script("sleep 300");
        let _second_cleanup = Cleanup::of(vec![pid_of(&second_owned)]);
        assert_ne!(second_owned.tag, owned.tag);

        let ended = end_owned(&owned);

        assert!(ended.looked && ended.left == 0 && ended.ended >= 2, "{ended:?}");
        assert!(reaped(&mut program), "the program is gone");
        assert!(gone_within(daemon, Duration::from_secs(3)), "the daemon, found by its tag alone, is gone");
        assert!(alive(pid_of(&second_owned)), "a program with another tag was not touched");
        assert_eq!(end_owned(&second_owned).left, 0);
        assert!(reaped(&mut second));
    }

    #[test]
    fn ending_what_is_owned_ends_the_program_and_what_it_started_in_groups_and_sessions_of_their_own() {
        // All of these are the system's own programs: none shows a tag. They are found through
        // the program, which is still there.
        let script = r#"perl -e 'setpgrp(0,0); exec "sleep", "300"' & echo $!
perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 & echo \$!; wait"' & echo $!
sleep 300"#;
        let (mut program, owned) = start_script(script);
        let pids = told(&mut program, 3);
        let _cleanup = Cleanup::of(pids.iter().copied().chain([pid_of(&owned)]).collect());
        assert_eq!(pids.len(), 3, "the two children and the grandchild told their pids: {pids:?}");
        std::thread::sleep(Duration::from_millis(300));
        assert!(pids.iter().all(|&pid| alive(pid)), "all three run before the end: {pids:?}");

        let ended = end_owned(&owned);

        assert!(ended.looked && ended.left == 0 && ended.ended >= 4, "{ended:?}");
        assert!(reaped(&mut program), "the program is gone");
        for pid in pids {
            assert!(gone_within(pid, Duration::from_secs(3)), "process {pid}, started under the program outside its group, is gone");
        }
    }

    #[test]
    fn a_watch_ends_what_the_program_left_in_a_session_of_its_own_after_the_program_has_gone() {
        let (mut program, owned) = start_script(LEAVES_ONE_BEHIND);
        let watch = Watch::start_every(&owned, Duration::from_millis(40));
        let pids = told(&mut program, 1);
        let _cleanup = Cleanup::of(pids.clone());
        assert_eq!(pids.len(), 1, "the command told the pid of what it left: {pids:?}");
        assert!(reaped(&mut program), "the program ends by itself");
        std::thread::sleep(Duration::from_millis(200));
        assert!(alive(pids[0]), "what was left runs on after the program and the command are gone");
        assert!(!carries_now(pids[0], &owned), "and it is a system program: it shows no tag");

        let ended = watch.end();

        assert_eq!((ended.ended, ended.left, ended.looked), (1, 0, true), "only what was left was there to end");
        assert!(gone_within(pids[0], Duration::from_secs(3)), "the watch had seen it under the program, and ended it");
    }

    #[test]
    fn without_a_watch_a_system_program_left_in_a_session_of_its_own_is_not_found() {
        // Why `Watch` exists, and the limit of `end_owned` alone: the program and the command
        // are gone, so no parent leads to what was left, and it shows no tag.
        let (mut program, owned) = start_script(LEAVES_ONE_BEHIND);
        let pids = told(&mut program, 1);
        let _cleanup = Cleanup::of(pids.clone());
        assert_eq!(pids.len(), 1, "{pids:?}");
        assert!(reaped(&mut program), "the program ends by itself");
        std::thread::sleep(Duration::from_millis(600));

        let ended = end_owned(&owned);

        assert_eq!(ended, Ended { ended: 0, left: 0, looked: true });
        std::thread::sleep(Duration::from_millis(200));
        assert!(alive(pids[0]), "it is still running: nothing proves whose it is, so it is not touched");
    }

    #[test]
    fn ending_a_watch_while_the_program_runs_ends_the_program_and_what_it_started() {
        let script = r#"perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 & echo \$!; wait"' & echo $!
sleep 300"#;
        let (mut program, owned) = start_script(script);
        let watch = Watch::start_every(&owned, Duration::from_millis(40));
        let pids = told(&mut program, 2);
        let _cleanup = Cleanup::of(pids.iter().copied().chain([pid_of(&owned)]).collect());
        assert_eq!(pids.len(), 2, "{pids:?}");

        let ended = watch.end();

        assert!(ended.looked && ended.left == 0 && ended.ended >= 3, "{ended:?}");
        assert!(reaped(&mut program), "the program is gone");
        for pid in pids {
            assert!(gone_within(pid, Duration::from_secs(3)), "process {pid} is gone");
        }
    }

    #[test]
    fn a_watch_that_is_dropped_ends_nothing() {
        let (mut program, owned) = start_script("sleep 300");
        let _cleanup = Cleanup::of(vec![pid_of(&owned)]);
        let watch = Watch::start_every(&owned, Duration::from_millis(40));
        std::thread::sleep(Duration::from_millis(150));
        drop(watch);
        std::thread::sleep(Duration::from_millis(150));
        assert!(alive(pid_of(&owned)), "the program runs on");
        assert_eq!(end_owned(&owned).left, 0);
        assert!(reaped(&mut program));
    }

    #[test]
    fn a_number_that_names_another_program_by_now_is_never_touched() {
        // Another program runs under a number, with a child. Two stale records name that number.
        let mut other = leader("sleep 300 & echo $!; wait");
        let other_pid = i32::try_from(other.id()).unwrap_or_else(|_| panic!("a pid"));
        let children = told(&mut other, 1);
        let _cleanup = Cleanup::of(children.iter().copied().chain([other_pid]).collect());
        let real_start = started_of(other_pid).unwrap_or_else(|| panic!("a running process has a start"));

        // The right number with another start, and with no start at all.
        for stale in [Owned { pid: other.id(), started: real_start + 1, tag: 7 }, Owned { pid: other.id(), started: 0, tag: 7 }] {
            assert_eq!(end_owned(&stale), Ended { ended: 0, left: 0, looked: true }, "{stale:?}");
            let watch = Watch::start_every(&stale, Duration::from_millis(40));
            std::thread::sleep(Duration::from_millis(150));
            assert_eq!(watch.end(), Ended { ended: 0, left: 0, looked: true }, "{stale:?}");
        }

        std::thread::sleep(Duration::from_millis(200));
        assert!(alive(other_pid), "the program that has the number is left alone");
        assert!(children.iter().all(|&child| alive(child)), "and so is what it started");
        kill_group(other.id());
        assert!(reaped(&mut other));
    }

    /// Not a test of its own: an engine started inside an owned program (the next test starts
    /// this same test program for it). It starts an owned program of its own, with an
    /// environment of its own making as an engine does, tells that program's pid, and waits.
    /// Without the variable it does nothing.
    #[test]
    fn inner_engine_helper() {
        if std::env::var_os("NK_PROC_TEST_INNER").is_none() {
            return;
        }
        let mut command = Command::new(this_program());
        command
            .args(["--exact", "tests::waiting_helper", "--test-threads=1"])
            .env_clear()
            .env("NK_PROC_TEST_WAITS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut inner, inner_owned) = start_owned(&mut command).unwrap_or_else(|error| panic!("the inner program starts: {error}"));
        println!("left {}", inner_owned.pid);
        std::thread::sleep(Duration::from_secs(60));
        let _ = inner.kill();
        let _ = inner.wait();
    }

    #[test]
    fn what_an_engine_inside_an_owned_program_started_carries_the_outer_tag_and_is_ended_with_that_program() {
        let mut command = Command::new(this_program());
        command
            .args(["--exact", "tests::inner_engine_helper", "--nocapture", "--test-threads=1"])
            .env("NK_PROC_TEST_INNER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let (mut outer, outer_owned) = start_owned(&mut command).unwrap_or_else(|error| panic!("the outer program starts: {error}"));
        let _outer_cleanup = Cleanup::of(vec![pid_of(&outer_owned)]);
        let inner = told_by_helper(outer.stdout.take().unwrap_or_else(|| panic!("the outer program's output")));
        let _inner_cleanup = Cleanup::of(inner.into_iter().collect());
        let inner = inner.unwrap_or_else(|| panic!("the inner engine told the pid of the program it started"));
        std::thread::sleep(Duration::from_millis(200));
        assert_ne!(session_of(inner), session_of(pid_of(&outer_owned)), "the inner program is in a session of its own");
        assert!(carries_now(pid_of(&outer_owned), &outer_owned), "the engine inside carries the outer tag");
        assert!(carries_now(inner, &outer_owned), "and what it started carries it too, though its environment was made new");

        let ended = end_owned(&outer_owned);

        assert!(ended.looked && ended.left == 0 && ended.ended >= 2, "{ended:?}");
        assert!(reaped(&mut outer), "the outer program is gone");
        assert!(gone_within(inner, Duration::from_secs(3)), "and so is what the engine inside it started");
    }

    #[test]
    fn one_look_at_the_processes_is_cheap_and_asking_each_for_its_tag_takes_well_under_a_second() {
        let (mut program, owned) = start_script("sleep 300");
        let _cleanup = Cleanup::of(vec![pid_of(&owned)]);
        std::thread::sleep(Duration::from_millis(100));
        let begun = Instant::now();
        let all = processes().unwrap_or_else(|| panic!("the processes can be listed"));
        let look = begun.elapsed();
        let mut block = Vec::new();
        let begun = Instant::now();
        let shown = all.iter().filter(|process| arguments_and_environment(process.pid, &mut block).is_some()).count();
        let asked = begun.elapsed();
        println!("one look: {} running processes of this user in {look:?}; asking each what it was started with: {asked:?} ({shown} answered)", all.len());
        assert!(all.len() > 5, "this user has more than a handful of processes: {}", all.len());
        assert!(look < Duration::from_millis(500), "one look took {look:?}");
        assert!(asked < Duration::from_secs(1), "asking took {asked:?}");
        assert_eq!(end_owned(&owned).left, 0);
        assert!(reaped(&mut program));
    }

    /// A program that leaves a `sleep` in a group of its own, inside the session the program
    /// leads, and ends at once: no watch can have looked in time, the `sleep` shows no tag,
    /// and its parent is gone.
    const LEAVES_ONE_IN_ITS_SESSION: &str = r#"perl -e 'setpgrp(0,0); exec "sleep", "300"' & echo $!"#;

    #[test]
    fn a_program_that_has_ended_is_known_as_ended_and_keeps_its_number_until_it_is_collected() {
        let (mut program, owned) = start_script("sleep 0.2");
        assert!(!has_ended(&owned), "it runs");
        std::thread::sleep(Duration::from_millis(600));
        assert!(has_ended(&owned), "it has ended");
        assert!(has_ended(&owned), "and asking did not collect it");
        assert!(started_of(pid_of(&owned)).is_none(), "the system tells nothing about a program that has ended, not even its start");
        assert!(processes().unwrap_or_default().iter().all(|row| row.pid != pid_of(&owned)), "and it is not among the running");
        assert!(reaped(&mut program));
        assert!(!has_ended(&owned), "once collected there is nothing to ask about");
        assert!(!has_ended(&Owned { pid: 1, started: 1, tag: 1 }) && !has_ended(&Owned { pid: 0, started: 1, tag: 1 }));
    }

    #[test]
    fn what_a_program_left_in_the_session_it_led_is_ended_for_certain_before_the_program_is_collected() {
        let (mut program, owned) = start_script(LEAVES_ONE_IN_ITS_SESSION);
        let pids = told(&mut program, 1);
        let _cleanup = Cleanup::of(pids.clone());
        assert_eq!(pids.len(), 1, "{pids:?}");
        let until = Instant::now() + Duration::from_secs(3);
        while !has_ended(&owned) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(has_ended(&owned), "the program ends by itself");
        assert!(alive(pids[0]), "what it left runs on");
        assert_eq!(session_of(pids[0]), Some(pid_of(&owned)), "in the session the program led");
        assert!(!carries_now(pids[0], &owned), "and it shows no tag");

        let ended = end_owned(&owned);

        assert_eq!((ended.ended, ended.left, ended.looked), (1, 0, true), "{ended:?}");
        assert!(gone_within(pids[0], Duration::from_secs(3)), "it is gone");
        assert!(reaped(&mut program));
    }

    #[test]
    fn a_program_that_ended_before_its_start_could_be_read_still_has_its_session_ended() {
        // A check that is over in a millisecond: by the time its start is asked for, the
        // system tells nothing about it, and the record has 0 for the start.
        let (mut program, owned) = start_script(LEAVES_ONE_IN_ITS_SESSION);
        let pids = told(&mut program, 1);
        let _cleanup = Cleanup::of(pids.clone());
        assert_eq!(pids.len(), 1, "{pids:?}");
        let until = Instant::now() + Duration::from_secs(3);
        while !has_ended(&owned) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let unread = Owned { started: 0, ..owned };

        let ended = end_owned(&unread);

        assert_eq!((ended.ended, ended.left, ended.looked), (1, 0, true), "{ended:?}");
        assert!(gone_within(pids[0], Duration::from_secs(3)), "what it left in the session it led is gone");
        assert!(reaped(&mut program));
    }

    #[test]
    fn once_the_program_is_collected_what_it_left_in_its_session_is_no_longer_proven() {
        // Why a caller ends before it collects: afterwards the number may be anybody's.
        let (mut program, owned) = start_script(LEAVES_ONE_IN_ITS_SESSION);
        let pids = told(&mut program, 1);
        let _cleanup = Cleanup::of(pids.clone());
        assert_eq!(pids.len(), 1, "{pids:?}");
        assert!(reaped(&mut program), "the program is collected first");

        let ended = end_owned(&owned);

        assert_eq!(ended, Ended { ended: 0, left: 0, looked: true });
        std::thread::sleep(Duration::from_millis(200));
        assert!(alive(pids[0]), "it is not touched");
    }

    // ---------------------------------------------------------------- one holder at a time

    fn lock_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nk-proc-lock-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap_or_else(|error| panic!("the test's folder: {error}"));
        dir.join("held.lock")
    }

    fn take(path: &Path) -> Option<HeldLock> {
        HeldLock::try_take(path).unwrap_or_else(|error| panic!("taking the lock: {error}"))
    }

    /// Whether another process can take the lock on `path` right now.
    fn another_process_can_take(path: &Path) -> bool {
        let out = Command::new("/usr/bin/perl")
            .args(["-e", r#"use Fcntl ":flock"; open(my $f, "+<", $ARGV[0]) or die; print flock($f, LOCK_EX | LOCK_NB) ? "got" : "held";"#])
            .arg(path)
            .output()
            .unwrap_or_else(|error| panic!("perl runs: {error}"));
        String::from_utf8_lossy(&out.stdout) == "got"
    }

    #[test]
    fn a_held_lock_refuses_a_second_holder_in_this_process_and_in_another_until_it_is_dropped() {
        let path = lock_path("second");
        let first = take(&path);
        assert!(first.is_some(), "the first taker gets it");
        assert_eq!(HeldLock::holder(&path), Some(std::process::id()), "the holder's process id is in the file");
        assert!(take(&path).is_none(), "a second taker in this process is refused");
        assert!(!another_process_can_take(&path), "and so is another process");
        assert_eq!(HeldLock::holder(&path), Some(std::process::id()), "a refused taker does not change the file");
        assert!(first.as_ref().is_some_and(HeldLock::names_the_held_file));

        drop(first);

        assert!(another_process_can_take(&path), "once it is dropped another process can take it");
        assert!(take(&path).is_some(), "and so can this one");
    }

    #[test]
    fn a_holder_can_tell_that_its_lock_file_was_replaced() {
        // Why a holder that must stay the only one looks now and then: the lock is on the
        // file, and a name that was given to another file can be locked a second time.
        let path = lock_path("replaced");
        let first = take(&path).unwrap_or_else(|| panic!("the first taker gets it"));
        assert!(first.names_the_held_file());

        std::fs::remove_file(&path).unwrap_or_else(|error| panic!("removing the lock file: {error}"));
        assert!(!first.names_the_held_file(), "with the file gone the name is nobody's");
        let second = take(&path);
        assert!(second.is_some(), "a second taker locks the new file under the old name");
        assert!(!first.names_the_held_file(), "and the first holder can see that the name is no longer its file's");
        assert!(second.as_ref().is_some_and(HeldLock::names_the_held_file));
    }

    #[test]
    fn a_link_under_the_locks_name_is_never_followed() {
        let path = lock_path("link");
        let target = path.with_file_name("a-file-of-the-persons");
        std::fs::write(&target, "words that must stay\n").unwrap_or_else(|error| panic!("the person's file: {error}"));
        let _ = std::fs::remove_file(&path);
        std::os::unix::fs::symlink(&target, &path).unwrap_or_else(|error| panic!("the link: {error}"));

        assert!(HeldLock::try_take(&path).is_err(), "a link is refused, not followed");

        assert_eq!(std::fs::read_to_string(&target).unwrap_or_default(), "words that must stay\n", "the file it points at was not written to");
    }

    #[test]
    fn a_waiting_take_gets_the_lock_when_it_is_freed_and_names_the_holder_when_the_limit_passes() {
        let path = lock_path("waiting");
        let held = take(&path).unwrap_or_else(|| panic!("the first taker has it"));
        let started = std::time::Instant::now();
        match HeldLock::take_waiting(&path, Duration::from_millis(150)) {
            Ok(Err(holder)) => assert_eq!(holder, Some(std::process::id()), "it names the holder"),
            other => panic!("expected the limit to pass with a holder, got {other:?}"),
        }
        assert!(started.elapsed() >= Duration::from_millis(150), "it waited the whole limit");
        let waiter = {
            let path = path.clone();
            std::thread::spawn(move || HeldLock::take_waiting(&path, Duration::from_secs(20)).map(|r| r.is_ok()))
        };
        std::thread::sleep(Duration::from_millis(100));
        drop(held);
        assert!(waiter.join().unwrap_or_else(|_| panic!("the waiter")).unwrap_or(false), "the waiter got it once it was free");
    }

    /// Not a test of its own: the holder that the next test starts as a process of its own
    /// (this same test program, asked for this one function). It takes the lock named in its
    /// environment, starts a program that outlives it, tells that program's pid, and waits to
    /// be killed. Without the variable it does nothing.
    #[test]
    fn lock_holder_helper() {
        let Some(path) = std::env::var_os("NK_PROC_TEST_LOCK") else { return };
        let _held = take(Path::new(&path)).unwrap_or_else(|| panic!("the helper takes the lock"));
        let mut left = Command::new("/bin/sleep")
            .arg("90")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|error| panic!("the helper starts a program: {error}"));
        println!("left {}", left.id());
        std::thread::sleep(Duration::from_secs(60));
        // Reached only when nobody killed the helper: it then leaves nothing behind.
        let _ = left.kill();
        let _ = left.wait();
    }

    #[test]
    fn a_lock_dies_with_its_holder_and_a_program_the_holder_started_does_not_keep_it() {
        // A holder that takes the lock with `HeldLock`, starts a program that outlives it, and
        // is then killed hard: what a loop that dies with a worker running looks like.
        let path = lock_path("dies");
        let mut holder = Command::new(this_program())
            .args(["--exact", "tests::lock_holder_helper", "--nocapture", "--test-threads=1"])
            .env("NK_PROC_TEST_LOCK", &path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .own_session()
            .spawn()
            .unwrap_or_else(|error| panic!("the holder starts: {error}"));
        let holder_pid = i32::try_from(holder.id()).unwrap_or_else(|_| panic!("a pid"));
        let _holder_cleanup = Cleanup::of(vec![holder_pid]);
        let out = holder.stdout.take().unwrap_or_else(|| panic!("the holder's output"));
        let left = told_by_helper(out);
        let _left_cleanup = Cleanup::of(left.into_iter().collect());
        let left = left.unwrap_or_else(|| panic!("the holder told the pid of the program it started"));
        assert!(take(&path).is_none(), "the holder has the lock");
        assert_eq!(HeldLock::holder(&path), u32::try_from(holder_pid).ok(), "and its process id is in the file");

        signal(holder_pid, libc::SIGKILL);
        assert!(reaped(&mut holder), "the holder is gone");

        assert!(alive(left), "the program it started runs on");
        assert!(take(&path).is_some(), "and the lock is free all the same");
    }
}
