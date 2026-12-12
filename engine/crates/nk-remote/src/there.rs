//! Running one check on the machine, and keeping the machine.
//!
//! [`Remote`] holds the settings and does everything that needs the tool: find the machine by name (`sessions`) or make it
//! (`new`, after the balance is read), put the runner on it, send the workspace and the extra files, run the setup once, start the
//! check's command and ask for its result, end the command on a cancel or a fault, and stop the machine. It never decides to run a
//! check here: anything that is not the command's own verdict comes back as [`There::Fault`] (or [`There::Busy`], when another
//! check holds the machine) and the caller (`RemoteChecker`, or `nk remote check`, which never falls back) decides what that means.
//!
//! **The tool can reach into the machine only through `colab exec`** (`ssh` is refused). `exec` runs one Python file as one cell in
//! the machine's one kernel, one cell at a time, and the exit code of the call says nothing about the cell. So every call into the
//! machine is a small cell nk writes for that one call (what the runner is told goes in as base64 data), that runs the runner as a
//! child and prints what it printed; **a call is answered only when its output holds the marked line that was asked for** (`NK-...`,
//! and for a result the id and the nonce of the job). No cell takes longer than 10 s: the runner starts a supervisor, detached from
//! the call, that does the work and writes a result file, and nk asks for the file again and again (`start`, then `result`).
//!
//! One check uses the machine at a time, across every nk process on this Mac, by the lock in the state folder.

use crate::send::{Packed, gzip, gzip_bytes, manifest_json, plan, write_tar};
use crate::settings::{RemoteSettings, RepoRule, fnv, real, repo_key};
use crate::sha256::Sha256;
use crate::state::{SlotUse, State};
use crate::tool::{Call, CallLock, Called, KEEP_BYTES, call_serialized};
use nk_core::{CancelToken, CheckResult, CheckSpec, FaultKind, Outcome, now_ms};
use nk_proc::HeldLock;
use serde_json::{Value, json};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The runner nk puts on the machine.
pub const RUNNER: &str = include_str!("runner.py");

/// How many times in all (the first and the sends again) one part of an upload is tried before the check runs here.
const PART_TRIES: usize = 3;
/// How many times a `start` that got no answer is asked again before it is a fault.
const START_TRIES: usize = 3;
/// How many calls in a row may get no marked answer before the machine is given up on.
const SILENT_CALLS: usize = 3;
/// What the runner is given to do in one call, in seconds (the longest wait it makes is 8): no cell stays in the kernel longer than 10.
const RUNNER_CALL_SECS: u64 = 9;

/// How long each call to the tool may take, and the other waits. The defaults are the brief's; tests make them short.
#[derive(Clone, Debug)]
pub struct Limits {
    /// `sessions` and `usage`.
    pub quick: Duration,
    /// `new`.
    pub make: Duration,
    /// The upload of the workspace.
    pub upload_workspace: Duration,
    /// The upload of one extra file.
    pub upload_extra: Duration,
    /// `stop`.
    pub stop: Duration,
    /// The one call that asks the machine to end a command after a cancel or a fault.
    pub end: Duration,
    /// Making the machine's folder and putting the runner on it.
    pub prepare: Duration,
    /// All the setup commands of a repository together.
    pub setup: Duration,
    /// One `exec` call (a cell). Its idle limit, `--timeout`, is [`Limits::cell_idle`].
    pub cell: Duration,
    /// The `--timeout` given to `exec`, in seconds: how long a cell may print nothing.
    pub cell_idle: u64,
    /// How long after the check's time limit (or the setup's) nk still waits for the result.
    pub job_grace: Duration,
    /// How long one ask for the result file waits on the machine (8 s at most).
    pub result_poll: Duration,
    /// How long a check waits for the machine's lock before it runs here.
    pub lock_wait: Duration,
    /// How long no check tries the machine after a fault.
    pub pause: Duration,
    /// How old a balance may be before it is read again.
    pub balance_every: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            quick: Duration::from_secs(30),
            make: Duration::from_secs(180),
            upload_workspace: Duration::from_secs(300),
            upload_extra: Duration::from_secs(900),
            stop: Duration::from_secs(120),
            end: Duration::from_secs(30),
            prepare: Duration::from_secs(60),
            setup: Duration::from_secs(600),
            cell: Duration::from_secs(45),
            cell_idle: 30,
            job_grace: Duration::from_secs(120),
            result_poll: Duration::from_secs(8),
            lock_wait: Duration::from_secs(120),
            pause: Duration::from_secs(300),
            balance_every: Duration::from_secs(600),
        }
    }
}

/// The waits that matter only with `checks_at_once` 2 or more. They are kept apart from [`Limits`] so that every `Limits` that
/// was ever written stays whole. The defaults are the brief's; tests make them short.
#[derive(Clone, Debug)]
pub struct AtOnce {
    /// How long a call waits for its turn at the tool (`call.lock`). Not counted in the call's own limit; when it runs out the call is
    /// not made and counts as not answered.
    pub call_wait: Duration,
    /// How often, at most, a check that waits for its result writes the last use again (an older nk, as the loop, reads it).
    pub touch_every: Duration,
    /// The longest a cell may wait on the machine, in seconds: no cell stays in the kernel longer (with 1 it is 8).
    pub cell_secs: u64,
}

impl Default for AtOnce {
    fn default() -> Self {
        AtOnce { call_wait: Duration::from_secs(60), touch_every: Duration::from_secs(60), cell_secs: 3 }
    }
}

/// How long a cell may wait on the machine when only one check is there at a time.
const CELL_SECS_ALONE: u64 = 8;

/// A check's verdict from the machine.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    /// What the command did there; its `place` is the machine's name. Its notes are empty: [`Verdict::sent`] says what was sent.
    pub result: CheckResult,
    /// How long sending took, in seconds. It is not in the result's `duration_ms`.
    pub send_secs: f64,
    /// What was sent.
    pub sent: Packed,
    /// The slot the check had on the machine, or `None` when one check at a time uses it.
    pub slot: Option<u32>,
}

impl Verdict {
    /// The note that says what was sent and how long it took. With a slot it names it (`to nk-checks (slot 2) in 20.9 s`).
    pub fn sent_note(&self, machine: &str) -> String {
        let place = match self.slot {
            Some(slot) => format!("{machine} (slot {slot})"),
            None => machine.to_string(),
        };
        let sent = &self.sent;
        let mut text = if sent.files == 0 && sent.total > 0 {
            format!("sent 0 of {} file(s) (the machine had them all) in {:.1} s to {place}", with_commas(sent.total), self.send_secs)
        } else if sent.whole && sent.total > 0 {
            format!(
                "sent {} of {} file(s), {} (the copy there was empty: the whole workspace was sent) in {:.1} s to {place}",
                with_commas(sent.files),
                with_commas(sent.total),
                human_bytes(sent.bytes),
                self.send_secs
            )
        } else {
            format!("sent {} of {} file(s), {} in {:.1} s to {place}", with_commas(sent.files), with_commas(sent.total), human_bytes(sent.bytes), self.send_secs)
        };
        if sent.allowed_also > 0 {
            text.push_str(&format!("; {} file(s) named like secrets sent because `send_also` names them", sent.allowed_also));
        }
        if self.sent.secrets_left_out > 0 {
            text.push_str(&format!("; left out {} file(s) named like secrets (.env, keys, certificates)", self.sent.secrets_left_out));
        }
        if self.sent.links_left_out > 0 {
            text.push_str(&format!("; left out {} link(s) that point outside the workspace", self.sent.links_left_out));
        }
        if self.sent.hard_links_left_out > 0 {
            text.push_str(&format!("; left out {} file(s) with more than one hard link", self.sent.hard_links_left_out));
        }
        text
    }
}

/// What came of asking the machine.
#[derive(Clone, Debug, PartialEq)]
pub enum There {
    /// The command's own verdict.
    Verdict(Verdict),
    /// Anything that is not the command's verdict: why.
    Fault(String),
    /// Another check held the machine for the whole wait. The machine is fine, only busy: not a fault, and nothing is paused.
    Busy(String),
    /// The run was cancelled; the call in flight is ended and the machine was asked once to end the command.
    Cancelled,
}

/// Where a machine stands, for `nk remote status`.
#[derive(Clone, Debug, PartialEq)]
pub enum MachineState {
    /// It is there; this is its endpoint.
    Up(String),
    /// The tool answered and it is not there.
    Down,
    /// The tool could not say (why).
    Unknown(String),
}

/// What `nk remote status` reports, apart from the settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    /// Whether the tool's file is there and can be run.
    pub program_found: bool,
    /// The machine.
    pub machine: MachineState,
    /// The balance in compute units, or why it could not be read.
    pub balance: Result<f64, String>,
    /// When the machine was last used, in milliseconds.
    pub last_use_ms: Option<u64>,
    /// Until when remote checks are paused, and why.
    pub paused: Option<(u64, String)>,
}

