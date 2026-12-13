//! nk-check: runs acceptance checks as child processes.
//!
//! A check is a command. It passes when it exits 0 before its timeout. [`ProcessChecker`]
//! runs the command in its own process group, so a timeout or a cancel can stop the command
//! and everything it started. Output (stdout and stderr, in the order written) is read
//! continuously and only the last [`OUTPUT_TAIL_CHARS`] characters are kept, so a check that
//! prints gigabytes cannot use gigabytes of memory.
//!
//! A check gets its parent's variables without the ones that carry a sign-in or reach an agent,
//! by the same rule a worker gets (see `env.rs`, a copy of `nk-worker/src/env.rs`). **A check is
//! a command run as the person, outside the wall that confines a worker's tools.** Until a read wall was added
//! that was all: what it could read was not limited. A checker given a [`ReadWall`]
//! ([`ProcessChecker::with_read_wall`]) starts the command under `sandbox-exec` with a profile that
//! denies **reading** the listed sign-in paths (the worker's own hidden list) and **writing** a short list of places that run code
//! later (shell start-up files, `~/Library/LaunchAgents`, `~/.alluka/bin`, the Claude settings and hooks, git's config, `~/.ssh`).
//! The network and every other write are still not limited, and a path on no list is still readable (see `wall.rs`).
//!
//! A checker given the room ([`ProcessChecker::with_room`]) waits for room on this Mac before it
//! starts a command, and the command's time limit starts when it starts, not when the wait did.
//!
//! This crate emits no events; the engine does. See `engine/DESIGN.md`.
#![forbid(unsafe_code)]

mod env;
mod wall;

pub use env::inherited_env;
pub use wall::{INSIDE_A_SANDBOX, Probe, ReadWall, probe, require_applicable, write_denials};

use nk_core::{CancelToken, CheckResult, CheckSpec, Checker, Fault, FaultKind, Outcome};
use std::cell::Cell;
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

thread_local! {
    /// The signal that ended the command of the last check this thread ran, when one did.
    static LAST_SIGNAL: Cell<Option<i32>> = const { Cell::new(None) };
}

/// The signal that ended the command of the last check this thread ran (`None` when it ended by itself), once: for a caller that wants
/// to say `128 plus the signal` as `nk room run` does, which `CheckResult` (a frozen type) has no field for.
pub fn take_signal() -> Option<i32> {
    LAST_SIGNAL.with(Cell::take)
}

/// What a read wall gives for one check: the profile to start it under (if any) and the notes to write about it.
type WallFor = (Option<String>, Vec<(nk_core::Level, String)>);

/// The text a sandbox start prints when macOS refuses a sandbox inside a sandbox.
const NESTED_SANDBOX_MARKER: &str = "sandbox_apply: Operation not permitted";
/// The note for a failed check under a wall whose output has the marker.
const NESTED_SANDBOX_NOTE: &str = "this check started a sandbox of its own (sandbox-exec), which macOS refuses inside nk's read wall. For an Xcode build give it the setting 'OTHER_SWIFT_FLAGS=$(inherited) -disable-sandbox', on the xcodebuild line or, when a script runs xcodebuild, through XCODE_XCCONFIG_FILE naming a file with that line; for swift build add --disable-sandbox.";

/// How many characters of a check's output are kept in `CheckResult::output_tail`.
pub const OUTPUT_TAIL_CHARS: usize = 4_000;

/// Bytes kept while reading. A character is at most 4 bytes, and a window cut in the middle
/// of a character can start with up to 3 stray bytes, so this always holds more than
/// [`OUTPUT_TAIL_CHARS`] characters.
const KEEP_BYTES: usize = OUTPUT_TAIL_CHARS * 4 + 16;

/// How often the supervising loop looks at the process, the clock and the cancel flag.
const POLL: Duration = Duration::from_millis(5);


/// After a kill, how long to wait for the output pipe to close before giving up on it.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// Runs checks as child processes. Holds only the names let through the environment filter;
/// make one and share it freely.
#[derive(Clone, Debug, Default)]
pub struct ProcessChecker {
    /// Variable names a check inherits although the rules would drop them, by exact name.
    pass_env: Vec<String>,
    /// The environment the filter starts from: this process's own, unless one was given.
    parent: Option<Vec<(OsString, OsString)>>,
    /// The Mac's room. `None` (the default, and every test that is not about the room) leaves a
    /// check exactly as it was: no wait, no variable, no note.
    room: Option<nk_room::Room>,
    /// The paths a check's command may not read. `None` (the default, and every caller that is not a mission's
    /// checks) starts the command as it always was.
    wall: Option<ReadWall>,
}

impl ProcessChecker {
    /// A checker that runs commands on this machine, with this process's environment minus what
    /// the rule drops.
    pub fn new() -> Self {
        Self::default()
    }

    /// Lets the variables named here through the environment filter, by exact name (the same
    /// names `--pass-env` gives a worker). The parent's own `NK_PASS_ENV` is honoured as well.
    #[must_use]
    pub fn with_pass_env(mut self, names: Vec<String>) -> Self {
        self.pass_env = names;
        self
    }

