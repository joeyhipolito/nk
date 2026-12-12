//! The shared contract of the Nanika engine.
//!
//! Everything a run does is an [`Event`] appended to one log. The log is the only
//! source of truth: state, status, cost, the timeline and what Nanika shows are all
//! folded from it. This crate holds the types and traits every other crate builds
//! on. It does no I/O.
//!
//! This crate is frozen while lanes are in flight. Do not edit it from a lane.
//! (The one addition a lane may make is the module [`env`], the rule for what a child
//! process inherits from its parent, which `nk-worker` and `nk-check` both call.)
#![forbid(unsafe_code)]

pub mod env;

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------- identifiers

macro_rules! id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);
        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_string())
            }
        }
    };
}

id!(
    /// One execution of a mission. Looks like `run_0193a1b2c3d4-5e6f7a8b`.
    RunId
);
id!(
    /// A phase's name within its mission: lowercase letters, digits and `-`.
    PhaseId
);

impl RunId {
    /// A new id that sorts by creation time. `entropy` distinguishes runs started in
    /// the same millisecond; pass any varying number (a counter, a pid).
    pub fn new(at_ms: u64, entropy: u32) -> Self {
        Self(format!("run_{at_ms:012x}-{entropy:08x}"))
    }
}

/// Milliseconds since the Unix epoch, the only time format in the log.
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

// ------------------------------------------------------------------- mission

/// Which agent program runs a phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Runtime {
    Claude,
    Codex,
}

/// How strong a model a phase starts on. A failed attempt moves one tier up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Quick,
    Work,
    Think,
    Apex,
}

impl Tier {
    /// The next tier up, or the same tier at the top.
    pub fn next(self) -> Self {
        match self {
            Tier::Quick => Tier::Work,
            Tier::Work => Tier::Think,
            Tier::Think | Tier::Apex => Tier::Apex,
        }
    }
}

/// What a phase is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseKind {
    /// Changes files or produces a deliverable.
    Work,
    /// Reads the work of the phases it depends on and reports blockers. Changes nothing.
    Review,
}

/// A command that decides whether a phase's work is acceptable. Exit 0 passes.
/// `argv` is run directly, never through a shell; write `["sh", "-c", "..."]` to get one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSpec {
    pub name: String,
    pub argv: Vec<String>,
    pub timeout_secs: u64,
}

/// One step of a mission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseSpec {
    pub id: PhaseId,
    pub kind: PhaseKind,
    /// What must be true when the phase is done, in words the worker reads.
    pub objective: String,
    pub persona: Option<String>,
    pub skills: Vec<String>,
    /// Phases that must pass first. Always earlier in `MissionSpec::phases`.
    pub depends: Vec<PhaseId>,
    pub runtime: Option<Runtime>,
    pub tier: Option<Tier>,
    /// Commands that must all pass for a `Work` phase to pass. A `Work` phase with no
    /// checks is only accepted when the mission says `allow_unchecked`.
    pub checks: Vec<CheckSpec>,
    /// Attempts allowed, counting the first. `None` means the engine default.
    pub max_attempts: Option<u32>,
    pub timeout_secs: Option<u64>,
}

/// A mission as the engine runs it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionSpec {
    pub title: String,
    /// The repository the work happens in. `None` for missions that touch no repo.
    pub repo: Option<PathBuf>,
    /// Branch or commit to start from. `None` means the repo's default branch, fetched.
    pub base: Option<String>,
    pub allow_unchecked: bool,
    /// In an order where every dependency comes before its dependents.
    pub phases: Vec<PhaseSpec>,
}

// -------------------------------------------------------------------- events

/// Tokens and money spent by one attempt. `cost_usd` is `None` when the provider did
/// not report a cost and none could be computed; it is never guessed as zero.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: Option<f64>,
}

/// How a worker process ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "how", rename_all = "snake_case")]
pub enum WorkerExit {
    /// The worker said it was done and exited 0.
    Completed,
    /// It exited non-zero or its output stream ended without a final result.
    Crashed { exit_code: Option<i32>, detail: String },
    TimedOut,
    Cancelled,
}

/// What one attempt produced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptResult {
    pub exit: WorkerExit,
    pub usage: Usage,
    /// The provider's session id, kept so a later attempt can resume it.
    pub session: Option<String>,
    /// The worker's last message. When it is long, the END is kept (the last few thousand
    /// characters), because a reviewer's verdict comes last.
    pub final_text: String,
}

