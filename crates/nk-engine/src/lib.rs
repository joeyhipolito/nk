//! nk-engine: the loop that runs a mission.
//!
//! [`Engine`] takes the parts a run needs (a worker, a workspace maker, a checker, an
//! optional person to ask, a place to write the log) as `nk-core` traits and runs a
//! [`MissionSpec`] phase by phase. Every step is an event on the log; nothing is passed
//! because a worker said so, only because its checks exited 0 or its review had no
//! blockers. It starts no processes of its own.
//!
//! The pieces:
//! - [`Engine`], built from [`EngineParts`], implements [`MissionRunner`], and can
//!   [`Engine::resume`] a run whose process died (and refuses one whose log does not hold the
//!   exact mission: see the notes there).
//! - [`Policy`] holds the knobs: attempts, review rounds, default tier and runtime,
//!   timeouts, a budget, whether to learn where the checks stand before the work
//!   ([`Baseline`]), whether a reviewer may run things ([`ReviewAccess`]), and which model
//!   name each runtime and tier uses (a name containing `fable` cannot be set).
//! - [`PlaceHint`] is what whoever starts a run can say about its repository and its computer;
//!   the engine writes it down, with where the run starts and lands, as one `PlaceRecorded`
//!   event right after the workspace is ready (see [`Engine::with_place`]).
//! - [`CostFloor`] says what a run or phase is known to have cost when some attempts reported
//!   no cost, so "cost unknown" can be "at least $X (N attempts with no cost reported)".
//! - [`build_prompt`], [`build_prompt_with_access`], [`shell_quote_argv`],
//!   [`parse_review_verdict`] and [`find_verdict_in_text`] are the pure helpers the loop uses.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod altered;
mod ask;
mod cost;
mod head;
mod later;
mod leftover;
mod place;
mod prompt;
mod resume;
mod run;
mod signature;
mod switches;
#[cfg(test)]
mod place_tests;
#[cfg(test)]
mod tests;

pub use ask::{QuestionAbout, QuestionKind, USE_CLAUDE_WORKERS, USE_CODEX_WORKERS, question_about};
pub use cost::{CostFloor, describe_floor};
pub use leftover::{Leftovers, OpenProgram, end_leftovers, end_leftovers_and_say, open_programs};
pub use place::PlaceHint;
pub use switches::COST_NOTE;
pub use later::{LaterVerdict, find_later_verdict_in_text, parse_later_verdict};
pub use prompt::{
    BaselineCheck, LaterInput, PromptInput, ReviewVerdict, build_later_review_prompt, build_prompt, build_prompt_with_access,
    build_prompt_with_costs, build_retry_prompt, find_verdict_in_text, parse_review_verdict, shell_quote_argv,
};

use nk_core::{
    CancelToken, Checker, Event, EventKind, EventSink, Fault, HumanGate, MissionRunner, MissionSpec, Outcome, RunId,
    RunSummary, Runtime, Tier, Worker, Workspace, Workspaces, now_ms,
};
use place::PlacingSink;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// The one line the engine writes (an `Info` note) when a run stops at a boundary because a rest
/// was asked of its token (`CancelToken::rest`). It is not an end: the run has no `RunFinished`,
/// its phase has no `PhaseFinished`, its workspace is kept, and `Engine::resume` carries on with
/// the step that was about to start. A run that rested returns a summary whose outcome is
/// `Cancelled` and whose log does not end with `RunFinished`; a caller that asked for the rest
/// reads that as "paused", and a token that was cancelled is a cancel, whatever else was asked.
/// The engine looks at the request only at the boundaries before a phase, before the checks that
/// come before any work, before an attempt and before a review round, never in the middle of an
/// attempt or a check; a run whose last step passes while a rest is asked simply finishes.
pub const REST_NOTE: &str = "resting: managed work is held, so the run stops before its next step; nothing is finished and nothing is released";

/// The one line the engine writes when a run rests because it asked a person : its gate answered
/// "cancelled" while the run's token was not cancelled, which means "this question will be answered later". Like
/// [`REST_NOTE`] it is not an end, and a log that ends with either note, or with a question that nobody has answered, is a run
/// that rested.
pub const REST_ASKED_NOTE: &str = "resting: the run asked a person and gives up its place until the answer comes; nothing is finished and nothing is released";