    /// Starts the filter from `vars` instead of this process's environment. For callers that
    /// hold their own environment, and for tests.
    #[must_use]
    pub fn with_parent_environment(mut self, vars: Vec<(OsString, OsString)>) -> Self {
        self.parent = Some(vars);
        self
    }

    /// Makes every check wait for room on this Mac before its command is started, and give it
    /// back when the command ends. The check's own time limit starts when the command starts,
    /// not when the wait starts. The command is started with `NK_ROOM_HELD=1`, so that an
    /// `nk room run` inside it passes straight through instead of waiting on its own check. A wait
    /// of more than 5 seconds, and a check that ran without room, is handed over as a note
    /// (`nk_room::take_wait_notes`, on the thread that called `run`) for the engine to write on the phase.
    #[must_use]
    pub fn with_room(mut self, room: nk_room::Room) -> Self {
        self.room = Some(room);
        self
    }

    /// Starts every check's command under a profile that denies reading the paths `wall` lists for the check's folder,
    /// with `sandbox-exec`. A list that cannot be made stops the check with a fault. Where `sandbox-exec` is not there the
    /// check runs without the wall and a note says so. The wall limits reading only: writing and the network are not limited.
    /// Not for `nk room run`, which a confined worker runs: a command that is already in a sandbox cannot start a second one.
    #[must_use]
    pub fn with_read_wall(mut self, wall: ReadWall) -> Self {
        self.wall = Some(wall);
        self
    }

    /// Whether this checker starts every command under a wall ([`ProcessChecker::with_read_wall`]).
    pub fn has_read_wall(&self) -> bool {
        self.wall.is_some()
    }

    /// Whether `check` is light for this checker's room: it has a room, its argv is the mission line's shape and every
    /// program its command starts is light. With no room given, no check is light (nothing is asked for room either way).
    pub fn is_light(&self, check: &CheckSpec) -> bool {
        self.room.as_ref().is_some_and(|room| is_light_check(room, &check.argv))
    }

    /// The variables the next check is started with: the parent's, less what the rule drops.
    /// `NK_CHECK=1` is set after this, so the rule never takes it away.
    pub fn environment(&self) -> Vec<(OsString, OsString)> {
        match &self.parent {
            Some(vars) => inherited_env(vars.clone(), &self.pass_env),
            None => inherited_env(std::env::vars_os(), &self.pass_env),
        }
    }

    /// The profile the check run in `workdir` is started under, when it has one, and the notes about the wall. No wall, or a wall that
    /// lists nothing, gives no profile and no note. A wall that lists paths where `sandbox-exec` is not there gives no profile and a
    /// warning: the check runs, and says it ran without the wall. A list that cannot be made is the check's fault.
    fn read_wall_for(&self, workdir: &Path) -> Outcome<WallFor> {
        let Some(wall) = &self.wall else { return Ok((None, Vec::new())) };
        let paths = wall.paths(workdir)?;
        if paths.is_empty() && wall.no_write().is_empty() {
            return Ok((None, Vec::new()));
        }
        if !Path::new(wall::SANDBOX_EXEC).is_file() {
            let note = format!("{} is not here, so this check ran without the wall that keeps a command from reading your sign-in files", wall::SANDBOX_EXEC);
            return Ok((None, vec![(nk_core::Level::Warn, note)]));
        }
        Ok((Some(wall::profile(&paths, wall.no_write())), Vec::new()))
    }
}

impl Checker for ProcessChecker {
    /// Runs `check.argv` directly (no shell) in `workdir` with stdin closed.
    ///
    /// Returns a failed [`CheckResult`] when the command runs and fails, times out, or cannot
    /// start. Returns a `Fault` only for an empty `argv`, a `workdir` that is not a folder, a
    /// cancel (`FaultKind::Cancelled`), or a failure to supervise the process.
    fn run(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken) -> Outcome<CheckResult> {
        self.run_marked(check, workdir, cancel, &|_, _, _| Ok(()))
    }

    /// [`Checker::run`] that also tells the engine how to find the command again. `started` is
    /// called with `(0, 0, tag)` before the command is started, so that a program whose start
    /// was never written down can still be found by its tag, and with `(pid, start, tag)` the
    /// moment it runs. The command is started owned (see `nk_proc::start_owned_tagged`) and
    /// watched, and every way out ends it through the watch: what it left behind in a session of
    /// its own goes with it.
    fn run_marked(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        self.run_with(check, workdir, cancel, &[], started)
    }