/// Why a phase or run did not pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum FailReason {
    CheckFailed { check: String },
    /// A review ended with blockers that were not resolved.
    ReviewBlocked { blockers: Vec<String> },
    /// A review produced no readable verdict.
    ReviewUnreadable,
    WorkerFailed { detail: String },
    TimedOut,
    Cancelled,
    /// A person was asked and said no.
    Rejected { by: String },
    /// A phase this one depends on did not pass.
    DependencyFailed { phase: PhaseId },
    Unchecked,
    Internal { detail: String },
    /// The run reached its spending limit and nobody agreed to go on. Amounts are US cents.
    OverBudget { limit_cents: u64, spent_cents: u64 },
    /// Every check of a work phase already passed before any work was done, and the run was
    /// told to require evidence: passing them again would prove nothing. No attempt was made.
    NoEvidence { checks: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PhaseOutcome {
    Passed,
    Failed { why: FailReason },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RunOutcome {
    /// Every phase passed its checks and reviews.
    Accepted,
    Failed { phase: Option<PhaseId>, why: FailReason },
    Cancelled,
}

/// A question put to a person. The run waits for the answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanAsk {
    /// Unique within the run.
    pub ask_id: String,
    pub title: String,
    pub detail: String,
    /// The answers offered. The first is the one that lets the run continue.
    pub options: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanAnswer {
    pub ask_id: String,
    /// One of the offered options, or free text.
    pub answer: String,
    pub by: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// What a program the engine started for a run is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRole {
    /// An agent working on an attempt.
    Worker,
    /// A check's command.
    Check,
}

/// Everything that can happen in a run. Add variants at the end; never change the
/// meaning of an existing one, because old logs must keep reading.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    /// A run begins. `effort_recorded` is true when the nk that started it writes the reasoning effort of each attempt
    /// (`AttemptStarted::effort`), so that an attempt with no `effort` there means "the program's default"; it is false, and
    /// then left out of the line, for a run started by an nk that did not, so that no `effort` there means "not recorded".
    /// A log written before the field existed reads as false.
    RunStarted {
        title: String,
        repo: Option<PathBuf>,
        phases: Vec<PhaseId>,
        spec: MissionSpec,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        effort_recorded: bool,
    },
    RunFinished { outcome: RunOutcome },
    /// The isolated copy of the repo the run works in.
    WorkspaceReady { path: PathBuf, branch: String, base_commit: String },
    PhaseStarted { kind: PhaseKind },
    PhaseFinished { outcome: PhaseOutcome },
    PhaseSkipped { why: FailReason },
    /// An attempt begins. `effort` is exactly the word the program was started with for its reasoning effort
    /// (`low`, `medium` or `high`), and `None` when no effort argument was passed: the program's own default, or a
    /// runtime that takes none (Codex today). A log written before this field existed reads as `None`, and a line
    /// written with `None` has no `effort` key, so it is byte for byte what it was before.
    AttemptStarted {
        runtime: Runtime,
        model: String,
        tier: Tier,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    AttemptFinished { result: AttemptResult },
    /// Something the worker said. Long text is cut by the emitter.
    WorkerText { text: String },
    ToolCall { call_id: String, tool: String, summary: String },
    ToolResult { call_id: String, ok: bool, summary: String },
    CheckStarted { check: String, argv: Vec<String> },
    /// `place` is where the check ran when that was not this Mac (the name of the machine, core change 14); it is left out of the
    /// written line when `None` and read as `None` when absent, so a log of checks that all ran here is what it always was.
    CheckFinished {
        check: String,
        passed: bool,
        exit_code: Option<i32>,
        duration_ms: u64,
        output_tail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<String>,
    },
    /// A review's verdict. `passed` and `blockers` mean what they always meant: for a review of a FIX (the round after a
    /// send-back) `blockers` are the ones that go back to the worker. The three fields after `warnings` are written only by such a
    /// review and are left out of the line when empty, so a first-round line is byte for byte what it was; a line without them
    /// reads as empty lists. `earlier` is one entry for each blocker that was sent back, `open_in_work` the findings that block
    /// nothing and are in this run's work, `open_elsewhere` those in code the run did not change. `open_in_work` is
    /// written as `open_in_this_work`, the name the reviewer's prompt and verdict use (one name, not two); a line written before
    /// that, with the key `open_in_work`, still reads.
    ReviewFinished {
        passed: bool,
        blockers: Vec<String>,
        warnings: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        earlier: Vec<EarlierBlocker>,
        #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "open_in_this_work", alias = "open_in_work")]
        open_in_work: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        open_elsewhere: Vec<String>,
    },
    /// The phase's work was committed in the workspace.
    ChangeRecorded { commit: String, files_changed: u32, insertions: u32, deletions: u32 },
    HumanAsked { ask: HumanAsk },
    HumanAnswered { answer: HumanAnswer },
    CancelRequested { by: String },
    Note { level: Level, message: String },
    /// A check was run on the workspace as it stood before the first attempt of a work phase,
    /// to learn whether it already passed. The fields mean what they mean in `CheckFinished`.
    /// `attempt` is `None`. A check that fails here and passes after the work is evidence that
    /// the work did something; one that already passes here shows only that nothing broke.
    /// `place` is as in `CheckFinished`.
    BaselineFinished {
        check: String,
        passed: bool,
        exit_code: Option<i32>,
        duration_ms: u64,
        output_tail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<String>,
    },
    /// Where the run works and where its work is meant to land, fixed once its workspace is
    /// ready. A field is `None` when it is not known. `phase` and `attempt` are `None`.
    /// Logs written before this event existed have none, and readers must cope with that.
    PlaceRecorded {
        /// The repository as the team names it, when the run was asked for somewhere that names it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository: Option<Named>,
        /// The computer the run is on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<Named>,
        /// The name the start commit was taken from, as chosen: `lead/trunk`, or `origin/lead/trunk`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
        /// The branch the work is meant to land in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        /// That branch's commit when the run started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_commit: Option<String>,
    },
    /// A program the engine starts for this run (an agent, a check command), written down so
    /// that a later start of the engine can end it, and everything it started, when the engine
    /// itself died first. The three numbers are what `nk_proc::Owned` holds: the process id,
    /// when the process started, and the tag that everything it starts carries. It is written
    /// twice for one program: before the program is started, with the tag alone (`pid` and
    /// `started` are 0), so that a program whose start was never written down can still be
    /// found by its tag; and right after, with all three. The `AttemptFinished`,
    /// `CheckFinished` or `BaselineFinished` that follows means the engine that started the
    /// program saw it end and ended what it had left.
    ProcessStarted { pid: u32, started: u64, tag: u64, role: ProcessRole },
}

/// What a review of a fix said about one blocker of the review before it: the blocker as it was sent back, whether it is
/// fixed, and when it is not, why not. `why` is empty (and left out of the line) for a blocker that is fixed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlierBlocker {
    pub text: String,
    pub fixed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

/// A thing the team has a name for, with its id where it has one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

/// One line of the run log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// 1, 2, 3, … with no gaps, per run.
    pub seq: u64,
    pub at_ms: u64,
    pub run: RunId,
    pub phase: Option<PhaseId>,
    /// 1 for a phase's first attempt.
    pub attempt: Option<u32>,
    #[serde(flatten)]
    pub kind: EventKind,
}

// -------------------------------------------------------------------- faults

/// What went wrong, in a form every crate shares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    /// The caller gave something invalid (a bad mission file, a missing repo).
    Invalid,
    /// The outside world failed (a process would not start, a file would not write).
    Io,
    Timeout,
    Cancelled,
    /// A bug or an impossible state.
    Internal,
}