/// Gives the sink for a new run, and the path of the log file it writes to.
pub type SinkFactory = Box<dyn Fn(&RunId) -> Outcome<(Arc<dyn EventSink>, PathBuf)> + Send + Sync>;

/// Looks up the text of a persona by name. `None` when there is no such persona.
pub type PersonaLookup = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Whether the engine learns, before a work phase's first attempt, which of its checks already
/// pass. A check that fails before the work and passes after it is evidence the work did
/// something; one that already passed shows only that nothing broke.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Baseline {
    /// Do not run the checks before the work. No baseline events, nothing said to the worker.
    Off,
    /// Run every check before the first attempt and write the results to the log. The worker
    /// is told where each check stands, and a phase accepted although every check already
    /// passed gets a warning (and its reviewer is told). The default.
    #[default]
    Record,
    /// As `Record`, but a phase whose checks all pass before any work is done fails at once
    /// with `FailReason::NoEvidence` and no worker is started.
    Require,
    /// As `Record`, but the checks run in the order the mission wrote them and the baseline
    /// stops right after the first check that fails (a check that could not run counts as a
    /// fail). The checks after it are not run before the work, and the worker is told so. When
    /// every check passes, all of them have run and this is `Record`.
    Proof,
}

/// What a reviewer may do in the workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReviewAccess {
    /// The reviewer is started read-only (`may_write: false`) and told to run nothing that
    /// changes anything. Whatever it changes is thrown away and its verdict is not used. The
    /// default, so a caller that does not ask gets what every earlier round did.
    #[default]
    ReadOnly,
    /// The reviewer is started as a writer is (`may_write: true`), so it can run the project's
    /// tests and other commands in the worker's sandbox and make scratch files. After it
    /// finishes the engine asks the workspace whether a tracked file changed: if so everything
    /// is thrown away, the verdict is not used and the reviewer runs again with a hint; if not,
    /// whatever it left behind is thrown away and the verdict is used.
    MayRun,
}

/// How many characters of an earlier phase's final message a later phase reads, unless told otherwise.
pub const DEFAULT_CARRY_CHARS: usize = 1500;
/// The fewest characters `carry_chars` may be asked to keep (the CLI refuses less).
pub const MIN_CARRY_CHARS: usize = 200;
/// The most characters `carry_chars` may be asked to keep (the CLI refuses more).
pub const MAX_CARRY_CHARS: usize = 20_000;

/// The switches of the techniques meant to spend fewer tokens. Every one is off, or at the
/// number it always was, by default, so that a run behaves exactly as it did before they existed.
/// The reasoning effort of a Claude worker is not here: it is an argument of the program, so it
/// lives in `nk_worker::WorkerConfig`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CostSwitches {
    /// Every worker's standing rules gain one rule: short plain prose for a person.
    pub terse: bool,
    /// A work phase's standing rules gain one rule: the least code that passes. A review does not get it.
    pub lean_code: bool,
    /// How many characters of an earlier phase's final message a later phase's prompt holds.
    pub carry_chars: usize,
    /// A retry of a work phase by the same runtime on the same model goes on in the session of the
    /// attempt before it, and is told only what is new.
    pub resume_retry: bool,
    /// The reasoning effort of a Claude WRITER (a work phase, a fix round) as its word (`"default"`, `"low"`, `"medium"`,
    /// `"high"`). The program's argument itself is set in `nk_worker::WorkerConfig`; the engine uses this word to write the
    /// effort of each attempt it starts into the log (`AttemptStarted::effort`), and to say all the switches a run started with.
    pub effort: &'static str,
    /// The same for a Claude REVIEWER. It is a switch of its own, so that a cheaper writer never means a cheaper
    /// reviewer: `effort` alone leaves every reviewer at the program's default.
    pub review_effort: &'static str,
}

impl Default for CostSwitches {
    fn default() -> Self {
        Self { terse: false, lean_code: false, carry_chars: DEFAULT_CARRY_CHARS, resume_retry: false, effort: "default", review_effort: "default" }
    }
}