    /// [`Checker::run_marked`] with variables the engine adds to the command's environment
    /// (today `NK_BASE`, the commit the work started from). They are set after the filter and
    /// after `NK_CHECK`, so the rule never takes one away and a given `NK_CHECK` wins.
    fn run_with(
        &self,
        check: &CheckSpec,
        workdir: &Path,
        cancel: &CancelToken,
        vars: &[(&str, &str)],
        started: &dyn Fn(u32, u64, u64) -> Outcome<()>,
    ) -> Outcome<CheckResult> {
        let Some(program) = check.argv.first() else {
            return Err(Fault::invalid(format!("check `{}` has an empty command", check.name)));
        };
        if !workdir.is_dir() {
            return Err(Fault::invalid(format!(
                "check `{}`: working folder {} does not exist",
                check.name,
                workdir.display()
            )));
        }
        // Variables are set after the rule that keeps credentials out, so only the engine's own
        // names may use that way in: anything else is a fault and the command is not started.
        if let Some((name, _)) = vars.iter().find(|(name, _)| !is_engine_variable(name)) {
            return Err(Fault::invalid(format!(
                "check `{}`: `{name}` is not a variable the engine may give a check (a name of capitals, digits and `_` that begins with `NK_`)",
                check.name
            )));
        }
        if cancel.is_cancelled() {
            return Err(cancelled(check));
        }

        // Room on this Mac comes before anything is started. The check's own time limit starts
        // when its command does (`began`, below), so a long wait never counts against it. The
        // room is held until this call returns, which is after the command and everything it
        // started have ended.
        // A light check (every program its command starts is in the room's list of light programs) takes no room: it
        // runs at once, takes no slot, waits for nobody and leaves no note. When the room cannot tell, the check is heavy.
        let room_held = match &self.room {
            Some(room) if !is_light_check(room, &check.argv) => Some(wait_for_room(room, check, workdir, cancel)?),
            _ => None,
        };
        // A command that holds room starts its own heavy children with `NK_ROOM_HELD=1`, so that
        // they pass straight through instead of waiting on the check that started them.
        let with_held: Vec<(&str, &str)> =
            if room_held.is_some() { vars.iter().copied().chain(std::iter::once((nk_room::HELD_VAR, "1"))).collect() } else { Vec::new() };
        let vars: &[(&str, &str)] = if room_held.is_some() { &with_held } else { vars };

        let (reader, writer) =
            std::io::pipe().map_err(|e| Fault::io(format!("check `{}`: cannot open output pipe: {e}", check.name)))?;
        let writer_for_stderr = writer
            .try_clone()
            .map_err(|e| Fault::io(format!("check `{}`: cannot open output pipe: {e}", check.name)))?;

        // The command is started under `sandbox-exec` when this checker has a wall and the wall lists something.
        let (walled, wall_notes) = self.read_wall_for(workdir)?;
        let began = Instant::now();
        let mut command = match &walled {
            Some(profile) => {
                let mut command = Command::new(wall::SANDBOX_EXEC);
                command.arg("-p").arg(profile).arg(program);
                command
            }
            None => Command::new(program),
        };
        command
            .args(&check.argv[1..])
            .current_dir(workdir)
            // Only what the rule lets through: a check is run as the person, so what the engine
            // was given to sign in with must not reach a command a planner or a worker wrote.
            .env_clear()
            .envs(self.environment())
            .env("NK_CHECK", "1")
            // The engine's own variables go last, so they always reach the command.
            .envs(vars.iter().copied())
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(writer_for_stderr);
        // The tag is told before the start: an engine that dies in between leaves a command that
        // can still be found by it. `start_owned_tagged` gives the command a session of its own
        // (it leads its own process group and has no terminal to be stopped on, see nk-proc).
        let tag = nk_proc::new_tag();
        // A record that cannot be written means the command is not started: nothing may run that
        // no later start could find.
        started(0, 0, tag)?;
        let spawned = nk_proc::start_owned_tagged(&mut command, tag);
        // The command holds the only write ends that matter. Drop ours or the reader never sees the end.
        drop(command);

        let (child, owned) = match spawned {
            Ok(started) => started,
            Err(e) => {
                return Ok(CheckResult {
                    passed: false,
                    exit_code: None,
                    duration_ms: elapsed_ms(began),
                    timed_out: false,
                    output_tail: format!("could not start `{program}`: {e}"),
                    place: None,
                    notes: wall_notes,
                });
            }
        };

        // From here on the command is ended, through the watch, and collected whatever happens,
        // an unwind included (see `Started`).
        let mut running = Started { child, owned, watch: Some(nk_proc::Watch::start(&owned)), status: None, over: false };
        let output = Output::start(reader);
        if let Err(fault) = started(owned.pid, owned.started, owned.tag) {
            // The second record could not be written: the command is ended and collected.
            running.end();
            output.wait(KILL_GRACE);
            return Err(fault);
        }
        let deadline = began.checked_add(Duration::from_secs(check.timeout_secs));

        let mut timed_out = false;
        let status = loop {
            // The end is looked for without collecting the command: until it is collected its
            // number is its own, and so is the session it led, so everything left in that
            // session is certainly its (see `nk_proc::Owned`). It is ended through the watch
            // first and collected after.
            if nk_proc::has_ended(&owned) {
                match running.end() {
                    Some(status) => break status,
                    None => {
                        output.wait(KILL_GRACE);
                        return Err(Fault::io(format!("check `{}`: cannot collect the command", check.name)));
                    }
                }
            }
            if cancel.is_cancelled() {
                running.end();
                output.wait(KILL_GRACE);
                return Err(cancelled(check));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                match running.end() {
                    Some(status) => break status,
                    None => {
                        output.wait(KILL_GRACE);
                        return Err(Fault::io(format!("check `{}`: cannot wait for the command", check.name)));
                    }
                }
            }
            thread::sleep(POLL);
        };

        // The command is done and has been ended with whatever it left; once the pipe closes we
        // have all of the output.
        output.wait(KILL_GRACE);

        let exit_code = status.code();
        LAST_SIGNAL.with(|signal| signal.set(status.signal()));
        let passed = exit_code == Some(0) && !timed_out;
        let mut notes = wall_notes;
        notes.extend(nested_sandbox_note(walled.is_some(), passed, output.saw_nested_sandbox_refusal()));
        Ok(CheckResult {
            passed,
            exit_code,
            duration_ms: elapsed_ms(began),
            timed_out,
            output_tail: output.tail(),
            place: None,
            notes,
        })
    }
}