/// One slot, for `nk remote status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotView {
    /// The slot's number, from 1.
    pub slot: u32,
    /// Whether a check holds it.
    pub using: SlotUse,
    /// The copies it holds: the repository (as listed) and the workspace whose files were last put there.
    pub copies: Vec<(String, String)>,
}

/// What stopping the machine found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    /// The machine was there and is stopped.
    Stopped,
    /// There was no such machine.
    NotRunning,
}

/// What the loop's look at an idle machine did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleStop {
    /// The machine has not been unused for long enough (or was never used by this nk).
    NotDue,
    /// A check holds the lock: not stopped.
    Busy,
    /// Unused past the limit: stopped.
    Stopped,
    /// Unused past the limit, and it was not there.
    NotRunning,
    /// Unused past the limit and the stop failed (why); it is tried again on a later turn.
    Failed(String),
}

/// Why a step did not give the command's verdict.
enum Stop {
    Fault(String),
    /// Another check held the machine for the whole wait.
    Busy(String),
    /// A call waited out its turn at the tool and was not made: the tool was busy with another check's call, and nothing was asked
    /// of the machine, so it is never the machine's silence and never a fault of it.
    NoTurn(String),
    Cancelled,
    /// The log refused a record: it is the check's fault and stops the run.
    Hard(nk_core::Fault),
}

type Step<T> = Result<T, Stop>;

fn soft(fault: nk_core::Fault) -> Stop {
    if fault.kind == FaultKind::Cancelled { Stop::Cancelled } else { Stop::Fault(fault.message) }
}

/// What a call to the tool printed.
struct ToolOut {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// What every call made for a check is given: the cancel, and where the engine is told about each program that is started.
#[derive(Clone, Copy)]
struct Ctx<'a> {
    cancel: &'a CancelToken,
    started: &'a dyn Fn(u32, u64, u64) -> Outcome<()>,
    /// How long a call waits for its turn at the tool (with slots); `None` is [`AtOnce::call_wait`]. Only the `end` of a command asks for more.
    wait: Option<Duration>,
}

/// Tells nobody (a call that is not made for a check).
fn nobody(_: u32, _: u64, _: u64) -> Outcome<()> {
    Ok(())
}

/// What a call into the machine said about the job it was asked about.
enum Said {
    /// The result file, whole (its id and nonce are the job's).
    Result(Value),
    /// Not done yet; how long the command has run there, in seconds, once it has begun.
    Pending(Option<f64>),
    /// There is no such job on the machine.
    Gone,
}

/// The tool, the settings and the state: everything that needs the machine.
#[derive(Clone, Debug)]
pub struct Remote {
    settings: std::sync::Arc<RemoteSettings>,
    state: State,
    git: PathBuf,
    limits: Limits,
    at_once: AtOnce,
}

impl Remote {
    /// A remote for these settings, keeping its state beside the settings file and listing files with the `git` on `PATH`.
    pub fn new(settings: std::sync::Arc<RemoteSettings>) -> Remote {
        let state = State::new(settings.state_dir());
        Remote { settings, state, git: PathBuf::from("git"), limits: Limits::default(), at_once: AtOnce::default() }
    }

    /// Other waits for `checks_at_once` 2 or more (tests make them short).
    #[must_use]
    pub fn with_at_once(mut self, at_once: AtOnce) -> Remote {
        self.at_once = at_once;
        self
    }

    /// Whether several checks may be on the machine at once, each in a slot (`checks_at_once` 2 or more). With 1 nothing here is used.
    pub fn slotted(&self) -> bool {
        self.settings.checks_at_once >= 2
    }

    /// The longest a cell may wait on the machine, in seconds.
    fn cell_cap(&self) -> u64 {
        if self.slotted() { self.at_once.cell_secs.clamp(1, CELL_SECS_ALONE) } else { CELL_SECS_ALONE }
    }

    /// Other limits (tests make them short).
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Remote {
        self.limits = limits;
        self
    }

    /// Another folder for the state.
    #[must_use]
    pub fn with_state(mut self, state: State) -> Remote {
        self.state = state;
        self
    }

    /// Another `git`.
    #[must_use]
    pub fn with_git(mut self, git: impl Into<PathBuf>) -> Remote {
        self.git = git.into();
        self
    }

    /// The `git` that lists the files to send.
    pub fn git(&self) -> &Path {
        &self.git
    }

    /// The settings.
    pub fn settings(&self) -> &RemoteSettings {
        &self.settings
    }

    /// The state.
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The limits.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    // ------------------------------------------------------------------------------------------- calls

    /// One call to the tool. A record that `started` refused makes it a hard stop.
    fn raw(&self, args: &[String], stdin: Option<&[u8]>, limit: Duration, ctx: &Ctx<'_>) -> Step<Called> {
        let refused = Cell::new(false);
        let wrapped = |pid: u32, begun: u64, tag: u64| -> Outcome<()> { (ctx.started)(pid, begun, tag).inspect_err(|_| refused.set(true)) };
        let spec = Call { program: &self.settings.program, args, stdin, dir: None, limit, keep_stdout: KEEP_BYTES, env: &[] };
        // With 2 or more checks at once the tool gets one call at a time from this Mac (nobody has seen two `colab`
        // programs run at the same moment, and its sign-in file is one nk never reads). With 1 the lock is not taken and nothing is made.
        let lock_path = self.state.call_lock_path();
        let serial = self.slotted().then_some(CallLock { path: &lock_path, wait: ctx.wait.unwrap_or(self.at_once.call_wait) });
        match call_serialized(&spec, ctx.cancel, &wrapped, serial.as_ref()) {
            Ok(called) => Ok(called),
            Err(fault) if refused.get() => Err(Stop::Hard(fault)),
            Err(fault) => Err(Stop::Fault(fault.message)),
        }
    }

    /// One call that must end by itself with an exit code (any): what it printed.
    fn exec(&self, what: &str, args: &[String], stdin: Option<&[u8]>, limit: Duration, ctx: &Ctx<'_>) -> Step<ToolOut> {
        match self.raw(args, stdin, limit, ctx)? {
            Called::Exited { code, stdout, stderr, .. } => Ok(ToolOut { code, stdout, stderr }),
            Called::TimedOut => Err(Stop::Fault(format!("`{what}` ran over its limit of {} s and was ended", limit.as_secs()))),
            Called::Cancelled => Err(Stop::Cancelled),
            Called::NotStarted(why) => Err(Stop::Fault(scrub(&why))),
            // Nothing was asked of the machine: not a fault of it.
            Called::NoTurn(why) => Err(Stop::NoTurn(scrub(&why))),
        }
    }

    /// [`Remote::exec`], and an exit code that is not 0 is a fault of the machine.
    fn exec_ok(&self, what: &str, args: &[String], stdin: Option<&[u8]>, limit: Duration, ctx: &Ctx<'_>) -> Step<ToolOut> {
        let out = self.exec(what, args, stdin, limit, ctx)?;
        if out.code == Some(0) {
            return Ok(out);
        }
        let said = if out.stderr.trim().is_empty() { &out.stdout } else { &out.stderr };
        Err(Stop::Fault(format!("`{what}` failed (exit {}): {}", out.code.map_or("none".to_string(), |c| c.to_string()), scrub(said))))
    }