/// The knobs of the loop.
#[derive(Clone, Debug)]
pub struct Policy {
    /// Attempts a work phase gets when the phase does not say, counting the first.
    pub max_attempts: u32,
    /// How many times a review may send work back for fixes before a person is asked.
    pub review_rounds: u32,
    /// The tier a phase starts on when it names none.
    pub default_tier: Tier,
    /// The runtime a phase uses when it names none.
    pub default_runtime: Runtime,
    /// Seconds a worker may run when the phase names no timeout.
    pub phase_timeout_secs: u64,
    /// The model name sent to the worker for each runtime and tier. Private, so that nothing can
    /// put a name containing `fable` in it: use [`Policy::set_model`] and [`Policy::model`].
    models: HashMap<(Runtime, Tier), String>,
    /// The most a run may spend, in cents, counting only attempts whose cost is known.
    /// Before every attempt, work or review, the engine checks it: with a person to ask it
    /// asks whether to keep going (and raises the limit by this same amount if so); without
    /// one the phase fails with `OverBudget`. `None` means no limit.
    pub max_cost_cents: Option<u64>,
    /// Whether to run a work phase's checks before its first attempt, and what to do with
    /// what that shows. The baseline uses no attempt and no money, and never runs before a
    /// rework that a review sent back.
    pub baseline: Baseline,
    /// Whether a reviewer may run the project's tests and other commands. See [`ReviewAccess`].
    pub review_access: ReviewAccess,
    /// The runtimes whose program is installed, so that the question a worker that could not start raises
    /// offers to move the run to a runtime that is there and never to one that is not. By default the ones whose
    /// program (`claude`, `codex`) is found in the folders of `PATH`; a caller that starts its programs by another
    /// path says so here.
    pub installed: Vec<Runtime>,
    /// The cost switches, all off by default. See [`CostSwitches`].
    pub cost: CostSwitches,
    /// How a review that follows a send-back is run. The engine's own default is [`LaterReviews::Full`], today's loop,
    /// so that every caller that does not ask gets what it always got; the command line sets [`LaterReviews::Fix`].
    pub later_reviews: LaterReviews,
}

/// How a review that follows a send-back is run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LaterReviews {
    /// Every round is the first round: the same prompt, the same verdict (`blockers` and `warnings`), nothing new written, no
    /// follow-up mission. Today's loop, byte for byte.
    #[default]
    Full,
    /// A review after a send-back judges the fix: it is told what was sent back and what the fix changed, it answers for each
    /// blocker, and what else it finds is written down as an open finding that blocks nothing. A run that ends accepted with
    /// open findings in its work gets a follow-up mission written beside its log.
    Fix,
}

impl LaterReviews {
    /// The word for the switch: `full` or `fix`.
    pub fn word(self) -> &'static str {
        match self {
            LaterReviews::Full => "full",
            LaterReviews::Fix => "fix",
        }
    }

    /// Reads `full` or `fix` (any case, spaces round it ignored). `None` for any other word.
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "full" => Some(LaterReviews::Full),
            "fix" => Some(LaterReviews::Fix),
            _ => None,
        }
    }
}

impl Policy {
    /// The model name for a runtime and tier. Empty when none is configured, which
    /// leaves the choice to the worker.
    pub fn model(&self, runtime: Runtime, tier: Tier) -> String {
        self.models.get(&(runtime, tier)).cloned().unwrap_or_default()
    }

    /// Sets the model name for a runtime and tier. A name containing `fable`, in any case, is
    /// refused with `Fault::invalid` and nothing changes: no worker runs a Fable model, so the
    /// table that names the models cannot hold one. An empty name leaves the choice to the
    /// worker (see [`Policy::clear_model`]).
    pub fn set_model(&mut self, runtime: Runtime, tier: Tier, name: impl Into<String>) -> Outcome<()> {
        let name = name.into();
        if name.to_lowercase().contains("fable") {
            return Err(Fault::invalid(format!(
                "the model `{name}` is not allowed: no worker runs a model whose name contains `fable`. Use another model, such as opus"
            )));
        }
        self.models.insert((runtime, tier), name);
        Ok(())
    }