/// The one error type that crosses crate boundaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    pub kind: FaultKind,
    pub message: String,
}

impl Fault {
    pub fn new(kind: FaultKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(FaultKind::Invalid, message)
    }
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(FaultKind::Io, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(FaultKind::Internal, message)
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Fault {}

pub type Outcome<T> = Result<T, Fault>;

// -------------------------------------------------------------------- cancel

/// Shared flag a run checks to stop early. Cloning shares the flag.
///
/// A token may hang under another one ([`CancelToken::child`]): it is then cancelled whenever
/// the one above it is, and cancelling it leaves the one above alone. A cancel may carry the
/// name of who asked ([`CancelToken::cancel_by`]); a run that ends because of it says who.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<CancelState>);

#[derive(Debug, Default)]
struct CancelState {
    flag: AtomicBool,
    /// A request to stop at the next boundary and stay resumable. See [`CancelToken::rest`].
    rest: AtomicBool,
    /// Who asked, when the cancel came with a name. The first name stands.
    by: OnceLock<String>,
    /// The token this one hangs under, if any.
    parent: Option<CancelToken>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    /// A token that is cancelled whenever this one is, and that can be cancelled by itself
    /// without touching this one.
    pub fn child(&self) -> Self {
        Self(Arc::new(CancelState { parent: Some(self.clone()), ..CancelState::default() }))
    }
    pub fn cancel(&self) {
        self.0.flag.store(true, Ordering::SeqCst);
    }
    /// Cancels, and remembers who asked. The first name given to a token stands.
    pub fn cancel_by(&self, who: impl Into<String>) {
        // The name first, so whoever sees the flag can already read the name.
        let _ = self.0.by.set(who.into());
        self.cancel();
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.flag.load(Ordering::SeqCst) || self.0.parent.as_ref().is_some_and(CancelToken::is_cancelled)
    }
    /// Asks the work under this token to stop at its next boundary, before the next step
    /// starts, and to stay as it is so that it can be carried on later. This is not a cancel:
    /// the step in progress finishes and is recorded, [`CancelToken::is_cancelled`] stays
    /// false, and nothing is ended by it. A token that hangs under this one is asked too.
    /// (Made for a hold on managed work: "start nothing new, let what runs finish its step".)
    pub fn rest(&self) {
        self.0.rest.store(true, Ordering::SeqCst);
    }
    /// Takes this token's own rest request back: the work may go on. A rest asked of a token
    /// above this one still stands.
    pub fn wake(&self) {
        self.0.rest.store(false, Ordering::SeqCst);
    }
    /// Whether a rest was asked of this token or of one above it.
    pub fn is_rest_asked(&self) -> bool {
        self.0.rest.load(Ordering::SeqCst) || self.0.parent.as_ref().is_some_and(CancelToken::is_rest_asked)
    }
    /// Who asked for the cancel, when it came with a name: this token's own name, else the
    /// name of the nearest token above it that has one. `None` for a plain cancel.
    pub fn cancelled_by(&self) -> Option<&str> {
        self.0.by.get().map(String::as_str).or_else(|| self.0.parent.as_ref().and_then(CancelToken::cancelled_by))
    }
}

// -------------------------------------------------------------------- traits

/// Where events go. The sink assigns `seq` and `at_ms`, makes the event durable, and
/// returns it. Implemented by `nk-log`.
pub trait EventSink: Send + Sync {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event>;
}

/// What a worker is asked to do in one attempt.
#[derive(Clone, Debug)]
pub struct WorkRequest {
    pub run: RunId,
    pub phase: PhaseId,
    pub attempt: u32,
    /// The directory the worker runs in.
    pub workdir: PathBuf,
    /// The full prompt. The engine has already added persona and earlier context.
    pub prompt: String,
    pub runtime: Runtime,
    /// The model to use. Empty means the worker picks its own default for the tier.
    pub model: String,
    pub tier: Tier,
    pub timeout: Duration,
    /// `false` for reviews: the worker must not change the repo's files. It may still
    /// create files under `.nk/` in `workdir` when its program allows that, and it always
    /// gives its verdict in its final message (see `AttemptResult::final_text`).
    pub may_write: bool,
    pub resume_session: Option<String>,
    /// Names of the skills the phase needs. The worker makes these, and only these, usable.
    pub skills: Vec<String>,
}

/// Runs one agent process to completion, emitting `WorkerText`, `ToolCall` and
/// `ToolResult` events as it goes. It does not emit `AttemptStarted` or
/// `AttemptFinished`; the engine does. Implemented by `nk-worker`.
pub trait Worker: Send + Sync {
    fn run(&self, request: &WorkRequest, sink: &dyn EventSink, cancel: &CancelToken) -> Outcome<AttemptResult>;
}

/// An isolated copy of the repo for one run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub path: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

/// What a workspace knows about where it started and where its work is meant to land.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspacePlace {
    /// The name the start commit was taken from, as chosen.
    pub base_ref: Option<String>,
    /// The branch the work is meant to land in.
    pub target: Option<String>,
    /// That branch's commit when the workspace was made.
    pub target_commit: Option<String>,
}

/// A commit made in a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub commit: String,
    pub files_changed: u32,
    pub insertions: u32,
    pub deletions: u32,
}