/// Runs `checks` in order in `workdir` and stops after the first one that does not pass.
///
/// The failing check is the last pair returned, so a full pass returns every check and a
/// failure returns every check up to and including the one that failed. A `Fault` from the
/// checker (including a cancel) ends the run and is returned as is.
///
/// Nothing in the engine uses this function. It calls [`Checker::run`], so the checks it runs get
/// no `NK_BASE` and no `NK_PHASE_BASE`: **only the engine's own path (`nk-engine`'s
/// `run_check_marked`, through [`Checker::run_with`]) gives a check those variables.** A caller
/// that needs them calls `run_with` itself.
pub fn run_all(
    checker: &dyn Checker,
    checks: &[CheckSpec],
    workdir: &Path,
    cancel: &CancelToken,
) -> Outcome<Vec<(CheckSpec, CheckResult)>> {
    let mut results = Vec::with_capacity(checks.len());
    for check in checks {
        let result = checker.run(check, workdir, cancel)?;
        let passed = result.passed;
        results.push((check.clone(), result));
        if !passed {
            break;
        }
    }
    Ok(results)
}

/// Whether `name` is one the engine may give a check through `run_with`: it begins with `NK_`, has
/// something after that, and is made of capital letters, digits and `_` only. The environment rule
/// (see `env.rs`) is not applied to these, so nothing else may use this way in.
fn is_engine_variable(name: &str) -> bool {
    name.strip_prefix("NK_").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
}

/// Waits for room on this Mac for `check`. A wait that was long enough to matter is left as a
/// note on this thread (see `nk_room::take_wait_notes`). A cancel is the check's cancel; settings
/// the room refuses fail the check with the room's own words, which name the key.
fn wait_for_room(room: &nk_room::Room, check: &CheckSpec, workdir: &Path, cancel: &CancelToken) -> Outcome<nk_room::Held> {
    let name = format!("check {}", check.name);
    match room.acquire_in(&name, workdir, cancel, &mut |_| {}) {
        Ok(held) => {
            if let Some(note) = held.note() {
                nk_room::record_wait_note(note);
            }
            Ok(held)
        }
        Err(fault) if fault.kind == FaultKind::Cancelled => Err(cancelled(check)),
        Err(fault) => Err(Fault::new(fault.kind, format!("check `{}`: {}", check.name, fault.message))),
    }
}

/// Whether a check is light: its argv is `bash -o pipefail -c <command>` (the shape a mission line gives; any other shape
/// cannot be read, so it is heavy) and every program the command starts is in the room's list of light programs.
fn is_light_check(room: &nk_room::Room, argv: &[String]) -> bool {
    match argv {
        [bash, o, pipefail, c, command] if bash == "bash" && o == "-o" && pipefail == "pipefail" && c == "-c" => room.is_light(command),
        _ => false,
    }
}