    /// Clears the model name for a runtime and tier, so the worker (or the program's own
    /// configuration) chooses.
    pub fn clear_model(&mut self, runtime: Runtime, tier: Tier) {
        self.models.insert((runtime, tier), String::new());
    }
}

impl Default for Policy {
    /// The Claude ladder ends at Opus: `think` and `apex` are both Opus, so a third attempt
    /// repeats it. No mission uses the Fable model.
    fn default() -> Self {
        let tiers = [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex];
        let claude = ["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5", "claude-opus-5-5"];
        let mut models = HashMap::new();
        for (tier, name) in tiers.iter().zip(claude) {
            models.insert((Runtime::Claude, *tier), name.to_string());
            models.insert((Runtime::Codex, *tier), "gpt-6-nova".to_string());
        }
        Self {
            max_attempts: 3,
            review_rounds: 2,
            default_tier: Tier::Work,
            default_runtime: Runtime::Claude,
            phase_timeout_secs: 1800,
            models,
            max_cost_cents: None,
            baseline: Baseline::default(),
            review_access: ReviewAccess::default(),
            installed: installed_on_path(),
            cost: CostSwitches::default(),
            later_reviews: LaterReviews::default(),
        }
    }
}

/// The runtimes whose program is an executable file in a folder of `PATH`.
fn installed_on_path() -> Vec<Runtime> {
    use std::os::unix::fs::PermissionsExt;
    let Some(path) = std::env::var_os("PATH") else { return Vec::new() };
    let found = |program: &str| {
        std::env::split_paths(&path).any(|dir| dir.join(program).metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
    };
    [(Runtime::Claude, "claude"), (Runtime::Codex, "codex")].into_iter().filter(|(_, program)| found(program)).map(|(runtime, _)| runtime).collect()
}

/// Everything an [`Engine`] is built from.
pub struct EngineParts {
    /// Runs one agent attempt.
    pub worker: Arc<dyn Worker>,
    /// Makes the isolated workspace and commits work in it.
    pub workspaces: Arc<dyn Workspaces>,
    /// Runs acceptance checks.
    pub checker: Arc<dyn Checker>,
    /// Asks a person when the run is stuck. Without one, a stuck phase just fails.
    pub gate: Option<Arc<dyn HumanGate>>,
    /// Makes the event sink and log path for each new run.
    pub sinks: SinkFactory,
    /// The knobs of the loop.
    pub policy: Policy,
    /// Finds persona text by name.
    pub personas: PersonaLookup,
}

/// Runs missions. Cheap to share; each [`MissionRunner::run`] call is an independent run.
pub struct Engine {
    parts: EngineParts,
    counter: AtomicU32,
    /// What the caller said about the repository and the computer, shared with the sink
    /// wrapper that writes the place down.
    hint: Arc<Mutex<PlaceHint>>,
    /// The worker that runs the REVIEW phases, when it is not the same as the one that runs the rest (a reviewer
    /// may be started with another reasoning effort than a writer).
    review_worker: Option<Arc<dyn Worker>>,
}

impl Engine {
    /// An engine over the given parts. It tells nothing about the repository or the computer
    /// until [`Engine::with_place`] says so.
    pub fn new(mut parts: EngineParts) -> Self {
        let hint = Arc::new(Mutex::new(PlaceHint::default()));
        // Every run's sink is wrapped so that, right after the workspace is ready, the place of
        // the run is written down (see `place.rs`).
        let unreachable: SinkFactory = Box::new(|_| Err(Fault::internal("the sink factory was taken")));
        let made = std::mem::replace(&mut parts.sinks, unreachable);
        let (workspaces, shared) = (Arc::clone(&parts.workspaces), Arc::clone(&hint));
        parts.sinks = Box::new(move |run| {
            let (sink, path) = made(run)?;
            Ok((PlacingSink::wrap(sink, Arc::clone(&workspaces), Arc::clone(&shared), None, false), path))
        });
        Self { parts, counter: AtomicU32::new(0), hint, review_worker: None }
    }

    /// Runs every review phase with `worker` instead of the one in the parts. The parts' worker still runs the
    /// work phases and fix rounds. The engine records each attempt's effort from [`CostSwitches`], so the caller must have
    /// started `worker` with the effort `review_effort` says (and the parts' worker with the one `effort` says). Without this,
    /// the one worker runs the reviews too, and the engine records the writers' `effort` for them.
    pub fn with_review_worker(mut self, worker: Arc<dyn Worker>) -> Self {
        self.review_worker = Some(worker);
        self
    }

    /// Says what is known about where this engine's runs happen: the repository as the team
    /// names it, and the computer. The engine writes both into each run's `PlaceRecorded`
    /// event, with where the run starts and lands. Nothing is said by default.
    pub fn with_place(self, place: PlaceHint) -> Self {
        *self.hint.lock().unwrap_or_else(PoisonError::into_inner) = place;
        self
    }

    /// A run id that is unique within this process and sorts by start time.
    fn next_run_id(&self) -> RunId {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        RunId::new(now_ms(), std::process::id().wrapping_shl(8) ^ n)
    }

    /// Carries on a run whose process died. The caller has read the run's `events` and
    /// reopened its log as `sink` (with `log_path` its path); the sink factory is not used.
    ///
    /// - A run whose log does not hold the exact mission is refused with `Fault::invalid` and
    ///   a plain sentence ("start the run again"): when the cleaner changed the mission text or
    ///   a check as the log stored them (a value it hides, the password of an address), the log's
    ///   first line says so (`"mission_altered":true`), and carrying on would run words that are
    ///   not the person's. A mission the cleaner did not touch resumes as below.
    /// - The mission, run id and workspace come from the `RunStarted` and `WorkspaceReady`
    ///   events. If the workspace folder is gone, the run is finished as failed (`Internal`)
    ///   and the summary says so. A run that already has `RunFinished` is refused with
    ///   `Fault::invalid`, as are events with no `RunStarted`.
    /// - A note says how the run is carried on, written first (there is never a second `RunStarted`): "resumed after a rest" at
    ///   `Info` when the log ends with a rest note ([`REST_NOTE`] or [`REST_ASKED_NOTE`]), "resumed after interruption" at `Warn`
    ///   otherwise. A log that ends with a question nobody answered is carried on by the rules of a rest (the attempt that was
    ///   judged is judged again, with no worker) but is called an interruption: a terminal run killed at its prompt, or a loop
    ///   killed between the put of the question and the note, was interrupted.
    /// - Phases that finished (passed, failed or skipped) are not run again.
    /// - A phase started but never finished gets a fresh attempt numbered after the
    ///   highest seen, on the tier of the interrupted one, with a line in its prompt saying
    ///   an earlier attempt was interrupted. Work left uncommitted in the workspace is
    ///   committed first. An interrupted rework carries on with its review blockers.
    /// - The `BaselineFinished` events already in the log are kept: a phase whose baseline is
    ///   complete does not run it again, and one interrupted part-way runs only the checks
    ///   that have no result yet. Files the interrupted baseline checks left behind are
    ///   thrown away, never committed as work.
    /// - A question asked of a person and never answered is asked again with a new id.
    /// - Phases never started run as normal.
    /// - The place of the run is not written again when its log has one: a resumed run keeps
    ///   the one it has. A run that died before its workspace was ready makes one now and writes
    ///   its place then. A run that died after its workspace was ready and before its place was
    ///   written (the log has a workspace and no place) writes the place right after the resume
    ///   note, asking the workspace maker as a new run does.
    ///
    /// The summary's cost and attempts cover the whole run, old events included. The cost is
    /// `None` if any finished attempt lacked one, or an attempt never finished. A budget
    /// starts again from `Policy::max_cost_cents`, set against everything spent so far.
    pub fn resume(
        &self,
        events: &[Event],
        sink: Arc<dyn EventSink>,
        log_path: PathBuf,
        cancel: &CancelToken,
    ) -> Outcome<RunSummary> {
        // Before anything else is done with the run, not even deciding whether to refuse it:
        // an engine that died while an agent or a check was running left that program running
        // in the workspace, and a new attempt, a finish as cancelled and the release of the
        // workspace must not happen beside it (see `leftover.rs`).
        // The ending is done at once; what it did is written in the log only once the run is
        // known to be one that is carried on: a run that is refused is left exactly as it was.
        let leftovers = end_leftovers(events);
        altered::refuse_if_altered(&log_path)?;
        if let Some((level, message)) = leftovers.note() {
            sink.emit(None, None, EventKind::Note { level, message })?;
        }
        let spec = events.iter().find_map(|event| match &event.kind {
            EventKind::RunStarted { spec, .. } => Some(spec.clone()),
            _ => None,
        });
        let placed = events.iter().any(|event| matches!(event.kind, EventKind::PlaceRecorded { .. }));
        let workspace = events.iter().rev().find_map(|event| match &event.kind {
            EventKind::WorkspaceReady { path, branch, base_commit } => {
                Some(Workspace { path: path.clone(), branch: branch.clone(), base_commit: base_commit.clone() })
            }
            _ => None,
        });
        let sink = PlacingSink::wrap_resumed(sink, Arc::clone(&self.parts.workspaces), Arc::clone(&self.hint), spec, placed, workspace);
        run::resume_mission(self, events, sink, log_path, cancel)
    }
}

impl MissionRunner for Engine {
    /// Runs the mission to the end. `Err` only when the log itself cannot be written;
    /// every other failure is a failed [`RunSummary::outcome`].
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        run::run_mission(self, spec, None, cancel)
    }

    /// The same, under the id the caller chose: the caller wrote it down before this call.
    fn run_as(&self, spec: &MissionSpec, run: &RunId, cancel: &CancelToken) -> Outcome<RunSummary> {
        run::run_mission(self, spec, Some(run), cancel)
    }

    fn new_run_id(&self) -> Option<RunId> {
        Some(self.next_run_id())
    }
}