/// Creates and removes workspaces and records work as commits. Implemented by `nk-git`.
pub trait Workspaces: Send + Sync {
    /// A fresh workspace for the run, branched from the mission's base after fetching it.
    fn prepare(&self, run: &RunId, spec: &MissionSpec) -> Outcome<Workspace>;
    /// Commits everything changed since the last commit. `None` when nothing changed.
    fn record(&self, workspace: &Workspace, message: &str) -> Outcome<Option<Change>>;
    /// Removes the workspace's folder. The branch and its commits stay. Must refuse,
    /// with `FaultKind::Invalid`, when there is uncommitted work and `discard` is false.
    fn release(&self, workspace: &Workspace, discard: bool) -> Outcome<()>;
    /// Throws away every uncommitted change in the workspace: tracked files go back to the
    /// last commit and untracked files are removed. The engine's own `.nk/` folder and
    /// anything the repository ignores are kept. Returns whether there was anything to throw
    /// away. The engine calls this after a review, which must change nothing, and after the
    /// acceptance checks, so that what is accepted is exactly what was committed. An
    /// implementation that cannot do this must return a `Fault`, never `Ok(false)`.
    fn discard_changes(&self, workspace: &Workspace) -> Outcome<bool>;
    /// Whether any file the repository tracks differs from the last commit: changed, deleted
    /// or staged. New files the repository does not track, the engine's own `.nk/` folder and
    /// ignored files do not count. The engine asks this after a reviewer that was allowed to
    /// run things: its tests may leave new files behind, but the work under review must be
    /// left exactly as it was committed. A workspace with no repository answers `false`. An
    /// implementation that cannot tell must return a `Fault`, never `Ok(false)`.
    fn tracked_changed(&self, workspace: &Workspace) -> Outcome<bool>;
    /// Where this workspace's start commit came from and where its work is meant to land.
    /// The engine asks once, right after `prepare`, and writes the answer down as
    /// `PlaceRecorded`. The default knows nothing, which suits a workspace with no repository.
    fn place(&self, _workspace: &Workspace, _spec: &MissionSpec) -> Outcome<WorkspacePlace> {
        Ok(WorkspacePlace::default())
    }
}

/// The result of running one check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub timed_out: bool,
    /// The end of the command's combined output, at most a few thousand characters.
    pub output_tail: String,
    /// Where the check ran when that was not this Mac: the name of the machine. `None` means this Mac (core change 14).
    pub place: Option<String>,
    /// What the checker has to say about how it ran the check (it ran on another machine, or fell back to this one and why).
    /// The engine writes each as a `Note` just before the check's finished event. Empty for a check that ran here as always.
    pub notes: Vec<(Level, String)>,
}

/// Runs acceptance checks. It does not emit events; the engine does. Implemented by `nk-check`.
pub trait Checker: Send + Sync {
    fn run(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken) -> Outcome<CheckResult>;

    /// Like [`Checker::run`], and calls `started` with what `nk_proc::Owned` holds (the process
    /// id, the start, the tag) so that the engine can write it down as
    /// `EventKind::ProcessStarted`: once before the check's command is started, with the tag
    /// alone and 0 for the other two, and once the moment it runs, with all three. When the
    /// first call fails (the record could not be written), the command is not started and the
    /// fault is the check's; when the second fails, the command is ended and the fault is the
    /// check's. A checker that starts no program keeps this default, which tells nothing.
    fn run_marked(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        let _ = started;
        self.run(check, workdir, cancel)
    }