fn cancelled(check: &CheckSpec) -> Fault {
    Fault::new(FaultKind::Cancelled, format!("check `{}` was cancelled", check.name))
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// A command that was started owned (see `nk_proc::start_owned_tagged`) and is watched. It is
/// ended through the watch and collected by [`Started::end`], and by being dropped without that
/// (an unwind, an early return): nothing a check started may be left running in the workspace.
struct Started {
    child: Child,
    owned: nk_proc::Owned,
    watch: Option<nk_proc::Watch>,
    status: Option<std::process::ExitStatus>,
    over: bool,
}

impl Started {
    /// Ends the command and everything that is proven to be its (see `nk_proc::Watch::end`), whether
    /// the command is still there or ended by itself and has not been collected yet, and then
    /// collects it. Done once; later calls give the same status. What the watch found that it could
    /// not end is not told to anyone: a check has no event of its own to say it in.
    fn end(&mut self) -> Option<std::process::ExitStatus> {
        if !self.over {
            self.over = true;
            match self.watch.take() {
                Some(watch) => {
                    let _ = watch.end();
                }
                None => {
                    let _ = nk_proc::end_owned(&self.owned);
                }
            }
            // Covers the case where the signal did not reach it; harmless if it is already dead.
            let _ = self.child.kill();
            self.status = self.child.wait().ok();
        }
        self.status
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// The last bytes of a stream, never holding much more than [`KEEP_BYTES`].
#[derive(Default)]
struct Ring {
    bytes: Vec<u8>,
}

impl Ring {
    /// Adds output, dropping the oldest bytes once there is twice what we need.
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > KEEP_BYTES * 2 {
            let excess = self.bytes.len() - KEEP_BYTES;
            self.bytes.drain(..excess);
        }
    }

    /// The last [`OUTPUT_TAIL_CHARS`] characters, with invalid UTF-8 replaced.
    fn tail(&self) -> String {
        let start = self.bytes.len().saturating_sub(KEEP_BYTES);
        let text = String::from_utf8_lossy(&self.bytes[start..]);
        match text.char_indices().rev().nth(OUTPUT_TAIL_CHARS - 1) {
            Some((at, _)) => text[at..].to_string(),
            None => text.into_owned(),
        }
    }
}

/// The note for a check that started a sandbox of its own: only when it ran under a wall, did not pass, and printed the marker.
fn nested_sandbox_note(walled: bool, passed: bool, marker_seen: bool) -> Option<(nk_core::Level, String)> {
    (walled && !passed && marker_seen).then(|| (nk_core::Level::Warn, NESTED_SANDBOX_NOTE.to_string()))
}

/// Looks for [`NESTED_SANDBOX_MARKER`] in output read in chunks, keeping the last bytes of each chunk so a marker split across
/// two reads is still found.
#[derive(Default)]
struct MarkerScan {
    carry: Vec<u8>,
    found: bool,
}

impl MarkerScan {
    /// Takes the next chunk; true once the marker has been seen in all that was fed.
    fn feed(&mut self, bytes: &[u8]) -> bool {
        if self.found {
            return true;
        }
        let marker = NESTED_SANDBOX_MARKER.as_bytes();
        self.carry.extend_from_slice(bytes);
        if self.carry.windows(marker.len()).any(|w| w == marker) {
            self.found = true;
            self.carry = Vec::new();
        } else if self.carry.len() >= marker.len() {
            let keep = marker.len() - 1;
            self.carry.drain(..self.carry.len() - keep);
        }
        self.found
    }
}

/// A background thread that drains the command's output into a [`Ring`].
struct Output {
    ring: Arc<Mutex<Ring>>,
    marker_seen: Arc<std::sync::atomic::AtomicBool>,
    finished: mpsc::Receiver<()>,
}

impl Output {
    fn start(mut reader: impl Read + Send + 'static) -> Self {
        let ring = Arc::new(Mutex::new(Ring::default()));
        let (done, finished) = mpsc::channel();
        let shared = Arc::clone(&ring);
        let marker_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&marker_seen);
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            let mut scan = MarkerScan::default();
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        shared.lock().unwrap_or_else(|p| p.into_inner()).push(&chunk[..n]);
                        if !seen.load(std::sync::atomic::Ordering::Relaxed) && scan.feed(&chunk[..n]) {
                            seen.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = done.send(());
        });
        Self { ring, marker_seen, finished }
    }

    /// Waits up to `limit` for the output to end. False means something still holds the pipe
    /// open; the reader is left to finish on its own and what it has read so far is kept.
    fn wait(&self, limit: Duration) -> bool {
        match self.finished.recv_timeout(limit) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
        }
    }

    fn saw_nested_sandbox_refusal(&self) -> bool {
        self.marker_seen.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn tail(&self) -> String {
        self.ring.lock().unwrap_or_else(|p| p.into_inner()).tail()
    }
}