#[cfg(test)]
mod model_table_tests {
    use super::*;

    #[test]
    fn no_tier_of_the_claude_table_names_the_fable_model_and_the_top_of_the_ladder_is_opus() {
        let policy = Policy::default();
        for tier in [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex] {
            let name = policy.model(Runtime::Claude, tier);
            assert!(!name.to_lowercase().contains("fable"), "{tier:?} names {name}");
        }
        assert_eq!(policy.model(Runtime::Claude, Tier::Apex), "claude-opus-5-5");
        assert_eq!(
            policy.model(Runtime::Claude, Tier::Apex),
            policy.model(Runtime::Claude, Tier::Think),
            "a third attempt repeats Opus"
        );
    }

    #[test]
    fn the_table_cannot_be_set_to_a_fable_model_in_any_case_and_is_left_as_it_was() {
        let mut policy = Policy::default();
        for name in ["claude-fable-5-2", "Fable", "my-FABLE-thing"] {
            let fault = policy.set_model(Runtime::Claude, Tier::Think, name).unwrap_err();
            assert_eq!(fault.kind, nk_core::FaultKind::Invalid, "{name}");
            assert!(fault.message.contains(name) && fault.message.contains("not allowed"), "{}", fault.message);
        }
        assert_eq!(policy.model(Runtime::Claude, Tier::Think), "claude-opus-5-5", "a refused name changes nothing");
        // Codex's table too.
        assert!(policy.set_model(Runtime::Codex, Tier::Work, "gpt-fable").is_err());
        assert_eq!(policy.model(Runtime::Codex, Tier::Work), "gpt-6-nova");
    }

    #[test]
    fn other_names_can_be_set_and_cleared() {
        let mut policy = Policy::default();
        policy.set_model(Runtime::Claude, Tier::Quick, "claude-opus-5-5").unwrap();
        assert_eq!(policy.model(Runtime::Claude, Tier::Quick), "claude-opus-5-5");
        policy.set_model(Runtime::Codex, Tier::Apex, "").unwrap();
        assert_eq!(policy.model(Runtime::Codex, Tier::Apex), "");
        policy.clear_model(Runtime::Claude, Tier::Work);
        assert_eq!(policy.model(Runtime::Claude, Tier::Work), "", "the worker chooses");
    }

    #[test]
    fn a_cloned_policy_keeps_the_same_guarantee() {
        let mut policy = Policy::default().clone();
        assert!(policy.set_model(Runtime::Claude, Tier::Work, "fable").is_err());
        assert!(!format!("{policy:?}").to_lowercase().contains("fable"));
    }
}