    fn args(&self, parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_string()).collect()
    }

    /// The hash of the runner this nk carries: its name on the machine with slots, and what the records say is there.
    fn runner_hash() -> String {
        format!("{:016x}", fnv(RUNNER.as_bytes()))
    }

    /// Where the runner is on the machine: always `R/nk-runner-<hash>.py` (with one check at a time too), a name nothing
    /// else writes: an older nk that finds another hash in its record uploads its own runner over `R/nk-runner.py` on each of its visits,
    /// and this nk's jobs (which answer `ask` and carry a manifest) must never be run by that one.
    ///
    /// The runner now answers `ask` jobs, which no older runner does, so with 1 too it has the name of its own hash and the record
    /// of the slotted way: an older nk (one check at a time) that overwrites `R/nk-runner.py` with its own runner does not take this one's.
    fn runner_path(&self) -> String {
        format!("{}/nk-runner-{}.py", self.settings.remote_root, Self::runner_hash())
    }

    /// Runs `kind` as a cell on the machine: a small Python file written for this one call, removed after it. `data` is what the cell
    /// is told, as JSON in base64 (no text of it is ever pasted into the code). The call is `colab exec -s NAME -f FILE --timeout N`.
    /// Its exit code is not looked at (the tool gives 0 whenever the cell ran): the caller looks for the marked line it asked for.
    fn cell(&self, kind: &str, code: &str, data: &Value, ctx: &Ctx<'_>, limit: Duration) -> Step<ToolOut> {
        self.state.sweep_old_cells();
        let file = CellFile(self.state.dir().join(format!("cell-{:016x}.py", nk_proc::new_tag())));
        let source = format!(
            "# nk cell, written for one call and removed after it\n# nk-cell: {kind}\nimport base64, json, subprocess, sys\n_a = json.loads(base64.b64decode(\"{}\").decode())\n{code}",
            base64(data.to_string().as_bytes())
        );
        // Made for this one call and for nobody else to read: it holds the command, the repository's `env` values and the nonce.
        let written = std::fs::create_dir_all(self.state.dir()).and_then(|()| {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file.0)?.write_all(source.as_bytes())
        });
        written.map_err(|e| Stop::Fault(format!("cannot write {}: {e}", file.0.display())))?;
        let args = vec![
            "exec".to_string(),
            "-s".to_string(),
            self.settings.machine.clone(),
            "-f".to_string(),
            file.0.display().to_string(),
            "--timeout".to_string(),
            self.limits.cell_idle.to_string(),
        ];
        self.exec(&format!("colab exec ({kind})"), &args, None, limit, ctx)
    }

    /// One call of the runner on the machine: `argv` for the runner, `stdin` for it, and what it printed.
    fn runner(&self, kind: &str, argv: &[String], stdin: Option<&str>, ctx: &Ctx<'_>, limit: Duration) -> Step<ToolOut> {
        const CODE: &str = "try:\n    _p = subprocess.run([sys.executable, _a[\"runner\"]] + _a[\"argv\"], input=_a[\"stdin\"].encode(), capture_output=True, timeout=_a[\"secs\"])\n    sys.stdout.write(_p.stdout.decode(\"utf-8\", \"replace\"))\n    sys.stderr.write(_p.stderr.decode(\"utf-8\", \"replace\"))\nexcept subprocess.TimeoutExpired:\n    sys.stderr.write(\"nk cell: the runner ran over its limit\\n\")\n";
        // Only the ask for a result waits on the machine, and with slots it waits at most the cell cap (3 s) and is given a second more.
        // A `start` and an `end` wait for nothing, so they keep the guard they had: a `start` cut between the rename of the job's folder and
        // the start of its supervisor is a fault, and a short guard made it likelier.
        let secs = if self.slotted() && kind == "result" { self.cell_cap() + 1 } else { RUNNER_CALL_SECS };
        let data = json!({"runner": self.runner_path(), "argv": argv, "stdin": stdin.unwrap_or(""), "secs": secs});
        self.cell(kind, CODE, &data, ctx, limit)
    }

    // ------------------------------------------------------------------------------------------- the machine

    /// The endpoint of the machine when it is there.
    fn find_machine(&self, ctx: &Ctx<'_>) -> Step<Option<String>> {
        let out = self.exec_ok("colab sessions", &self.args(&["sessions"]), None, self.limits.quick, ctx)?;
        Ok(parse_sessions(&out.stdout, &self.settings.machine))
    }

    /// The balance in compute units: read again when the last reading is older than the limit.
    fn balance(&self, ctx: &Ctx<'_>) -> Step<f64> {
        if let Some(units) = self.state.balance(now_ms(), self.limits.balance_every) {
            return Ok(units);
        }
        let out = self.exec_ok("colab usage", &self.args(&["usage"]), None, self.limits.quick, ctx)?;
        let units = parse_balance(&out.stdout).ok_or_else(|| Stop::Fault("`colab usage` gave no balance this nk can read".to_string()))?;
        self.state.set_balance(now_ms(), units);
        Ok(units)
    }

    /// The machine's endpoint: the machine as it is, or a new one when it is not there and the balance allows it.
    fn ensure_machine(&self, ctx: &Ctx<'_>) -> Step<String> {
        if let Some(endpoint) = self.find_machine(ctx)? {
            return Ok(endpoint);
        }
        let units = self.balance(ctx)?;
        if units < self.settings.min_balance_units {
            return Err(Stop::Fault(format!(
                "the balance is {units:.2} compute units, under the floor of {:.2} (`min_balance_units`), so no machine was made",
                self.settings.min_balance_units
            )));
        }
        let mut args = self.args(&["new", "-s", &self.settings.machine]);
        if self.settings.high_mem {
            args.push("--high-mem".to_string());
        }
        self.exec_ok("colab new", &args, None, self.limits.make, ctx)?;
        self.find_machine(ctx)?.ok_or_else(|| Stop::Fault("the machine was made but `colab sessions` does not list it".to_string()))
    }

    /// Makes the machine's folder (the first cell on a machine: an upload makes none) and puts the runner in it, once for each machine.
    fn prepare_machine(&self, endpoint: &str, ctx: &Ctx<'_>) -> Step<()> {
        let hash = Self::runner_hash();
        // With slots the runner has a name of its own and so has the record that it is there (see `runner_path`).
        let record = self.state.prepared_slotted();
        if record == Some((endpoint.to_string(), hash.clone())) {
            return Ok(());
        }
        const CODE: &str = "import os\nos.makedirs(_a[\"root\"], exist_ok=True)\nprint(\"NK-ROOT\")\n";
        let out = self.cell("root", CODE, &json!({"root": self.settings.remote_root}), ctx, self.limits.prepare)?;
        if !out.stdout.lines().any(|line| line.trim() == "NK-ROOT") {
            return Err(Stop::Fault(format!("the machine did not make {} (no answer): {}", self.settings.remote_root, scrub(&out.stderr))));
        }
        let local = self.state.dir().join(format!("runner-{hash}.py"));
        std::fs::write(&local, RUNNER).map_err(|e| Stop::Fault(format!("cannot write {}: {e}", local.display())))?;
        self.upload("colab upload (the runner)", &local, &self.runner_path(), self.limits.prepare, ctx)?;
        self.state.set_prepared_slotted(endpoint, &hash).map_err(soft)
    }

    fn upload(&self, what: &str, local: &Path, remote: &str, limit: Duration, ctx: &Ctx<'_>) -> Step<()> {
        let args = vec!["upload".to_string(), "-s".to_string(), self.settings.machine.clone(), local.display().to_string(), remote.to_string()];
        self.exec_ok(what, &args, None, limit, ctx).map(|_| ())
    }

    /// Uploads the local file `local` as parts of at most `part_mb` MiB, each part a call of its own (so that with slots the call lock is
    /// taken for each part and the other slot gets a turn between them): `<remote_base>.part-0000`, `.part-0001` ... A part whose upload
    /// fails is sent again alone, up to [`PART_TRIES`] tries in all, before the whole is a fault. What comes back is what the runner is told
    /// to join: the parts, and the size and the SHA-256 of the whole file, which it checks after joining them.
    fn upload_parts(&self, what: &str, local: &Path, remote_base: &str, ctx: &Ctx<'_>) -> Step<Value> {
        let gone = |e: std::io::Error| Stop::Fault(format!("cannot read {}: {e}", local.display()));
        let size = std::fs::metadata(local).map_err(gone)?.len();
        let sha = {
            use std::io::Read;
            let mut file = std::fs::File::open(local).map_err(gone)?;
            let (mut sha, mut buffer) = (Sha256::new(), vec![0u8; 1 << 20]);
            loop {
                let n = file.read(&mut buffer).map_err(gone)?;
                if n == 0 {
                    break sha.finish();
                }
                sha.update(&buffer[..n]);
            }
        };
        let part = self.settings.part_mb.max(1) * 1024 * 1024;
        let count = size.div_ceil(part).max(1);
        let mut source = if count > 1 { Some(std::fs::File::open(local).map_err(gone)?) } else { None };
        let mut remote_parts = Vec::new();
        for index in 0..count {
            if ctx.cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            let remote = format!("{remote_base}.part-{index:04}");
            // A whole file that is one part is uploaded as it is; a larger one is cut into a file for each part, removed after it.
            let cut = match source.as_mut() {
                None => None,
                Some(file) => {
                    use std::io::Read;
                    let name = local.file_name().map_or_else(|| "send".to_string(), |n| n.to_string_lossy().into_owned());
                    let held = SendFile(local.with_file_name(format!("{name}.part-{index:04}")));
                    let mut out = std::fs::File::create(&held.0).map_err(|e| Stop::Fault(format!("cannot write {}: {e}", held.0.display())))?;
                    std::io::copy(&mut file.by_ref().take(part), &mut out).map_err(|e| Stop::Fault(format!("cannot write {}: {e}", held.0.display())))?;
                    Some(held)
                }
            };
            let path = cut.as_ref().map_or(local, |held| held.0.as_path());
            let shown = if count > 1 { format!("{what}, part {} of {count}", index + 1) } else { what.to_string() };
            let mut tries = 0;
            loop {
                tries += 1;
                match self.upload(&format!("colab upload ({shown})"), path, &remote, self.limits.upload_workspace, ctx) {
                    Ok(()) => break,
                    Err(Stop::Fault(_)) if tries < PART_TRIES => {}
                    Err(Stop::Fault(why)) => return Err(Stop::Fault(format!("{why} (the upload of {shown} failed {tries} times)"))),
                    Err(other) => return Err(other),
                }
            }
            remote_parts.push(remote);
        }
        Ok(json!({"parts": remote_parts, "sha256": sha, "size": size}))
    }

    /// What nk sends of a workspace, in order: looks at the workspace and writes its manifest (every file and link, with its
    /// fingerprint); uploads the manifest; asks the machine (a job of the kind `ask`, under the slot's own hold of its copy) which entries it
    /// lacks or has different, by what is really on its disk; writes only those into a tar, gzips it and uploads it in parts. Nothing is
    /// placed here: the first job that runs on the machine does that, and checks the copy against the manifest before its command starts.
    fn send_workspace(&self, rule: &RepoRule, root: &str, key: &str, slot: bool, workdir: &Path, ctx: &Ctx<'_>) -> Step<Sending> {
        let sized = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
        let stem = format!("send-{key}-{}", std::process::id());
        let plan = plan(workdir, &self.git, &rule.send_also, ctx.cancel).map_err(soft)?;
        let total = plan.items.len();
        // What this visit sends has a name of its own, so that nothing an earlier visit left on the machine can be taken for it.
        let visit_id = new_id();
        let manifest_file = SendFile(self.state.dir().join(format!("{stem}.manifest.gz")));
        gzip_bytes(&manifest_json(&plan), &manifest_file.0, ctx.cancel).map_err(soft)?;
        let mut wire = sized(&manifest_file.0);
        let manifest = self.upload_parts("the manifest", &manifest_file.0, &format!("{root}/{key}.{visit_id}.manifest.gz"), ctx)?;

        let (id, nonce) = (new_id(), new_nonce());
        let limit = self.limits.upload_workspace.as_secs();
        let job = self.job_body(rule, root, key, slot, "ask", &id, &nonce, Value::Null, Vec::new(), &[], json!({"manifest": manifest, "timeout_secs": limit}));
        let answer = self.job(&format!("{root}/{key}/jobs/{id}"), &job, &id, &nonce, limit, ctx)?;
        if answer["total"].as_u64() != Some(total as u64) {
            return Err(Stop::Fault(format!("the machine read a manifest of {} entries, not {total}", answer["total"])));
        }
        let have = answer["have"].as_u64().unwrap_or(0);
        let all = answer["all"] == json!(true);
        let mut wanted = vec![all; total];
        if !all {
            let Some(missing) = answer["missing"].as_array() else {
                return Err(Stop::Fault("the machine's answer to the ask names neither the missing entries nor all".to_string()));
            };
            for place in missing {
                match place.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|n| *n < total) {
                    Some(n) => wanted[n] = true,
                    None => return Err(Stop::Fault(format!("the machine's answer to the ask names an entry that is not in the manifest: {place}"))),
                }
            }
        }

        let tar = SendFile(self.state.dir().join(format!("{stem}.tar")));
        let (files, bytes) = write_tar(&plan, &wanted, &tar.0, ctx.cancel).map_err(soft)?;
        let incoming = if files == 0 {
            Value::Null
        } else {
            let zipped = SendFile(self.state.dir().join(format!("{stem}.tar.gz")));
            gzip(&tar.0, &zipped.0, ctx.cancel).map_err(soft)?;
            drop(tar);
            wire += sized(&zipped.0);
            self.upload_parts("the workspace", &zipped.0, &format!("{root}/{key}.{visit_id}.incoming.tar.gz"), ctx)?
        };
        let packed = Packed { files, bytes, whole: all && have == 0 && total > 0, wire_bytes: wire, ..plan.packed() };
        Ok(Sending { incoming, manifest, packed })
    }

    // ------------------------------------------------------------------------------------------- one check

    /// Sends the workspace and runs `check`'s `command` there, in one visit to the machine. See the module's words. `started` is
    /// told about every call to the tool that is made for this check (a program that is started and not ended by this nk's end is a
    /// program a later start can find and end).
    #[allow(clippy::too_many_arguments)]
    pub fn run_there(
        &self,
        rule: &RepoRule,
        repo: &Path,
        check: &CheckSpec,
        command: &str,
        workdir: &Path,
        cancel: &CancelToken,
        started: &dyn Fn(u32, u64, u64) -> Outcome<()>,
    ) -> Outcome<There> {
        match self.visit(rule, repo, check, command, workdir, &Ctx { cancel, started, wait: None }) {
            Ok(verdict) => Ok(There::Verdict(verdict)),
            Err(Stop::Fault(why)) => Ok(There::Fault(why)),
            // The machine is fine, only the tool was busy with another check's call: the check runs here, nothing is paused or forgotten.
            Err(Stop::Busy(why) | Stop::NoTurn(why)) => Ok(There::Busy(why)),
            Err(Stop::Cancelled) => Ok(There::Cancelled),
            Err(Stop::Hard(fault)) => Err(fault),
        }
    }

    fn visit(&self, rule: &RepoRule, repo: &Path, check: &CheckSpec, command: &str, workdir: &Path, ctx: &Ctx<'_>) -> Step<Verdict> {
        // With `checks_at_once` 2 or more a check takes a slot. Everything below is the old way, as it was: with 1 it is the only way.
        if self.slotted() {
            return self.visit_slotted(rule, repo, check, command, workdir, ctx);
        }
        let held = self.state.lock(self.limits.lock_wait, ctx.cancel).map_err(soft)?;
        let Some(_held) = held else {
            return Err(Stop::Busy(format!("waited {} s for another check to finish on the machine", self.limits.lock_wait.as_secs())));
        };
        let found = Cell::new(false);
        let verdict = self.visit_locked(rule, repo, check, command, workdir, ctx, &found);
        // A fault once the machine was found: what was prepared on it may be gone (a reset runtime keeps its name and its endpoint).
        if matches!(verdict, Err(Stop::Fault(_))) && found.get() {
            self.state.forget_everything();
        }
        // Whatever came of it, the machine was used just now.
        self.state.touch_use(now_ms());
        verdict
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_locked(&self, rule: &RepoRule, repo: &Path, check: &CheckSpec, command: &str, workdir: &Path, ctx: &Ctx<'_>, found: &Cell<bool>) -> Step<Verdict> {
        let root = self.settings.remote_root.clone();
        let endpoint = self.ensure_machine(ctx)?;
        found.set(true);
        self.state.touch_use(now_ms());
        self.prepare_machine(&endpoint, ctx)?;
        let key = repo_key(repo);

        // Sending: the extra files that are new or changed, and the workspace (only what the machine lacks).
        let sending = Instant::now();
        std::fs::create_dir_all(self.state.dir()).map_err(|e| Stop::Fault(format!("cannot make {}: {}", self.state.dir().display(), e)))?;
        // What this visit sends has a name of its own, so that nothing an earlier visit left on the machine can be taken for it.
        let visit_id = new_id();
        let (mut moves, mut links, mut pending) = (Vec::new(), Vec::new(), Vec::new());
        for path in &rule.extra_files {
            let meta = std::fs::metadata(path).map_err(|e| Stop::Fault(format!("the extra file {} cannot be read: {e}", path.display())))?;
            if !meta.is_file() {
                return Err(Stop::Fault(format!("the extra file {} is not a regular file", path.display())));
            }
            let mtime_ms = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
            let name = format!("{:016x}", fnv(path.to_string_lossy().as_bytes()));
            let copy = format!("{root}/files{}", path.display());
            links.push(json!({"path": path.to_string_lossy(), "copy": copy}));
            if self.state.extra_sent(&name) == Some((endpoint.clone(), meta.len(), mtime_ms)) {
                continue;
            }
            let held = format!("{root}/in-{name}-{visit_id}");
            self.upload("colab upload (an extra file)", path, &held, self.limits.upload_extra, ctx)?;
            moves.push(json!({"from": held, "to": copy}));
            pending.push((name, meta.len(), mtime_ms));
        }
        let sent = self.send_workspace(rule, &root, &key, false, workdir, ctx)?;
        let send_secs = sending.elapsed().as_secs_f64();

        // The first job that reaches the machine puts what was sent in place and checks the copy against the manifest; the ones after it
        // find nothing to put (and nothing to check: what a setup did to the copy is its own).
        let mut first = Some((sent.incoming.clone(), sent.manifest.clone(), moves));
        let mut body = |kind: &str, id: &str, nonce: &str, extra: Value| -> Value {
            let (incoming, manifest, moves) = first.take().unwrap_or((Value::Null, Value::Null, Vec::new()));
            let mut base = json!({
                "kind": kind, "id": id, "nonce": nonce, "root": root, "key": key,
                "env": rule.env.iter().cloned().collect::<std::collections::BTreeMap<_, _>>(),
                "wait": self.limits.result_poll.as_secs().clamp(1, 8),
                "incoming": incoming, "manifest": manifest, "moves": moves, "links": links,
            });
            if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
                base.extend(extra.clone());
            }
            base
        };

        let setup_hash = format!("{:016x}", fnv(rule.setup.join("\n").as_bytes()));
        let needs_setup = !rule.setup.is_empty() && self.state.setup_done(&key) != Some((endpoint.clone(), setup_hash.clone()));
        if needs_setup {
            let (id, nonce) = (new_id(), new_nonce());
            let job = body("setup", &id, &nonce, json!({"commands": rule.setup, "timeout_secs": self.limits.setup.as_secs()}));
            let answer = self.job(&format!("{root}/{key}/jobs/{id}"), &job, &id, &nonce, self.limits.setup.as_secs(), ctx)?;
            self.record_extras(&pending, &endpoint);
            pending.clear();
            if answer["ok"] != json!(true) {
                let code = answer["exit_code"].as_i64().map_or("none (it ran over its limit)".to_string(), |c| c.to_string());
                return Err(Stop::Fault(format!(
                    "setup command `{}` failed (exit {code}): {}",
                    answer["command"].as_str().unwrap_or(""),
                    scrub(answer["tail"].as_str().unwrap_or(""))
                )));
            }
            self.state.set_setup(&key, &endpoint, &setup_hash).map_err(soft)?;
        }

        // The run: the command is started and its result asked for. The check's time limit counts from the command's start there.
        let (id, nonce) = (new_id(), new_nonce());
        let job = body("run", &id, &nonce, json!({"command": command, "timeout_secs": check.timeout_secs}));
        let outcome = self.job(&format!("{root}/{key}/jobs/{id}"), &job, &id, &nonce, check.timeout_secs, ctx)?;
        self.record_extras(&pending, &endpoint);
        let result = CheckResult {
            passed: outcome["exit_code"].as_i64() == Some(0) && outcome["timed_out"] != json!(true),
            exit_code: outcome["exit_code"].as_i64().and_then(|c| i32::try_from(c).ok()),
            duration_ms: (outcome["seconds"].as_f64().unwrap_or(0.0) * 1000.0).round().max(0.0) as u64,
            timed_out: outcome["timed_out"] == json!(true),
            output_tail: last_chars(outcome["tail"].as_str().unwrap_or(""), nk_check::OUTPUT_TAIL_CHARS),
            place: Some(self.settings.machine.clone()),
            notes: Vec::new(),
        };
        Ok(Verdict { result, send_secs, sent: sent.packed, slot: None })
    }

    // ------------------------------------------------------------------------------------------- one check in a slot

    /// The slots in the order this check would like them: first those where this same workspace was put in place last (on the machine this
    /// nk believes is there: the one it last prepared), then those that hold a copy of this repository, then the rest; each lowest first.
    /// Whoever walks the list skips a slot that is not free.
    fn slot_order(&self, key: &str, workdir: &Path) -> Vec<u32> {
        let believed = self.state.prepared_slotted().map(|(endpoint, _)| endpoint);
        let here = workdir.to_string_lossy();
        let mut order: Vec<(u8, u32)> = (1..=self.settings.checks_at_once)
            .map(|n| {
                let copy = self.state.slot_copy(n, key).filter(|copy| believed.as_deref() == Some(copy.endpoint.as_str()));
                let rank = match copy {
                    Some(copy) if copy.workspace.as_str() == here.as_ref() => 0,
                    Some(_) => 1,
                    None => 2,
                };
                (rank, n)
            })
            .collect();
        order.sort_unstable();
        order.into_iter().map(|(_, n)| n).collect()
    }

    /// Takes a free slot: the first of [`Remote::slot_order`] that is free, and when none is, looks at every slot again and again until
    /// one comes free, at most `lock_wait`. Then it is a [`Stop::Busy`] with the words of today's wait for the machine's lock. A cancel
    /// while it waits is a [`Stop::Cancelled`] and nothing has been asked of the machine.
    fn take_slot(&self, key: &str, workdir: &Path, cancel: &CancelToken) -> Step<Slot> {
        let began = Instant::now();
        loop {
            for n in self.slot_order(key, workdir) {
                if let Some(held) = self.state.try_slot(n).map_err(soft)? {
                    return Ok(Slot { n, _held: held });
                }
            }
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            if began.elapsed() >= self.limits.lock_wait {
                return Err(Stop::Busy(format!("waited {} s for another check to finish on the machine", self.limits.lock_wait.as_secs())));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// One visit with `checks_at_once` 2 or more. The lock order is always the same: the slot, then the machine's lock (only while the
    /// check gets the machine ready), and the machine's lock is given back first. The slot is held until the result is in and the last use
    /// is written. A fault is this check's: it runs here, what was prepared is forgotten, and a check in another slot is not touched.
    fn visit_slotted(&self, rule: &RepoRule, repo: &Path, check: &CheckSpec, command: &str, workdir: &Path, ctx: &Ctx<'_>) -> Step<Verdict> {
        let key = repo_key(repo);
        let slot = self.take_slot(&key, workdir, ctx.cancel)?;
        let found = Cell::new(false);
        let verdict = self.visit_in_slot(rule, &key, check, command, workdir, ctx, &slot, &found);
        // A fault once the machine was found: what was prepared on it may be gone (as in the old way).
        if matches!(verdict, Err(Stop::Fault(_))) && found.get() {
            self.state.forget_everything();
        }
        // Whatever came of it, when the machine was found it was used just now (not when the wait for the machine's lock ran out or was
        // cancelled: it may not even be there); written while the slot is still held.
        if found.get() {
            self.state.touch_use(now_ms());
        }
        verdict
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_in_slot(&self, rule: &RepoRule, key: &str, check: &CheckSpec, command: &str, workdir: &Path, ctx: &Ctx<'_>, slot: &Slot, found: &Cell<bool>) -> Step<Verdict> {
        let root = self.settings.remote_root.clone();
        // What a slot has on the machine is under its own name, as if it were a repository of its own: the runner is told this as its key.
        let slot_key = format!("{key}-s{}", slot.n);
        // Getting the machine ready is the machine's, not a slot's, so one nk does it at a time; the lock is given back before the workspace
        // is sent. When it cannot be had in time the slot goes back too and the check runs here.
        let (endpoint, links, extras_secs) = {
            let held = self.state.lock(self.limits.lock_wait, ctx.cancel).map_err(soft)?;
            let Some(_held) = held else {
                return Err(Stop::Busy(format!("waited {} s for another check to finish on the machine", self.limits.lock_wait.as_secs())));
            };
            self.get_ready(rule, key, &root, ctx, found)?
        };

        // Sending the workspace: in this slot's copy, so nobody else's check is touched, and with no lock but the slot.
        let sending = Instant::now();
        let sent = self.send_workspace(rule, &root, &slot_key, true, workdir, ctx)?;
        let send_secs = extras_secs + sending.elapsed().as_secs_f64();
        // The last use again: the upload may have taken minutes since the getting ready wrote it, and an older loop stops by it alone.
        self.state.touch_use(now_ms());

        // The run: the command is started and its result asked for. The check's time limit counts from the command's start there.
        let (id, nonce) = (new_id(), new_nonce());
        let job = self.job_body(rule, &root, &slot_key, true, "run", &id, &nonce, sent.incoming.clone(), Vec::new(), &links, json!({"command": command, "timeout_secs": check.timeout_secs, "manifest": sent.manifest}));
        let outcome = self.job(&format!("{root}/{slot_key}/jobs/{id}"), &job, &id, &nonce, check.timeout_secs, ctx)?;
        // The workspace was put in place: the slot has its copy. (Only a preference for the next check's slot; nothing is trusted from it.)
        let _ = self.state.set_slot_copy(slot.n, key, &endpoint, &workdir.to_string_lossy());
        let result = CheckResult {
            passed: outcome["exit_code"].as_i64() == Some(0) && outcome["timed_out"] != json!(true),
            exit_code: outcome["exit_code"].as_i64().and_then(|c| i32::try_from(c).ok()),
            duration_ms: (outcome["seconds"].as_f64().unwrap_or(0.0) * 1000.0).round().max(0.0) as u64,
            timed_out: outcome["timed_out"] == json!(true),
            output_tail: last_chars(outcome["tail"].as_str().unwrap_or(""), nk_check::OUTPUT_TAIL_CHARS),
            place: Some(self.settings.machine.clone()),
            notes: Vec::new(),
        };
        Ok(Verdict { result, send_secs, sent: sent.packed, slot: Some(slot.n) })
    }

    /// Everything that is the machine's and not a slot's, done while the machine's lock is held: finding or making the machine, the root
    /// and the runner, the repository's extra files (uploaded AND moved into place by a job of the setup kind, so that they are there when
    /// the lock is given back), the repository's setup (run once, under the key `<key>-setup`, in a folder that never gets a workspace), and the last use. The extra
    /// files' records on this Mac are written only after that job has answered, which means the moves happened. Returns the machine's
    /// endpoint, the links the jobs are to make, and how long the extra files took to send.
    fn get_ready(&self, rule: &RepoRule, key: &str, root: &str, ctx: &Ctx<'_>, found: &Cell<bool>) -> Step<(String, Vec<Value>, f64)> {
        let endpoint = self.ensure_machine(ctx)?;
        found.set(true);
        self.state.touch_use(now_ms());
        self.prepare_machine(&endpoint, ctx)?;
        std::fs::create_dir_all(self.state.dir()).map_err(|e| Stop::Fault(format!("cannot make {}: {}", self.state.dir().display(), e)))?;
        let sending = Instant::now();
        let visit_id = new_id();
        let (mut moves, mut links, mut pending) = (Vec::new(), Vec::new(), Vec::new());
        for path in &rule.extra_files {
            let meta = std::fs::metadata(path).map_err(|e| Stop::Fault(format!("the extra file {} cannot be read: {e}", path.display())))?;
            if !meta.is_file() {
                return Err(Stop::Fault(format!("the extra file {} is not a regular file", path.display())));
            }
            let mtime_ms = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
            let name = format!("{:016x}", fnv(path.to_string_lossy().as_bytes()));
            let copy = format!("{root}/files{}", path.display());
            links.push(json!({"path": path.to_string_lossy(), "copy": copy}));
            if self.state.extra_sent(&name) == Some((endpoint.clone(), meta.len(), mtime_ms)) {
                continue;
            }
            let held = format!("{root}/in-{name}-{visit_id}");
            self.upload("colab upload (an extra file)", path, &held, self.limits.upload_extra, ctx)?;
            moves.push(json!({"from": held, "to": copy}));
            pending.push((name, meta.len(), mtime_ms));
        }
        let extras_secs = sending.elapsed().as_secs_f64();

        let setup_hash = format!("{:016x}", fnv(rule.setup.join("\n").as_bytes()));
        let needs_setup = !rule.setup.is_empty() && self.state.setup_done(key) != Some((endpoint.clone(), setup_hash.clone()));
        if !moves.is_empty() || needs_setup {
            let (id, nonce) = (new_id(), new_nonce());
            let commands = if needs_setup { rule.setup.clone() } else { Vec::new() };
            let limit = self.limits.setup.as_secs();
            // Under a key of its own, whose folder never gets a workspace: the setup runs in the same place every time (an empty folder),
            // not in whichever slot's copy was there first.
            let setup_key = format!("{key}-setup");
            let job = self.job_body(rule, root, &setup_key, true, "setup", &id, &nonce, Value::Null, moves, &links, json!({"commands": commands, "timeout_secs": limit, "sweep_holding": true}));
            let answer = self.job(&format!("{root}/{setup_key}/jobs/{id}"), &job, &id, &nonce, limit, ctx)?;
            // The job answered without a fault: the files are where they live.
            self.record_extras(&pending, &endpoint);
            if answer["ok"] != json!(true) {
                let code = answer["exit_code"].as_i64().map_or("none (it ran over its limit)".to_string(), |c| c.to_string());
                return Err(Stop::Fault(format!(
                    "setup command `{}` failed (exit {code}): {}",
                    answer["command"].as_str().unwrap_or(""),
                    scrub(answer["tail"].as_str().unwrap_or(""))
                )));
            }
            if needs_setup {
                self.state.set_setup(key, &endpoint, &setup_hash).map_err(soft)?;
            }
        }
        self.state.touch_use(now_ms());
        Ok((endpoint, links, extras_secs))
    }

    /// What the runner is told for one job in a slot. `key` is the slot's name (`<key>-s<n>`): the runner keeps everything per key, so it is
    /// per slot without knowing of slots. `slot` tells it to remove only what is its own.
    #[allow(clippy::too_many_arguments)]
    fn job_body(&self, rule: &RepoRule, root: &str, key: &str, slot: bool, kind: &str, id: &str, nonce: &str, incoming: Value, moves: Vec<Value>, links: &[Value], extra: Value) -> Value {
        let mut base = json!({
            "kind": kind, "id": id, "nonce": nonce, "root": root, "key": key, "slot": slot,
            "env": rule.env.iter().cloned().collect::<std::collections::BTreeMap<_, _>>(),
            "wait": self.limits.result_poll.as_secs().clamp(1, self.cell_cap()),
            "incoming": incoming, "moves": moves, "links": links,
        });
        if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
            base.extend(extra.clone());
        }
        base
    }

    fn record_extras(&self, pending: &[(String, u64, u64)], endpoint: &str) {
        for (name, size, mtime_ms) in pending {
            let _ = self.state.set_extra(name, endpoint, *size, *mtime_ms);
        }
    }

    /// Starts a job on the machine and waits for its result, in short calls. `limit_secs` is the job's own limit (the check's, or all
    /// the setup's); nk waits that long and `job_grace` more, counted from the first call that was answered. Once a `start` was sent,
    /// any way out that is not a result (a fault, a cancel, a refused record) first asks the machine to end the job, so that nothing
    /// is left running when the lock is given back.
    fn job(&self, jobdir: &str, body: &Value, id: &str, nonce: &str, limit_secs: u64, ctx: &Ctx<'_>) -> Step<Value> {
        let sent = Cell::new(false);
        let finished = Cell::new(false);
        let result = self.job_inner(jobdir, body, id, nonce, limit_secs, ctx, &sent, &finished);
        if result.is_err() && sent.get() && !finished.get() {
            // A log that refused a record would refuse this one too, and the command must be ended all the same: that call tells nobody.
            let gave_up = if matches!(result, Err(Stop::Hard(_))) { self.end_command(jobdir, &nobody) } else { self.end_command(jobdir, ctx.started) };
            if gave_up && let Err(Stop::Fault(why)) = result {
                let slot = jobdir.rsplit('/').nth(2).unwrap_or(jobdir);
                return Err(Stop::Fault(format!("{why}; the tool was never free to end its command in {slot}, which may still be running on the machine")));
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn job_inner(&self, jobdir: &str, body: &Value, id: &str, nonce: &str, limit_secs: u64, ctx: &Ctx<'_>, sent: &Cell<bool>, finished: &Cell<bool>) -> Step<Value> {
        let text = body.to_string();
        let start_args = vec!["start".to_string()];
        // `start` is safe to ask twice: the runner starts nothing when the job's folder is already there.
        let mut said = None;
        // A `start` that got no turn at the tool asked nothing of the machine: it is not one of the tries. What bounds the wait for a turn
        // is the job's own time (its limit and the grace), and then it is the tool that was busy, not the machine that was silent.
        let (mut tries, mut no_turn) = (0, Duration::ZERO);
        while tries < START_TRIES {
            if ctx.cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            let before = sent.get();
            sent.set(true);
            let asked = Instant::now();
            match self.runner("start", &start_args, Some(&text), ctx, self.limits.cell) {
                Ok(out) => {
                    tries += 1;
                    if let Some(answer) = said_of(&out.stdout, id, nonce) {
                        said = Some(answer);
                        break;
                    }
                }
                Err(Stop::Fault(_)) => tries += 1,
                Err(Stop::NoTurn(why)) => {
                    sent.set(before);
                    no_turn += asked.elapsed();
                    if no_turn >= Duration::from_secs(limit_secs) + self.limits.job_grace {
                        return Err(Stop::NoTurn(why));
                    }
                }
                Err(other) => return Err(other),
            }
        }
        let Some(mut said) = said else {
            return Err(Stop::Fault(format!("the machine gave no answer to {START_TRIES} asks to start the job")));
        };
        let mut deadline = Instant::now() + Duration::from_secs(limit_secs) + self.limits.job_grace;
        if self.slotted() {
            // The job is on the machine now (and its command, if it is a run): written again, as an older loop stops by it alone.
            self.state.touch_use(now_ms());
        }
        // The command's own limit counts from its start there, so once the machine says how long it has run (the time spent putting
        // the files in place is not that), the deadline is moved to what is left of the limit plus the grace. Not for a setup job: its
        // commands each start the count again.
        let is_run = body["kind"] == json!("run");
        let mut silent = 0;
        // A check in a slot writes the last use again while it waits (at most once in `touch_every`), so that an older nk
        // that stops an idle machine by the last use alone does not stop it under this check.
        let mut last_touch = Instant::now();
        loop {
            match said {
                Said::Result(value) => {
                    // A fault may be the runner's own word for a supervisor that is gone while its command still runs: that one is ended.
                    finished.set(value["fault"].is_null());
                    return match value["fault"].as_str() {
                        Some(why) => Err(Stop::Fault(scrub(why))),
                        None => Ok(value),
                    };
                }
                Said::Gone => return Err(Stop::Fault("the job is not on the machine (its folder is gone)".to_string())),
                Said::Pending(ran) => {
                    if let (Some(ran), true) = (ran, is_run) {
                        deadline = Instant::now() + Duration::from_secs_f64((limit_secs as f64 - ran).max(0.0)) + self.limits.job_grace;
                    }
                }
            }
            if ctx.cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Stop::Fault("the job's result was not found by its time limit".to_string()));
            }
            if self.slotted() && last_touch.elapsed() >= self.at_once.touch_every {
                self.state.touch_use(now_ms());
                last_touch = Instant::now();
            }
            let wait = (deadline - now).min(self.limits.result_poll).as_secs().clamp(1, self.cell_cap());
            let args = vec!["result".to_string(), jobdir.to_string(), wait.to_string()];
            let asked = Instant::now();
            said = match self.runner("result", &args, None, ctx, self.limits.cell) {
                Ok(out) => match said_of(&out.stdout, id, nonce) {
                    Some(answer) => {
                        silent = 0;
                        answer
                    }
                    None => {
                        silent += 1;
                        Said::Pending(None)
                    }
                },
                Err(Stop::Fault(_)) => {
                    silent += 1;
                    Said::Pending(None)
                }
                // No turn at the tool: nothing was asked of the machine, so it is not a silent ask. The command went on there while we
                // waited, so the time spent waiting is not counted against the job's time: the deadline moves by it.
                Err(Stop::NoTurn(_)) => {
                    deadline += asked.elapsed();
                    Said::Pending(None)
                }
                Err(other) => return Err(other),
            };
            if silent >= SILENT_CALLS {
                return Err(Stop::Fault(format!("the machine gave no marked answer to {SILENT_CALLS} asks for the result in a row")));
            }
        }
    }

    /// Asks the machine once, for at most `limits.end`, to end the job and what it started, and to leave the mark that keeps it from
    /// starting if it has not. What it answers is not looked at.
    ///
    /// With slots the `end` waits for its turn at the tool for as long as the longest single call another check can be making (the largest
    /// of the limits for the workspace upload, an extra file's upload, `colab new`, `colab stop` and a cell) and `limits.end` more, and it does
    /// not look at the cancel flag while it waits (a cancel is why it is here). The slot is held all that time, so that no other check is
    /// put into a folder whose command still runs. It is given up only when even that wait runs out, and then it is said (`true`).
    fn end_command(&self, jobdir: &str, started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> bool {
        let never = CancelToken::new();
        let wait = self.slotted().then(|| {
            let longest = [self.limits.upload_workspace, self.limits.upload_extra, self.limits.make, self.limits.stop, self.limits.cell].into_iter().max().unwrap_or_default();
            longest + self.limits.end
        });
        let ctx = Ctx { cancel: &never, started, wait };
        let args = vec!["end".to_string(), jobdir.to_string()];
        let gave_up = matches!(self.runner("end", &args, None, &ctx, self.limits.end), Err(Stop::NoTurn(_)));
        if gave_up {
            let slot = jobdir.rsplit('/').nth(2).unwrap_or(jobdir);
            eprintln!("nk: warning: the tool was never free to ask the machine to end the command in {slot}; it may still be running on the machine");
        }
        gave_up
    }

    // ------------------------------------------------------------------------------------------- stopping, and looking

    fn stop_locked(&self) -> Step<StopOutcome> {
        let never = CancelToken::new();
        let ctx = Ctx { cancel: &never, started: &nobody, wait: None };
        let found = self.find_machine(&ctx)?;
        if found.is_some() {
            self.exec_ok("colab stop", &self.args(&["stop", "-s", &self.settings.machine]), None, self.limits.stop, &ctx)?;
        }
        // Only once it is stopped (or was not there) is it forgotten: a stop that failed is tried again. A machine that is stopped
        // has nothing: not its runner, not its setup, not the extra files.
        self.state.forget_everything();
        self.state.clear_use();
        Ok(if found.is_some() { StopOutcome::Stopped } else { StopOutcome::NotRunning })
    }

    /// `nk remote stop`: stops the machine, after waiting up to `wait` for a check that is using it. An `Err` says why it could not.
    pub fn stop_now(&self, wait: Duration) -> Outcome<StopOutcome> {
        // The machine's lock and then the slots, which are only TRIED while the machine's lock is held (a stop never waits for a slot with
        // it): when a slot is held the machine's lock is given back and the whole is tried again until `wait` has passed.
        let began = Instant::now();
        let (_held, _slots) = loop {
            if let Some(held) = self.state.try_lock()?
                && let Some(slots) = self.try_slots()?
            {
                break (held, slots);
            }
            if began.elapsed() >= wait {
                return Err(nk_core::Fault::io(format!("a check is using the machine; waited {} s for it and did not stop the machine", wait.as_secs())));
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        self.stop_locked().map_err(|stop| match stop {
            Stop::Fault(why) | Stop::Busy(why) | Stop::NoTurn(why) => nk_core::Fault::io(why),
            Stop::Cancelled => nk_core::Fault::new(FaultKind::Cancelled, "cancelled"),
            Stop::Hard(fault) => fault,
        })
    }

    /// The slots a stop must find free: with `checks_at_once` 2 or more all of them, and in every case each whose lock file is there (a
    /// check of another nk that read a larger number holds one of those). With 1 and no such file there is none, and no file is made.
    fn slots_to_look_at(&self) -> Vec<u32> {
        (1..=u32::try_from(crate::settings::AT_ONCE_RANGE.1).unwrap_or(4)).filter(|n| (self.slotted() && *n <= self.settings.checks_at_once) || self.state.slot_file_exists(*n)).collect()
    }

    /// Takes every slot there is to look at, without waiting for any. `None` when one is held (the ones taken are given back).
    fn try_slots(&self) -> Outcome<Option<Vec<HeldLock>>> {
        let mut held = Vec::new();
        for n in self.slots_to_look_at() {
            match self.state.try_slot(n)? {
                Some(lock) => held.push(lock),
                None => return Ok(None),
            }
        }
        Ok(Some(held))
    }

    /// Each slot, for `nk remote status`: whether a check holds it and which copies it holds. Nothing with `checks_at_once` 1.
    pub fn slot_views(&self) -> Vec<SlotView> {
        if !self.slotted() {
            return Vec::new();
        }
        (1..=self.settings.checks_at_once)
            .map(|slot| {
                let copies = self
                    .state
                    .slot_copies(slot)
                    .into_iter()
                    .map(|(key, copy)| {
                        let repo = self.settings.repositories.iter().find(|rule| repo_key(&real(&rule.repo)) == key).map_or(key, |rule| rule.repo.display().to_string());
                        (repo, copy.workspace)
                    })
                    .collect();
                SlotView { slot, using: self.state.slot_use(slot), copies }
            })
            .collect()
    }

    /// The loop's look at an idle machine: stops it when the last use is older than `idle_stop_minutes` and no check holds the lock.
    /// `now_ms` is the time to judge by. The last use is read again once the lock is held: a check that used the machine between
    /// the first look and the lock has just used it.
    pub fn stop_if_idle(&self, now_ms: u64) -> Outcome<IdleStop> {
        self.stop_if_idle_with(now_ms, &|| {})
    }

    /// [`Remote::stop_if_idle`], with `between` called after the first look at the last use and before the lock is taken (a test
    /// uses it to be the check that used the machine in that moment).
    pub(crate) fn stop_if_idle_with(&self, now_ms: u64, between: &dyn Fn()) -> Outcome<IdleStop> {
        let idle = |last: u64| now_ms.saturating_sub(last) >= self.settings.idle_stop_minutes * 60_000;
        let Some(last) = self.state.last_use_ms() else { return Ok(IdleStop::NotDue) };
        if !idle(last) {
            return Ok(IdleStop::NotDue);
        }
        between();
        let Some(_held) = self.state.try_lock()? else { return Ok(IdleStop::Busy) };
        // A check in a slot may be using the machine while the machine's lock is free.
        let Some(_slots) = self.try_slots()? else { return Ok(IdleStop::Busy) };
        match self.state.last_use_ms() {
            Some(last) if idle(last) => {}
            _ => return Ok(IdleStop::NotDue),
        }
        Ok(match self.stop_locked() {
            Ok(StopOutcome::Stopped) => IdleStop::Stopped,
            Ok(StopOutcome::NotRunning) => IdleStop::NotRunning,
            Err(Stop::Fault(why) | Stop::Busy(why) | Stop::NoTurn(why)) => IdleStop::Failed(why),
            Err(Stop::Cancelled) => IdleStop::Failed("cancelled".to_string()),
            Err(Stop::Hard(fault)) => IdleStop::Failed(fault.message),
        })
    }

    /// What `nk remote status` reports. It asks the tool twice (`sessions`, `usage`), each with its limit, and reads nothing else of it.
    pub fn status(&self) -> Status {
        let never = CancelToken::new();
        let ctx = Ctx { cancel: &never, started: &nobody, wait: None };
        let program_found = self.settings.program.is_file();
        let (machine, balance) = if program_found {
            let machine = match self.find_machine(&ctx) {
                Ok(Some(endpoint)) => MachineState::Up(endpoint),
                Ok(None) => MachineState::Down,
                Err(Stop::Fault(why) | Stop::Busy(why) | Stop::NoTurn(why)) => MachineState::Unknown(why),
                Err(_) => MachineState::Unknown("cancelled".to_string()),
            };
            let balance = self
                .exec_ok("colab usage", &self.args(&["usage"]), None, self.limits.quick, &ctx)
                .ok()
                .and_then(|out| parse_balance(&out.stdout))
                .ok_or_else(|| "the balance could not be read".to_string());
            if let Ok(units) = balance {
                self.state.set_balance(now_ms(), units);
            }
            (machine, balance)
        } else {
            (MachineState::Unknown("the tool's file is not there".to_string()), Err("the tool's file is not there".to_string()))
        };
        Status { program_found, machine, balance, last_use_ms: self.state.last_use_ms(), paused: self.state.paused(now_ms()) }
    }
}

/// What a visit sent of its workspace: what the first job on the machine is to put in place (the parts of a gzipped tar, or null when
/// the machine had everything), the manifest it is to check the copy against, and the counts for the note.
struct Sending {
    incoming: Value,
    manifest: Value,
    packed: Packed,
}

/// A slot a check holds: its number, and its lock, which is given back when this goes away.
struct Slot {
    n: u32,
    _held: HeldLock,
}

/// A file that is removed when this goes away.
struct SendFile(PathBuf);

impl Drop for SendFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The cell file of one call, removed after it.
struct CellFile(PathBuf);

impl Drop for CellFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A job's id: unique on this Mac.
fn new_id() -> String {
    format!("{:016x}", nk_proc::new_tag())
}

/// A job's nonce. It is given to the supervisor on its standard input and is in no file of the job, so a result written by mistake
/// or left by an earlier job is never taken for this one's. It does NOT keep out a command that goes looking for it on the machine:
/// the cell that carried it may be in the kernel's history. (A worker that wants to cheat its own check can already write the test it
/// is checked by; the reviewer of the phase is the guard for that, not the nonce.) From the random keys the standard library gives
/// each hasher.
fn new_nonce() -> String {
    use std::hash::{BuildHasher, Hasher};
    let part = || std::collections::hash_map::RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", part(), part())
}

/// What a call into the machine said about the job `id` with this `nonce`: the last marked line that is for this job.
/// `None` is "no answer" (nothing marked, or the result of another job).
fn said_of(stdout: &str, id: &str, nonce: &str) -> Option<Said> {
    let mut found = None;
    for line in stdout.lines().map(str::trim) {
        if let Some(text) = line.strip_prefix("NK-RESULT ") {
            if let Ok(value) = serde_json::from_str::<Value>(text)
                && value["id"].as_str() == Some(id)
                // A result with no nonce is believed only when it is a fault (a job whose supervisor is gone has none to give): a
                // forged fault can only make the check run here.
                && (value["nonce"].as_str() == Some(nonce) || (value["nonce"].is_null() && value["fault"].is_string()))
            {
                found = Some(Said::Result(value));
            }
        } else if let Some(rest) = line.strip_prefix("NK-PENDING") {
            found = Some(Said::Pending(rest.trim().parse::<f64>().ok().filter(|ran| ran.is_finite() && *ran >= 0.0)));
        } else if line == "NK-NONE" {
            found = Some(Said::Gone);
        }
    }
    found
}

/// Standard base64 (with padding).
fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(TABLE[(n >> 18 & 63) as usize] as char);
        out.push(TABLE[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6 & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// The endpoint of the session called `name` in what `colab sessions` printed: `[name] endpoint | Hardware: ...`.
pub fn parse_sessions(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix('[')?;
        let (found, after) = rest.split_once("] ")?;
        (found == name).then(|| after.split(" | ").next().unwrap_or("").trim().to_string())
    })
}

/// The balance in what `colab usage` printed: `Current balance: 91.50 compute units`.
pub fn parse_balance(text: &str) -> Option<f64> {
    text.lines().find_map(|line| line.trim().strip_prefix("Current balance:")?.split_whitespace().next()?.parse().ok())
}

/// The first line of what a program said, cut short, with anything that looks like an account name (it holds an `@`) hidden.
pub fn scrub(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let hidden: Vec<&str> = line.split(' ').map(|word| if word.contains('@') { "<hidden>" } else { word }).collect();
    last_chars(&hidden.join(" "), 160)
}

fn last_chars(text: &str, count: usize) -> String {
    match text.char_indices().rev().nth(count.saturating_sub(1)) {
        Some((at, _)) => text[at..].to_string(),
        None => text.to_string(),
    }
}

/// A count with a comma between thousands: `4,352`.
pub fn with_commas(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Bytes in words: `3.1 MB`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_words_of_the_tool_are_read_for_the_machine_and_the_balance_and_nothing_else() {
        let sessions = "[other] ep-1 | Hardware: CPU | Shape: Standard | Variant: DEFAULT\n[nk-checks] ep-22 | Hardware: CPU | Shape: High-RAM | Variant: DEFAULT\n";
        assert_eq!(parse_sessions(sessions, "nk-checks"), Some("ep-22".into()));
        assert_eq!(parse_sessions(sessions, "nk"), None, "a name is a whole name");
        assert_eq!(parse_sessions("[colab] No active sessions found on server.\n", "nk-checks"), None);
        assert_eq!(parse_balance("Current balance: 91.50 compute units\nUsage rate: 0.26/hr\nActive assignments: 1"), Some(91.5));
        assert_eq!(parse_balance("nothing here"), None);
        // The exact lines the real tool gave when the lead ran it (5 Dec 2026).
        assert_eq!(parse_sessions("[nkprobe] m-xx-abc123-0000000000000 | Hardware: CPU | Shape: High-RAM | Variant: DEFAULT\n", "nkprobe"), Some("m-xx-abc123-0000000000000".into()));
        assert_eq!(parse_sessions("[colab] No active sessions found on server.", "nkprobe"), None);
        assert_eq!(parse_balance("Current balance: 664.25 compute units\nUsage rate: 0.00/hr\nActive assignments: 0\n"), Some(664.25));
    }

    #[test]
    fn what_a_tool_says_is_cut_to_one_line_and_an_account_name_is_hidden() {
        assert_eq!(scrub("\n  Error for someone@example.com: 401  \nsecond line"), "Error for <hidden> 401");
        assert!(scrub(&"x".repeat(500)).len() <= 160);
        assert_eq!(human_bytes(900), "900 B");
        assert_eq!(human_bytes(3_100_000), "3.1 MB");
    }

    #[test]
    fn a_call_is_answered_only_by_the_marked_line_for_its_own_job_and_never_by_an_exit_code() {
        let result = "NK-RESULT {\"id\":\"a\",\"nonce\":\"n1\",\"exit_code\":0,\"seconds\":1.5,\"timed_out\":false,\"tail\":\"ok\"}";
        assert!(matches!(said_of(&format!("noise\n{result}\n"), "a", "n1"), Some(Said::Result(v)) if v["tail"] == "ok"));
        assert!(said_of(result, "b", "n1").is_none(), "the answer of another job is not this one's");
        assert!(said_of(result, "a", "other-nonce").is_none(), "a result written without the nonce is no answer");
        assert!(matches!(said_of("NK-PENDING\n", "a", "n1"), Some(Said::Pending(None))));
        assert!(matches!(said_of("NK-PENDING 2.5\n", "a", "n1"), Some(Said::Pending(Some(ran))) if (ran - 2.5).abs() < 1e-9), "N3: how long the command has run");
        assert!(matches!(said_of("NK-PENDING soon\n", "a", "n1"), Some(Said::Pending(None))));
        let fault = "NK-RESULT {\"id\":\"a\",\"nonce\":null,\"fault\":\"the supervisor of the job is gone\"}";
        assert!(matches!(said_of(fault, "a", "n1"), Some(Said::Result(v)) if v["fault"].is_string()), "W2: a fault without the nonce is believed");
        let forged = "NK-RESULT {\"id\":\"a\",\"nonce\":null,\"exit_code\":0}";
        assert!(said_of(forged, "a", "n1").is_none(), "W2: a result without the nonce that is not a fault is not");
        assert!(matches!(said_of("NK-NONE\n", "a", "n1"), Some(Said::Gone)));
        assert!(said_of("Traceback ...\nValueError: x\n", "a", "n1").is_none(), "a cell that raised, or printed nothing marked, is no answer");
        assert!(said_of("", "a", "n1").is_none());
        assert!(matches!(said_of(&format!("NK-PENDING\n{result}\n"), "a", "n1"), Some(Said::Result(_))), "the last marked line stands");
    }

    #[test]
    fn what_a_cell_is_told_travels_as_base64_so_no_text_of_it_can_end_the_string() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
        assert_eq!(base64(b""), "");
        assert!(base64("a \"quote\"\n'''; import os #".as_bytes()).chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)));
    }
}