    /// Like [`Checker::run_marked`], with variables the engine adds to the check's environment.
    /// Today there is one, `NK_BASE`: the commit the work started from. The engine records an
    /// attempt's change as a commit before it runs the checks, so `git diff` with no commit
    /// named shows nothing by then and `HEAD` is the work itself; a check that compares with
    /// the state before the work names `$NK_BASE`. A variable given here is set after the
    /// checker's own rule for the environment, so it always reaches the command. A checker that
    /// starts no program keeps this default, which drops them.
    fn run_with(
        &self,
        check: &CheckSpec,
        workdir: &Path,
        cancel: &CancelToken,
        vars: &[(&str, &str)],
        started: &dyn Fn(u32, u64, u64) -> Outcome<()>,
    ) -> Outcome<CheckResult> {
        let _ = vars;
        self.run_marked(check, workdir, cancel, started)
    }

    /// Like [`Checker::run_with`], for a check that is run BEFORE any work was done (the baseline of a work phase: core change 15).
    /// A result before the work decides nothing about the work, it only says whether the check already passed, so a checker that
    /// confirms a failure somewhere else (the remote checker confirms on this Mac a fail on another machine) may skip that for a
    /// check asked here. The default is [`Checker::run_with`], so every checker that does not know the difference is unchanged and
    /// every line of a log stays what it was. The engine calls this, and only this, for a baseline check.
    fn run_before_work(
        &self,
        check: &CheckSpec,
        workdir: &Path,
        cancel: &CancelToken,
        vars: &[(&str, &str)],
        started: &dyn Fn(u32, u64, u64) -> Outcome<()>,
    ) -> Outcome<CheckResult> {
        self.run_with(check, workdir, cancel, vars, started)
    }
}

/// Puts a question to a person. Implemented by `nk-crew` and by a terminal prompt, and by the gate `nk-serve` gives each run.
///
/// A gate does one of three things:
///
/// - **Answers** with the person's answer (it may wait for it, as a terminal prompt does).
/// - **Fails** with a fault (the question could not be put). The engine goes on without an answer, as it would with no gate.
/// - **Answers a fault of the kind [`FaultKind::Cancelled`]**, which means one of two things, told apart by the run's token.
///   While the token **is** cancelled it is the cancel: the run ends as cancelled. While the token is **not** cancelled it means
///   "this question will be answered later": the engine leaves the run at rest, with the question open in its log and the
///   workspace kept, and writes the engine's rest note for a run that asked a person (the run gives up its place until the answer comes).
///
/// Whoever carries such a run on must be able to answer when the question is asked again (the engine asks it again, as a new
/// question with a new number, with the same title and the same words). **A gate that cannot do that must never answer
/// `Cancelled` with a live token**: under a plain `nk run` the run would be left with a log that has no end and a kept
/// workspace, and print "cancelled".
pub trait HumanGate: Send + Sync {
    fn ask(&self, run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer>;
}

/// Told about every event after it is durable. Must never block the run for long or
/// fail it: implementations swallow and log their own errors. Implemented by `nk-crew`.
pub trait Reporter: Send + Sync {
    fn on_event(&self, event: &Event);
}

/// How a finished run is summarised.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSummary {
    pub run: RunId,
    pub outcome: RunOutcome,
    pub duration_ms: u64,
    /// Sum of every attempt's reported cost. `None` if any attempt had no cost.
    pub cost_usd: Option<f64>,
    pub attempts: u32,
    pub log_path: PathBuf,
}

/// Runs a whole mission. Implemented by `nk-engine`; `nk-eval` runs cases through it.
pub trait MissionRunner: Send + Sync {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary>;

    /// Runs the mission under an id the caller chose (core change 12), so that the caller can
    /// write the run down BEFORE it starts and find it again after a crash. A runner that
    /// cannot be given an id runs the mission under one of its own, which is what this default
    /// does: the id that was used is always the one in the summary.
    fn run_as(&self, spec: &MissionSpec, run: &RunId, cancel: &CancelToken) -> Outcome<RunSummary> {
        let _ = run;
        self.run(spec, cancel)
    }