#[cfg(test)]
mod after_tests;
#[cfg(test)]
mod room_tests;
#[cfg(test)]
mod light_tests;
#[cfg(test)]
mod wall_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn sh(name: &str, script: &str, timeout_secs: u64) -> CheckSpec {
        CheckSpec { name: name.into(), argv: vec!["sh".into(), "-c".into(), script.into()], timeout_secs }
    }

    fn run(check: &CheckSpec, dir: &Path) -> CheckResult {
        ProcessChecker::new().run(check, dir, &CancelToken::new()).unwrap()
    }

    /// True once no process with this id exists, waiting a little for the system to reap it.
    fn process_is_gone(pid: &str) -> bool {
        for _ in 0..200 {
            let alive = Command::new("kill")
                .args(["-0", pid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn read_pid(path: &Path) -> String {
        for _ in 0..200 {
            if let Ok(text) = fs::read_to_string(path)
                && !text.trim().is_empty()
            {
                return text.trim().to_string();
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("pid file {} never appeared", path.display());
    }

    #[test]
    fn a_command_that_exits_zero_passes() {
        let dir = tempfile::tempdir().unwrap();
        let result = run(&sh("ok", "echo hello", 10), dir.path());
        assert!(result.passed);
        assert_eq!(result.exit_code, Some(0));
        assert!(!result.timed_out);
        assert_eq!(result.output_tail, "hello\n");
    }

    #[test]
    fn a_command_that_exits_nonzero_fails_with_its_code_and_output() {
        let dir = tempfile::tempdir().unwrap();
        let result = run(&sh("bad", "echo 2 failed; exit 3", 10), dir.path());
        assert!(!result.passed);
        assert_eq!(result.exit_code, Some(3));
        assert!(!result.timed_out);
        assert_eq!(result.output_tail, "2 failed\n");
    }

    #[test]
    fn a_command_killed_by_a_signal_has_no_exit_code_and_fails() {
        let dir = tempfile::tempdir().unwrap();
        let result = run(&sh("sig", "kill -9 $$", 10), dir.path());
        assert!(!result.passed);
        assert_eq!(result.exit_code, None);
        assert!(!result.timed_out);
    }

    #[test]
    fn a_command_that_is_not_found_is_a_failed_check_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let check = CheckSpec { name: "nope".into(), argv: vec!["nk-no-such-program-xyz".into()], timeout_secs: 5 };
        let result = run(&check, dir.path());
        assert!(!result.passed);
        assert_eq!(result.exit_code, None);
        assert!(!result.timed_out);
        assert!(result.output_tail.contains("nk-no-such-program-xyz"), "{}", result.output_tail);
        assert!(result.output_tail.contains("could not start"), "{}", result.output_tail);
    }

    #[test]
    fn a_missing_working_folder_is_an_invalid_fault() {
        let dir = tempfile::tempdir().unwrap();
        let gone: PathBuf = dir.path().join("not-here");
        let fault = ProcessChecker::new().run(&sh("x", "true", 5), &gone, &CancelToken::new()).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Invalid);
    }

    #[test]
    fn a_working_folder_that_is_a_file_is_an_invalid_fault() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, "x").unwrap();
        let fault = ProcessChecker::new().run(&sh("x", "true", 5), &file, &CancelToken::new()).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Invalid);
    }

    #[test]
    fn an_empty_command_is_an_invalid_fault() {
        let dir = tempfile::tempdir().unwrap();
        let check = CheckSpec { name: "empty".into(), argv: vec![], timeout_secs: 5 };
        let fault = ProcessChecker::new().run(&check, dir.path(), &CancelToken::new()).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Invalid);
        assert!(fault.message.contains("empty"), "{}", fault.message);
    }

    #[test]
    fn the_command_runs_in_the_working_folder() {
        let dir = tempfile::tempdir().unwrap();
        let result = run(&sh("cwd", "touch marker", 10), dir.path());
        assert!(result.passed);
        assert!(dir.path().join("marker").exists());
    }

    #[test]
    fn the_environment_is_the_parents_plus_nk_check() {
        let dir = tempfile::tempdir().unwrap();
        let result = run(&sh("env", "echo \"$NK_CHECK\"; [ -n \"$PATH\" ] && echo path-set", 10), dir.path());
        assert!(result.passed, "{}", result.output_tail);
        assert_eq!(result.output_tail, "1\npath-set\n");
    }

    /// The names a check sees when its parent has exactly `parent`.
    fn names_seen(checker: ProcessChecker, parent: &[(&str, &str)], dir: &Path) -> Vec<String> {
        let vars = parent.iter().map(|(n, v)| (OsString::from(n), OsString::from(v))).collect();
        let result = checker.with_parent_environment(vars).run(&sh("env", "env | cut -d= -f1 | sort", 10), dir, &CancelToken::new()).unwrap();
        assert!(result.passed, "{}", result.output_tail);
        // `NK_OWNED_<tag>` marks the command as the engine's: it is not the parent's.
        result.output_tail.lines().filter(|l| !matches!(*l, "PWD" | "SHLVL" | "_" | "OLDPWD") && !l.starts_with("NK_OWNED_")).map(str::to_string).collect()
    }

    /// Round 4, item 2: a check is a command run as the person, and it started with the engine's
    /// whole environment, so a credential in the engine's parent reached a command a planner or a
    /// worker had written.
    #[test]
    fn a_check_does_not_inherit_a_variable_that_carries_a_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let seen = names_seen(
            ProcessChecker::new(),
            &[("PATH", "/usr/bin:/bin"), ("HOME", "/h"), ("CREW_TOKEN", "t"), ("MY_SECRET", "s"), ("ANTHROPIC_API_KEY", "k"), ("DATABASE_URL", "postgres://u:p@h/d"), ("TERM_SESSION_ID", "w0")],
            dir.path(),
        );
        assert_eq!(seen, ["HOME", "NK_CHECK", "PATH", "TERM_SESSION_ID"], "nothing else, and no value of the dropped ones");
    }

    #[test]
    fn a_name_passed_through_reaches_the_check_and_only_that_name() {
        let dir = tempfile::tempdir().unwrap();
        let seen = names_seen(
            ProcessChecker::new().with_pass_env(vec!["GH_TOKEN".into()]),
            &[("PATH", "/usr/bin:/bin"), ("GH_TOKEN", "t"), ("GH_TOKEN2", "t")],
            dir.path(),
        );
        assert_eq!(seen, ["GH_TOKEN", "NK_CHECK", "PATH"]);
    }

    #[test]
    fn stdin_is_closed_so_a_reader_sees_end_of_input() {
        let dir = tempfile::tempdir().unwrap();
        let check = CheckSpec { name: "cat".into(), argv: vec!["cat".into()], timeout_secs: 5 };
        let result = run(&check, dir.path());
        assert!(result.passed);
        assert!(!result.timed_out);
        assert_eq!(result.output_tail, "");
    }

    #[test]
    fn stdout_and_stderr_are_captured_together_in_the_order_written() {
        let dir = tempfile::tempdir().unwrap();
        let script = "echo one; echo two >&2; echo three; echo four >&2";
        let result = run(&sh("mix", script, 10), dir.path());
        assert_eq!(result.output_tail, "one\ntwo\nthree\nfour\n");
    }

    #[test]
    fn invalid_utf8_is_replaced_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let result = run(&sh("bin", "printf 'ok \\377\\376 done'", 10), dir.path());
        assert!(result.passed);
        assert!(result.output_tail.starts_with("ok "), "{}", result.output_tail);
        assert!(result.output_tail.contains('\u{FFFD}'));
        assert!(result.output_tail.ends_with(" done"));
    }

    #[test]
    fn huge_output_keeps_only_the_last_four_thousand_characters() {
        let dir = tempfile::tempdir().unwrap();
        let script = "yes abcdefghijklmnopqrstuvwxyz | head -n 2000000; echo THE-END";
        let result = run(&sh("huge", script, 60), dir.path());
        assert!(result.passed);
        assert_eq!(result.output_tail.chars().count(), OUTPUT_TAIL_CHARS);
        assert!(result.output_tail.ends_with("abcdefghijklmnopqrstuvwxyz\nTHE-END\n"));
    }

    #[test]
    fn the_tail_is_cut_on_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let script = "yes 'éééééééééé' | head -n 2000 | tr -d '\\n'";
        let result = run(&sh("multibyte", script, 30), dir.path());
        assert!(result.passed);
        assert_eq!(result.output_tail.chars().count(), OUTPUT_TAIL_CHARS);
        assert!(result.output_tail.chars().all(|c| c == 'é'), "cut in the middle of a character");
    }

    #[test]
    fn output_shorter_than_the_limit_is_returned_whole() {
        let dir = tempfile::tempdir().unwrap();
        let result = run(&sh("short", "printf 'a%.0s' $(seq 1 3999)", 10), dir.path());
        assert_eq!(result.output_tail.len(), 3999);
    }

    #[test]
    fn the_ring_never_holds_much_more_than_it_needs() {
        let mut ring = Ring::default();
        let chunk = [b'x'; 8192];
        for _ in 0..10_000 {
            ring.push(&chunk);
            assert!(ring.bytes.len() <= KEEP_BYTES * 2 + chunk.len());
        }
        ring.push(b"tail");
        let tail = ring.tail();
        assert_eq!(tail.chars().count(), OUTPUT_TAIL_CHARS);
        assert!(tail.ends_with("xxtail"));
    }

    #[test]
    fn the_ring_tail_of_four_byte_characters_is_whole_characters() {
        let mut ring = Ring::default();
        for _ in 0..20_000 {
            ring.push("😀".as_bytes());
        }
        let tail = ring.tail();
        assert_eq!(tail.chars().count(), OUTPUT_TAIL_CHARS);
        assert!(tail.chars().all(|c| c == '😀'));
    }

    #[test]
    fn a_timeout_fails_the_check_and_leaves_no_child_behind() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let check = CheckSpec {
            name: "hang".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "echo started; sleep 300 & echo $! > \"$1\"; wait".into(),
                "sh".into(),
                pid_file.display().to_string(),
            ],
            timeout_secs: 1,
        };
        let began = Instant::now();
        let result = run(&check, dir.path());
        assert!(began.elapsed() < Duration::from_secs(10), "took {:?}", began.elapsed());
        assert!(result.timed_out);
        assert!(!result.passed);
        assert_eq!(result.exit_code, None);
        assert_eq!(result.output_tail, "started\n");
        assert!(process_is_gone(&read_pid(&pid_file)), "the sleeping child survived the timeout");
    }

    #[test]
    fn a_command_that_exits_but_leaves_a_child_holding_its_output_does_not_hang_and_the_child_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let check = CheckSpec {
            name: "leaver".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "echo done; sleep 300 & echo $! > \"$1\"; exit 0".into(),
                "sh".into(),
                pid_file.display().to_string(),
            ],
            timeout_secs: 60,
        };
        let began = Instant::now();
        let result = run(&check, dir.path());
        assert!(began.elapsed() < Duration::from_secs(10), "took {:?}", began.elapsed());
        assert!(result.passed);
        assert_eq!(result.output_tail, "done\n");
        assert!(process_is_gone(&read_pid(&pid_file)), "the leftover child survived");
    }

    #[test]
    fn cancelling_mid_run_stops_the_command_and_its_children_and_returns_a_cancelled_fault() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let check = CheckSpec {
            name: "long".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "sleep 300 & echo $! > \"$1\"; wait".into(),
                "sh".into(),
                pid_file.display().to_string(),
            ],
            timeout_secs: 120,
        };
        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            trigger.cancel();
        });
        let began = Instant::now();
        let fault = ProcessChecker::new().run(&check, dir.path(), &cancel).unwrap_err();
        handle.join().unwrap();
        assert_eq!(fault.kind, FaultKind::Cancelled);
        assert!(began.elapsed() < Duration::from_secs(10), "took {:?}", began.elapsed());
        assert!(process_is_gone(&read_pid(&pid_file)), "the sleeping child survived the cancel");
    }

    #[test]
    fn a_run_that_is_already_cancelled_does_not_start_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        let fault = ProcessChecker::new().run(&sh("x", "touch ran", 5), dir.path(), &cancel).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Cancelled);
        assert!(!dir.path().join("ran").exists());
    }

    /// A checker that hands back canned results and remembers what it was asked to run.
    struct Scripted {
        results: Mutex<Vec<Outcome<CheckResult>>>,
        asked: Mutex<Vec<String>>,
    }

    impl Scripted {
        fn new(results: Vec<Outcome<CheckResult>>) -> Self {
            Self { results: Mutex::new(results), asked: Mutex::new(Vec::new()) }
        }
    }

    impl Checker for Scripted {
        fn run(&self, check: &CheckSpec, _dir: &Path, _cancel: &CancelToken) -> Outcome<CheckResult> {
            self.asked.lock().unwrap().push(check.name.clone());
            self.results.lock().unwrap().remove(0)
        }
    }

    fn result(passed: bool) -> CheckResult {
        CheckResult {
            passed,
            exit_code: Some(if passed { 0 } else { 1 }),
            duration_ms: 1,
            timed_out: false,
            output_tail: String::new(),
            place: None,
            notes: Vec::new(),
        }
    }

    fn named(name: &str) -> CheckSpec {
        CheckSpec { name: name.into(), argv: vec!["x".into()], timeout_secs: 1 }
    }

    #[test]
    fn run_all_runs_every_check_in_order_when_all_pass() {
        let fake = Scripted::new(vec![Ok(result(true)), Ok(result(true)), Ok(result(true))]);
        let checks = [named("a"), named("b"), named("c")];
        let out = run_all(&fake, &checks, Path::new("."), &CancelToken::new()).unwrap();
        assert_eq!(out.iter().map(|(c, _)| c.name.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert!(out.iter().all(|(_, r)| r.passed));
        assert_eq!(*fake.asked.lock().unwrap(), ["a", "b", "c"]);
    }

    #[test]
    fn run_all_stops_at_the_first_failure_and_includes_it() {
        let fake = Scripted::new(vec![Ok(result(true)), Ok(result(false)), Ok(result(true))]);
        let checks = [named("a"), named("b"), named("c")];
        let out = run_all(&fake, &checks, Path::new("."), &CancelToken::new()).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].0.name, "b");
        assert!(!out[1].1.passed);
        assert_eq!(*fake.asked.lock().unwrap(), ["a", "b"]);
    }

    #[test]
    fn run_all_with_no_checks_returns_nothing() {
        let fake = Scripted::new(vec![]);
        let out = run_all(&fake, &[], Path::new("."), &CancelToken::new()).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn run_all_passes_a_fault_straight_through() {
        let fake = Scripted::new(vec![Ok(result(true)), Err(Fault::invalid("boom"))]);
        let checks = [named("a"), named("b"), named("c")];
        let fault = run_all(&fake, &checks, Path::new("."), &CancelToken::new()).unwrap_err();
        assert_eq!(fault.message, "boom");
        assert_eq!(*fake.asked.lock().unwrap(), ["a", "b"]);
    }

    #[test]
    fn run_all_with_real_commands_does_not_run_checks_after_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let checks = [sh("first", "true", 10), sh("second", "echo broken; exit 1", 10), sh("third", "touch third-ran", 10)];
        let out = run_all(&ProcessChecker::new(), &checks, dir.path(), &CancelToken::new()).unwrap();
        assert_eq!(out.len(), 2);
        assert!(out[0].1.passed);
        assert!(!out[1].1.passed);
        assert_eq!(out[1].1.output_tail, "broken\n");
        assert!(!dir.path().join("third-ran").exists());
    }
}