    /// An id for a run that is about to be started with [`MissionRunner::run_as`], made the way
    /// this runner makes its own. `None` from a runner that cannot be given one.
    fn new_run_id(&self) -> Option<RunId> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runner_that_cannot_be_given_an_id_runs_the_mission_under_its_own() {
        struct Plain(std::sync::atomic::AtomicU32);
        impl MissionRunner for Plain {
            fn run(&self, _spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(RunSummary { run: RunId::new(7, 7), outcome: RunOutcome::Accepted, duration_ms: 0, cost_usd: None, attempts: 0, log_path: PathBuf::new() })
            }
        }
        let plain = Plain(std::sync::atomic::AtomicU32::new(0));
        assert!(plain.new_run_id().is_none(), "it has no id to give");
        let spec = MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: true, phases: Vec::new() };
        let summary = match plain.run_as(&spec, &RunId::new(1, 1), &CancelToken::new()) {
            Ok(summary) => summary,
            Err(fault) => panic!("the plain runner runs: {fault:?}"),
        };
        assert_eq!(plain.0.load(Ordering::SeqCst), 1, "the mission ran once");
        assert_eq!(summary.run, RunId::new(7, 7), "under the runner's own id, which the summary says");
    }

    #[test]
    fn a_child_token_is_cancelled_with_its_parent_and_never_cancels_it() {
        let parent = CancelToken::new();
        let child = parent.child();
        assert!(!child.is_cancelled());
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled(), "a child's cancel leaves its parent alone");

        let parent = CancelToken::new();
        let child = parent.child();
        let grandchild = child.child();
        parent.cancel();
        assert!(child.is_cancelled() && grandchild.is_cancelled(), "a parent's cancel reaches every token under it");
    }

    #[test]
    fn a_rest_is_not_a_cancel_it_reaches_the_tokens_below_and_a_wake_takes_back_only_its_own() {
        let parent = CancelToken::new();
        let child = parent.child();
        assert!(!parent.is_rest_asked() && !child.is_rest_asked());
        // Asked of the one below: the one above is not asked, and nothing is cancelled.
        child.rest();
        assert!(child.is_rest_asked() && !parent.is_rest_asked());
        assert!(!child.is_cancelled() && child.cancelled_by().is_none());
        child.wake();
        assert!(!child.is_rest_asked());
        // Asked of the one above: the one below is asked too, and its own wake does not take that back.
        parent.rest();
        assert!(parent.is_rest_asked() && child.is_rest_asked());
        child.wake();
        assert!(child.is_rest_asked(), "a rest asked above still stands");
        parent.wake();
        assert!(!parent.is_rest_asked() && !child.is_rest_asked());
        // A clone shares the request, as it shares a cancel.
        let other = child.clone();
        child.rest();
        assert!(other.is_rest_asked());
        // A rest and a cancel are separate: one does not set or clear the other.
        child.cancel();
        assert!(child.is_cancelled() && child.is_rest_asked());
        other.wake();
        assert!(child.is_cancelled() && !child.is_rest_asked());
    }

    #[test]
    fn a_cancel_by_name_remembers_the_first_name_and_a_plain_cancel_has_none() {
        let token = CancelToken::new();
        assert_eq!(token.cancelled_by(), None);
        token.cancel();
        assert_eq!(token.cancelled_by(), None, "a plain cancel names nobody");

        let token = CancelToken::new();
        token.cancel_by("@joan in Nanika");
        token.cancel_by("someone else");
        assert!(token.is_cancelled());
        assert_eq!(token.cancelled_by(), Some("@joan in Nanika"), "the first name stands");
        assert_eq!(token.clone().cancelled_by(), Some("@joan in Nanika"), "a clone shares the name");
    }

    #[test]
    fn a_name_belongs_to_the_token_it_was_given_to_and_to_those_under_it() {
        let parent = CancelToken::new();
        let child = parent.child();
        child.cancel_by("@joan in Nanika");
        assert_eq!(parent.cancelled_by(), None, "a child's name is not its parent's");
        assert!(!parent.is_cancelled());

        let parent = CancelToken::new();
        let child = parent.child();
        parent.cancel_by("the person at the keyboard");
        assert!(child.is_cancelled());
        assert_eq!(child.cancelled_by(), Some("the person at the keyboard"), "a child says who stopped the token above it");
    }

    #[test]
    fn events_round_trip_as_one_json_line() {
        let event = Event {
            seq: 3,
            at_ms: 1_700_000_000_000,
            run: RunId::new(1_700_000_000_000, 7),
            phase: Some("build".into()),
            attempt: Some(1),
            kind: EventKind::CheckFinished {
                check: "tests".into(),
                passed: false,
                exit_code: Some(1),
                duration_ms: 1200,
                output_tail: "1 failed".into(),
                place: None,
            },
        };
        let line = serde_json::to_string(&event).unwrap_or_default();
        assert!(line.contains("\"type\":\"check_finished\""), "{line}");
        assert!(!line.contains('\n'));
        let back: Event = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(back, event);
    }

    #[test]
    fn a_baseline_result_and_a_no_evidence_failure_round_trip() {
        let event = Event {
            seq: 4,
            at_ms: 1_700_000_000_000,
            run: RunId::new(1_700_000_000_000, 7),
            phase: Some("build".into()),
            attempt: None,
            kind: EventKind::BaselineFinished {
                check: "tests".into(),
                passed: true,
                exit_code: Some(0),
                duration_ms: 40,
                output_tail: String::new(),
                place: None,
            },
        };
        let line = serde_json::to_string(&event).unwrap_or_default();
        assert!(line.contains("\"type\":\"baseline_finished\""), "{line}");
        assert!(line.contains("\"attempt\":null"), "{line}");
        let back: Event = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(back, event);

        let outcome = PhaseOutcome::Failed { why: FailReason::NoEvidence { checks: vec!["tests".into()] } };
        let line = serde_json::to_string(&outcome).unwrap_or_default();
        assert!(line.contains("\"no_evidence\""), "{line}");
        let back: PhaseOutcome = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(back, outcome);
    }

    #[test]
    fn a_place_round_trips_and_leaves_out_what_is_not_known() {
        let event = Event {
            seq: 3,
            at_ms: 1_700_000_000_000,
            run: RunId::new(1_700_000_000_000, 7),
            phase: None,
            attempt: None,
            kind: EventKind::PlaceRecorded {
                repository: Some(Named { id: Some("repo_1".into()), name: "crew".into() }),
                machine: Some(Named { id: None, name: "the build Mac".into() }),
                base_ref: Some("lead/trunk".into()),
                target: Some("lead/trunk".into()),
                target_commit: Some("a1b2c3d".into()),
            },
        };
        let line = serde_json::to_string(&event).unwrap_or_default();
        assert!(line.contains("\"type\":\"place_recorded\""), "{line}");
        assert!(line.contains("\"machine\":{\"name\":\"the build Mac\"}"), "an id that is not known is left out: {line}");
        let back: Event = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(back, event);

        // A place that knows nothing writes no fields, and reads back from that.
        let empty = EventKind::PlaceRecorded { repository: None, machine: None, base_ref: None, target: None, target_commit: None };
        let line = serde_json::to_string(&empty).unwrap_or_default();
        assert_eq!(line, "{\"type\":\"place_recorded\"}");
        let back: EventKind = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(back, empty);
    }

    #[test]
    fn a_workspace_that_is_not_asked_knows_no_place() {
        struct Plain;
        impl Workspaces for Plain {
            fn prepare(&self, _: &RunId, _: &MissionSpec) -> Outcome<Workspace> {
                Ok(Workspace { path: PathBuf::from("/tmp/x"), branch: String::new(), base_commit: String::new() })
            }
            fn record(&self, _: &Workspace, _: &str) -> Outcome<Option<Change>> { Ok(None) }
            fn release(&self, _: &Workspace, _: bool) -> Outcome<()> { Ok(()) }
            fn discard_changes(&self, _: &Workspace) -> Outcome<bool> { Ok(false) }
            fn tracked_changed(&self, _: &Workspace) -> Outcome<bool> { Ok(false) }
        }
        let spec = MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: true, phases: Vec::new() };
        let workspace = Workspace { path: PathBuf::from("/tmp/x"), branch: String::new(), base_commit: String::new() };
        assert_eq!(Plain.place(&workspace, &spec).ok(), Some(WorkspacePlace::default()));
    }

    #[test]
    fn tiers_climb_and_stop_at_the_top() {
        assert_eq!(Tier::Quick.next(), Tier::Work);
        assert_eq!(Tier::Apex.next(), Tier::Apex);
    }

    /// Core change 14: a check that ran here writes the line it always wrote, one that ran elsewhere says where, and a line from
    /// before the field reads as here.
    #[test]
    fn a_place_is_written_only_when_a_check_did_not_run_here_and_an_old_line_reads_as_here() {
        let here = EventKind::CheckFinished { check: "t".into(), passed: true, exit_code: Some(0), duration_ms: 5, output_tail: String::new(), place: None };
        let line = serde_json::to_string(&here).unwrap_or_default();
        assert_eq!(line, r#"{"type":"check_finished","check":"t","passed":true,"exit_code":0,"duration_ms":5,"output_tail":""}"#, "no place key: the line is what it was");
        let back: EventKind = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(back, here, "a line with no place reads as here");

        let there = EventKind::CheckFinished { check: "t".into(), passed: true, exit_code: Some(0), duration_ms: 5, output_tail: String::new(), place: Some("nk-checks".into()) };
        let line = serde_json::to_string(&there).unwrap_or_default();
        assert!(line.ends_with(r#""place":"nk-checks"}"#), "{line}");
        assert_eq!(serde_json::from_str::<EventKind>(&line).ok(), Some(there));

        let baseline = EventKind::BaselineFinished { check: "t".into(), passed: false, exit_code: Some(1), duration_ms: 5, output_tail: String::new(), place: Some("nk-checks".into()) };
        let line = serde_json::to_string(&baseline).unwrap_or_default();
        assert!(line.contains(r#""place":"nk-checks""#), "{line}");
        assert_eq!(serde_json::from_str::<EventKind>(&line).ok(), Some(baseline));
        let old = r#"{"type":"baseline_finished","check":"t","passed":false,"exit_code":1,"duration_ms":5,"output_tail":""}"#;
        assert!(matches!(serde_json::from_str::<EventKind>(old), Ok(EventKind::BaselineFinished { place: None, .. })));
    }

    /// Core change 15: a checker that knows nothing of the baseline is asked the same way for a check before the work, and a
    /// checker that does know can tell the two apart.
    #[test]
    fn a_check_before_the_work_reaches_run_with_unless_the_checker_says_otherwise() {
        use std::sync::Mutex;
        struct Plain(Mutex<Vec<&'static str>>);
        impl Checker for Plain {
            fn run(&self, _: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
                self.0.lock().map(|mut seen| seen.push("run")).unwrap_or_default();
                Ok(CheckResult { passed: true, exit_code: Some(0), duration_ms: 0, timed_out: false, output_tail: String::new(), place: None, notes: Vec::new() })
            }
        }
        struct Knows(Mutex<Vec<&'static str>>);
        impl Checker for Knows {
            fn run(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken) -> Outcome<CheckResult> {
                self.run_before_work(check, workdir, cancel, &[], &|_, _, _| Ok(())).map(|mut result| {
                    result.output_tail.push_str("after");
                    result
                })
            }
            fn run_with(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, _: &[(&str, &str)], _: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
                self.0.lock().map(|mut seen| seen.push("run_with")).unwrap_or_default();
                Plain(Mutex::new(Vec::new())).run(check, workdir, cancel)
            }
            fn run_before_work(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, _: &[(&str, &str)], _: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
                self.0.lock().map(|mut seen| seen.push("run_before_work")).unwrap_or_default();
                Plain(Mutex::new(Vec::new())).run(check, workdir, cancel)
            }
        }
        let check = CheckSpec { name: "c".into(), argv: vec!["x".into()], timeout_secs: 1 };
        let (path, cancel) = (Path::new("."), CancelToken::new());
        let plain = Plain(Mutex::new(Vec::new()));
        assert!(plain.run_before_work(&check, path, &cancel, &[], &|_, _, _| Ok(())).map(|r| r.passed).unwrap_or(false));
        assert_eq!(*plain.0.lock().unwrap_or_else(|e| e.into_inner()), ["run"], "the default goes run_before_work, run_with, run_marked, run");
        let knows = Knows(Mutex::new(Vec::new()));
        assert!(knows.run_before_work(&check, path, &cancel, &[], &|_, _, _| Ok(())).map(|r| r.passed).unwrap_or(false));
        assert_eq!(*knows.0.lock().unwrap_or_else(|e| e.into_inner()), ["run_before_work"], "a checker that knows is asked in its own way, and run_with is not used");
    }

    /// A first-round review line is what it always was; a line of today reads; a review of a fix keeps the three new
    /// fields and writes only the ones that are not empty.
    #[test]
    fn a_review_line_with_empty_new_fields_is_todays_and_one_with_them_reads_back() {
        let plain = EventKind::ReviewFinished {
            passed: false,
            blockers: vec!["b".into()],
            warnings: vec!["w".into()],
            earlier: Vec::new(),
            open_in_work: Vec::new(),
            open_elsewhere: Vec::new(),
        };
        let line = serde_json::to_string(&plain).unwrap_or_default();
        assert_eq!(line, r#"{"type":"review_finished","passed":false,"blockers":["b"],"warnings":["w"]}"#, "no new key: the line is today's");
        assert_eq!(serde_json::from_str::<EventKind>(&line).ok(), Some(plain), "a line of today reads, the new fields empty");

        let fix = EventKind::ReviewFinished {
            passed: false,
            blockers: vec!["b Still not fixed: no".into()],
            warnings: Vec::new(),
            earlier: vec![
                EarlierBlocker { text: "b".into(), fixed: false, why: "no".into() },
                EarlierBlocker { text: "c".into(), fixed: true, why: String::new() },
            ],
            open_in_work: vec!["src/a.rs:3 x".into()],
            open_elsewhere: Vec::new(),
        };
        let line = serde_json::to_string(&fix).unwrap_or_default();
        assert!(line.contains(r#""earlier":[{"text":"b","fixed":false,"why":"no"},{"text":"c","fixed":true}]"#), "{line}");
        assert!(line.contains(r#""open_in_this_work":["src/a.rs:3 x"]"#) && !line.contains("open_elsewhere"), "{line}");
        assert_eq!(serde_json::from_str::<EventKind>(&line).ok(), Some(fix), "a line with the new fields reads");
    }

    /// The stored key is the prompt's one name, `open_in_this_work`; a log written under the old key still reads.
    #[test]
    fn the_open_in_this_work_key_is_the_one_name_and_an_old_line_with_open_in_work_still_reads() {
        let kind = EventKind::ReviewFinished {
            passed: true,
            blockers: Vec::new(),
            warnings: Vec::new(),
            earlier: Vec::new(),
            open_in_work: vec!["src/a.rs:3 x".into()],
            open_elsewhere: vec!["src/b.rs:1 y".into()],
        };
        let line = serde_json::to_string(&kind).unwrap_or_default();
        assert!(line.contains(r#""open_in_this_work":["src/a.rs:3 x"]"#) && !line.contains(r#""open_in_work""#), "written under the one name: {line}");
        assert_eq!(serde_json::from_str::<EventKind>(&line).ok(), Some(kind.clone()));
        let old = r#"{"type":"review_finished","passed":true,"blockers":[],"warnings":[],"open_in_work":["src/a.rs:3 x"],"open_elsewhere":["src/b.rs:1 y"]}"#;
        assert_eq!(serde_json::from_str::<EventKind>(old).ok(), Some(kind), "a line written with the old key reads");
    }

    #[test]
    fn run_ids_sort_by_time() {
        assert!(RunId::new(1, 9) < RunId::new(2, 0));
    }
}
