//! Building the real parts of the engine and joining them: the worker, the git
//! workspaces, the checker, a run log per run, the progress printer, Nanika, and the gate.

use crate::args::AskMode;
use crate::gate::TerminalGate;
use crate::machine::this_computer;
use crate::narrate::Narrator;
use crate::places::{Places, read_persona};
use crate::sandbox::{SandboxSettings, apply, reviews_suffix, sandbox_line};
use crate::tiers::{RoutedRunner, take_notes};
use nk_check::ProcessChecker;
use nk_core::env::clean;
use nk_core::{
    CancelToken, Change, Event, EventKind, EventSink, Fault, HumanGate, Level, MissionRunner, MissionSpec, Named, Outcome, Reporter,
    RunId, Runtime, Tier, Workspace, WorkspacePlace, Workspaces, now_ms,
};
use nk_nika::{NikaCli, NikaConfig, NikaLink, DeliveryHow, PatchDiff, PatchRequest, PatchSource};
use nk_deliver::Delivered;
use nk_engine::{Engine, EngineParts, PlaceHint, Policy};
use nk_git::{GitWorkspaces, RunPatch};
use nk_jev::Jev;
use nk_log::RunLog;
use nk_room::Room;
use nk_worker::{ProcessWorker, WorkerConfig, resolve_program};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The channel Nanika questions are tied to when the person gave no `--crew-channel`.
/// Only reporting posts to a channel, and reporting is only on with `--crew-channel`, so
/// this default is never actually posted to.
const DEFAULT_NIKA_CHANNEL: &str = "#runs";

/// The file `nk run` leaves in a run's folder when the run's events went to the Nanika server.
/// `nk deliver` looks for it to know whether the delivery is worth telling Nanika about.
pub(crate) const NIKA_MARKER: &str = "nika.json";

/// What the marker was called before the app became Nanika. A run made then left it, and it is
/// still read (it is never written).
const OLD_MARKER: &str = "crew.json";

/// Whether the folder of a run holds the marker: `nika.json`, or the old `crew.json` of a run
/// made before the rename.
pub(crate) fn has_marker(run_dir: &Path) -> bool {
    run_dir.join(NIKA_MARKER).is_file() || run_dir.join(OLD_MARKER).is_file()
}

/// How long `nika run delivered` may take.
const NIKA_RECORD_TIMEOUT: Duration = Duration::from_secs(30);

/// Where the Ctrl-C handler finds the log of the run in progress.
pub(crate) type SinkSlot = Arc<Mutex<Option<Arc<dyn EventSink>>>>;

/// Makes the reporters for one run's log. It is given the events the log already holds
/// (none for a new run), so a printer can carry on from where an earlier process stopped, and
/// the Nanika link knows the run's place whole (its workspace and the place the log wrote down).
pub(crate) type MakeReporters = Arc<dyn Fn(&[Event]) -> Vec<Arc<dyn Reporter>> + Send + Sync>;

/// What to wire, beyond the places.
#[derive(Clone, Debug)]
pub(crate) struct WireOptions {
    pub runtime: Option<Runtime>,
    pub ask: AskMode,
    pub nika_channel: Option<String>,
    /// The most a run may spend, in cents. `None` means no limit.
    pub budget_cents: Option<u64>,
    /// How writing workers are confined, whether checks are run before the work, and what a
    /// reviewer may do (settled from the flags, the settings file and the environment by the
    /// command).
    pub sandbox: SandboxSettings,
    pub quiet: bool,
    pub verbose: bool,
}

/// Things a caller can hand in instead of having them built from the [`WireOptions`]: this is
/// how `nk serve` gives each mission the gate and the reporter of its own Nanika thread.
#[derive(Default)]
pub(crate) struct Extras {
    /// Asks people instead of the gate `WireOptions::ask` would make.
    pub gate: Option<Arc<dyn HumanGate>>,
    /// Told about every event of every run, after the progress printer.
    pub reporters: Vec<Arc<dyn Reporter>>,
    /// The slot the Ctrl-C handler reads the current run's log from. Several engines can
    /// share one slot, so one handler serves a program that builds an engine per mission, one
    /// at a time. **`nk serve` keeps more than one run in motion, so it gives each run
    /// a slot of its own**: a slot two runs share would hand the second the notes of the first.
    pub slot: Option<SinkSlot>,
    /// `--no-upload`: the Nanika link posts its messages but does not send the run's events
    /// (or its change) to the Nanika server. Off by default, so a run that reports to Nanika
    /// uploads.
    pub no_upload: bool,
    /// Jev, when it is on: each work phase's starting tier is then chosen before the run (see
    /// `tiers`). `None` falls back to `NK_JEV_KEY_FILE`; with neither, tiers are the plan's.
    pub jev: Option<Arc<Jev>>,
    /// `nk serve`: once this token trips, a run that is stopped is left resumable instead of
    /// finished: its `RunFinished { Cancelled }` is not written and its workspace is not
    /// released, so the next start carries it on with `Engine::resume`.
    pub stop: Option<CancelToken>,
    /// `nk serve`: leave the marker beside each run's log (the run's events go to the Nanika
    /// server), so a later `nk deliver` by hand is recorded in Nanika. The text is what the marker
    /// calls its channel.
    pub marker: Option<String>,
    /// What the caller knows about where the run is: the repository as Nanika names it, and the
    /// computer. The engine writes it into the run's log with where the run starts and lands.
    /// A computer that is not given is this computer, as the system names it.
    pub place: PlaceHint,
    /// The room every check of the run waits for. The default is this Mac's, as the environment says.
    pub room: RoomUse,
    /// What trying to apply a `sandbox-exec` profile came to (fix round 1, review W5). `None` tries it for real when the run is
    /// wired; a test hands in what it wants the probe to have found.
    pub wall_probe: Option<nk_check::Probe>,
}

/// Which room the checks of a run wait for.
// `Off` and `Given` are chosen by tests only; the program always uses the environment's room.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, Default)]
pub(crate) enum RoomUse {
    /// This Mac's room: `NK_ROOM_DIR`, else `~/.alluka/engine/room`, with the off switch (`NK_ROOM=off`) read from the environment.
    #[default]
    FromEnvironment,
    /// This Mac's room as [`RoomUse::FromEnvironment`] has it, except that an inherited `NK_ROOM_HELD` is ignored. `nk serve` is
    /// this: a long-lived process that was started from a held context (a release script run under `nk room run`) would
    /// otherwise pass every check it ever runs straight through.
    NotHeld,
    /// No room: the checks wait for nothing. For tests that must never read the real room or the real memory pressure.
    Off,
    /// This room, as it is given (tests with a room of their own).
    Given(Room),
}

/// A wired engine and the handles the commands need around it.
pub(crate) struct Wired {
    pub engine: Arc<Engine>,
    /// What runs a new mission: the engine, or the engine behind the tier choice when Jev is
    /// on. `nk run` and `nk serve` use this; `resume` and evals use the engine itself, because
    /// a resumed run's phases already have their tiers and an eval measures the engine as it is.
    pub runner: Arc<dyn MissionRunner>,
    /// The sink of the run in progress, for the Ctrl-C handler.
    pub slot: SinkSlot,
    /// The Nanika link, kept so the command can wait for it to finish posting.
    pub nika: Option<Arc<NikaLink>>,
    /// Makes the progress printer (and the Nanika reporter) for a log opened by the caller,
    /// as `nk resume` does. New runs get theirs from the engine's sink factory. Given the
    /// log's history, it also tells the Nanika link what the log already holds.
    pub reporters: MakeReporters,
    /// The one line about the sandbox, for a caller that opens the log itself to print right
    /// after the run id and log path (new runs print it from the engine's sink factory).
    /// `None` when `--quiet` is given and the sandbox is on, so there is nothing to say.
    pub sandbox_line: Option<String>,
    /// Set when a stopped run was left resumable (see `Extras::stop`): its workspace is kept.
    pub held: Arc<AtomicBool>,
}

/// Empties the slot when it goes, so that a run's log (and its writer lock) is held by nobody once the run
/// has returned: a loop that runs many missions, and carries a rested one on, must be able to reopen the log
/// of a run it ran itself. The slot holds a run's sink only while that run is in progress.
///
/// **It empties the slot only when the slot still holds the sink this run put there** (`Arc::ptr_eq`), and a run
/// fills the slot only when it is empty ([`fill_slot`]): a stop or a drop that is finished on the loop's thread
/// while another run is in motion must not take the slot from that run, nor empty it under the engine.
pub(crate) struct EmptyOnDrop {
    slot: SinkSlot,
    /// The sink this guard's run put in the slot, when it is known (a caller that fills the slot itself).
    mine: Option<Arc<dyn EventSink>>,
    /// Whether the sink is the one the engine's sink factory put in the slot from this thread (a run started
    /// through the engine's runner, which makes its own sink).
    from_thread: bool,
}

thread_local! {
    /// The sink that [`fill_slot`] last put in a slot from this thread, until the guard of that run takes it.
    static FILLED: std::cell::RefCell<Option<Arc<dyn EventSink>>> = const { std::cell::RefCell::new(None) };
}

/// Puts `sink` in the slot when it is empty. True when it did: the slot then holds this run's sink, and only this
/// run's guard empties it. A slot that holds another run's sink is left alone.
pub(crate) fn fill_slot(slot: &SinkSlot, sink: &Arc<dyn EventSink>) -> bool {
    let Ok(mut current) = slot.lock() else { return false };
    if current.is_some() {
        return false;
    }
    *current = Some(sink.clone());
    true
}

/// [`fill_slot`] for the engine's sink factory: the sink it put is also kept for the guard of the run that is being
/// started from this thread ([`EmptyOnDrop::for_this_thread`]), which empties the slot of it when the run returns.
fn fill_slot_for_run(slot: &SinkSlot, sink: &Arc<dyn EventSink>) {
    if fill_slot(slot, sink) {
        FILLED.with(|filled| *filled.borrow_mut() = Some(sink.clone()));
    }
}

impl EmptyOnDrop {
    /// A guard for a run started through the engine's runner: the sink its factory puts in the slot from this
    /// thread is the one it empties.
    pub(crate) fn for_this_thread(slot: SinkSlot) -> Self {
        FILLED.with(|filled| *filled.borrow_mut() = None);
        Self { slot, mine: None, from_thread: true }
    }

    /// A guard for a run whose caller put `mine` in the slot (`None`: it found the slot taken and put nothing).
    pub(crate) fn holding(slot: SinkSlot, mine: Option<Arc<dyn EventSink>>) -> Self {
        Self { slot, mine, from_thread: false }
    }
}

impl Drop for EmptyOnDrop {
    fn drop(&mut self) {
        let mine = self.mine.take().or_else(|| if self.from_thread { FILLED.with(|filled| filled.borrow_mut().take()) } else { None });
        let Some(mine) = mine else { return };
        if let Ok(mut current) = self.slot.lock()
            && current.as_ref().is_some_and(|held| Arc::ptr_eq(held, &mine))
        {
            *current = None;
        }
    }
}

/// Runs missions through `inner` and empties the slot when each returns (see [`EmptyOnDrop`]).
struct SlotEmptied {
    inner: Arc<dyn MissionRunner>,
    slot: SinkSlot,
}

impl MissionRunner for SlotEmptied {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<nk_core::RunSummary> {
        let _empty = EmptyOnDrop::for_this_thread(self.slot.clone());
        self.inner.run(spec, cancel)
    }

    fn run_as(&self, spec: &MissionSpec, run: &nk_core::RunId, cancel: &CancelToken) -> Outcome<nk_core::RunSummary> {
        let _empty = EmptyOnDrop::for_this_thread(self.slot.clone());
        self.inner.run_as(spec, run, cancel)
    }

    fn new_run_id(&self) -> Option<nk_core::RunId> {
        self.inner.new_run_id()
    }
}

/// An event sink that, once the stop token has tripped, leaves `RunFinished { Cancelled }` out
/// of the log. What is in the log is then what a killed process would have left, which is
/// exactly what `Engine::resume` carries on. Everything else goes through.
pub(crate) struct GentleSink {
    pub inner: Arc<dyn EventSink>,
    pub stop: CancelToken,
    pub held: Arc<AtomicBool>,
    pub run: RunId,
}

impl EventSink for GentleSink {
    fn emit(&self, phase: Option<&nk_core::PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        if self.stop.is_cancelled() && matches!(kind, EventKind::RunFinished { outcome: nk_core::RunOutcome::Cancelled }) {
            self.held.store(true, Ordering::SeqCst);
            // Nothing was written: the event is only handed back to the engine, with no number.
            return Ok(Event { seq: 0, at_ms: now_ms(), run: self.run.clone(), phase: phase.cloned(), attempt, kind });
        }
        self.inner.emit(phase, attempt, kind)
    }
}

/// Prints a line to stderr, ignoring a closed pipe.
pub(crate) fn stderr_line(text: &str) {
    let mut err = std::io::stderr();
    let _ = writeln!(err, "{text}");
}

/// With `--quiet` only the final line of a run is printed.
fn shown_when_quiet(kind: &EventKind) -> bool {
    matches!(kind, EventKind::RunFinished { .. })
}

/// A [`Reporter`] that prints one line per meaningful event to stderr.
struct ProgressPrinter {
    narrator: Mutex<Narrator>,
    quiet: bool,
}

impl ProgressPrinter {
    /// A printer that has already "seen" `history`, so its times and totals carry on from it.
    fn after(history: &[Event], verbose: bool, quiet: bool) -> Self {
        let mut narrator = Narrator::new(verbose);
        for event in history {
            let _ = narrator.line(event);
        }
        Self { narrator: Mutex::new(narrator), quiet }
    }

    /// The line to print for this event, if any.
    ///
    /// The narrator is given **every** event, quiet or not: the final line's duration,
    /// attempt count and cost are summed from the events before it. `--quiet` only decides
    /// which lines are printed.
    fn handle(&self, event: &Event) -> Option<String> {
        let line = match self.narrator.lock() {
            Ok(mut narrator) => narrator.line(event),
            Err(_) => None,
        };
        if self.quiet && !shown_when_quiet(&event.kind) { None } else { line }
    }
}

impl Reporter for ProgressPrinter {
    fn on_event(&self, event: &Event) {
        if let Some(line) = self.handle(event) {
            stderr_line(&line);
        }
    }
}

/// Wraps the git workspaces so their non-fatal warnings (a failed fetch, an unknown
/// default branch) become `Note` events in the run log, where `status` and Nanika see them.
struct NotingWorkspaces {
    inner: Arc<GitWorkspaces>,
    slot: SinkSlot,
    reported: Mutex<usize>,
    /// Set when a stopped run was left resumable: its workspace folder stays where it is.
    held: Arc<AtomicBool>,
}

impl NotingWorkspaces {
    /// Writes the notes the tier choice left for this run, one per phase, as `Info` notes.
    fn pass_on_tier_notes(&self) {
        let notes = take_notes();
        if notes.is_empty() {
            return;
        }
        let sink = self.slot.lock().ok().and_then(|slot| slot.clone());
        if let Some(sink) = sink {
            for (phase, message) in notes {
                let _ = sink.emit(Some(&phase), None, EventKind::Note { level: Level::Info, message });
            }
        }
    }

    fn pass_on_warnings(&self) {
        let warnings = self.inner.warnings();
        let Ok(mut reported) = self.reported.lock() else { return };
        let sink = self.slot.lock().ok().and_then(|slot| slot.clone());
        for warning in warnings.iter().skip(*reported) {
            if let Some(sink) = &sink {
                let _ = sink.emit(None, None, EventKind::Note { level: Level::Warn, message: warning.clone() });
            }
        }
        *reported = warnings.len();
    }
}

impl Workspaces for NotingWorkspaces {
    fn prepare(&self, run: &RunId, spec: &MissionSpec) -> Outcome<Workspace> {
        // The engine prepares the workspace right after `RunStarted` and before any phase, on
        // the thread that started the run: the reasons for each phase's starting tier, left by
        // the tier choice, go into the log here.
        self.pass_on_tier_notes();
        let result = self.inner.prepare(run, spec);
        self.pass_on_warnings();
        result
    }
    fn record(&self, workspace: &Workspace, message: &str) -> Outcome<Option<Change>> {
        self.inner.record(workspace, message)
    }
    fn release(&self, workspace: &Workspace, discard: bool) -> Outcome<()> {
        if self.held.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.inner.release(workspace, discard)
    }
    fn discard_changes(&self, workspace: &Workspace) -> Outcome<bool> {
        self.inner.discard_changes(workspace)
    }
    fn tracked_changed(&self, workspace: &Workspace) -> Outcome<bool> {
        self.inner.tracked_changed(workspace)
    }
    /// What the git workspaces chose for this workspace: where it started and where its work
    /// is meant to land. The engine writes it down right after `prepare`.
    fn place(&self, workspace: &Workspace, spec: &MissionSpec) -> Outcome<WorkspacePlace> {
        self.inner.place(workspace, spec)
    }
}

/// The place hint a run is wired with: what the caller gave, and for a computer the caller did
/// not name, `computer` (this computer, as the system names it, when that can be read).
fn place_hint(given: PlaceHint, computer: Option<Named>) -> PlaceHint {
    PlaceHint { repository: given.repository, machine: given.machine.or(computer) }
}

/// The variable that names the model of every Codex tier.
pub(crate) const CODEX_MODEL_VARIABLE: &str = "NK_CODEX_MODEL";

/// What `NK_CODEX_MODEL` asks for: its value without the spaces around it, or `None` when it is not set, is empty (or only
/// spaces), or is not text.
pub(crate) fn codex_model_asked(value: Option<&std::ffi::OsStr>) -> Option<String> {
    let text = value?.to_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The rule of `NK_CODEX_MODEL`, for the value `asked` (see [`codex_model_asked`]): `None` leaves the table as it is (Codex's own
/// configured model); a name becomes the model of every Codex tier (quick, work, think, apex). A name that
/// [`Policy::set_model`] refuses (it holds `fable`) is that refusal and changes nothing: the check is made on the first tier,
/// before any is set, and the name is the same for the rest.
pub(crate) fn apply_codex_model(policy: &mut Policy, asked: Option<&str>) -> Outcome<()> {
    let Some(name) = asked else { return Ok(()) };
    for tier in [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex] {
        policy.set_model(Runtime::Codex, tier, name)?;
    }
    Ok(())
}

/// The engine's policy for these options. Codex model names are left empty so Codex uses
/// its own configured model: the engine's built-in Codex names are a guess, and a wrong
/// name would fail every Codex attempt. Unless `NK_CODEX_MODEL` is set and not empty: then
/// that name is the model of every Codex tier ([`apply_codex_model`]); a name the table
/// refuses changes nothing here, and `nk doctor` says so in its `codex model` row.
pub(crate) fn policy(runtime: Option<Runtime>) -> Policy {
    policy_with(runtime, codex_model_asked(std::env::var_os(CODEX_MODEL_VARIABLE).as_deref()).as_deref())
}

/// [`policy`] for the model `asked` of Codex (what [`codex_model_asked`] gave), whatever the environment says.
pub(crate) fn policy_with(runtime: Option<Runtime>, asked: Option<&str>) -> Policy {
    let mut policy = Policy::default();
    if let Some(runtime) = runtime {
        policy.default_runtime = runtime;
    }
    for tier in [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex] {
        policy.clear_model(Runtime::Codex, tier);
    }
    // A refused name changes nothing: the table keeps what it had.
    let _ = apply_codex_model(&mut policy, asked);
    policy
}

/// The runtimes whose CONFIGURED program is really there: the file the worker would start, found the way the worker finds it
/// (`nk_worker::resolve_program`: a path as it is, a bare name in the folders of `path_var`, links followed). A program that is
/// not there is not installed, even when another program of the same name is on `PATH`.
pub(crate) fn installed_runtimes(claude: &Path, codex: &Path, path_var: Option<&std::ffi::OsStr>) -> Vec<Runtime> {
    [(Runtime::Claude, claude), (Runtime::Codex, codex)]
        .into_iter()
        .filter(|(_, program)| resolve_program(program, path_var).is_some())
        .map(|(runtime, _)| runtime)
        .collect()
}

/// The policy a run is wired with: [`policy`] plus the spending limit, if one was given, the
/// baseline setting, what a reviewer may do, and which runtimes are installed (the programs `places`
/// names, so that the question a worker that could not start raises offers a switch only to a runtime
/// that is there).
pub(crate) fn engine_policy(options: &WireOptions, places: &Places) -> Policy {
    let mut policy = policy(options.runtime);
    policy.installed = installed_runtimes(&places.claude_bin, &places.codex_bin, std::env::var_os("PATH").as_deref());
    policy.max_cost_cents = options.budget_cents;
    policy.baseline = options.sandbox.baseline;
    policy.review_access = options.sandbox.reviews;
    policy.cost = options.sandbox.cost.switches();
    policy.later_reviews = options.sandbox.later_reviews;
    if let Some(rounds) = options.sandbox.review_rounds {
        policy.review_rounds = rounds;
    }
    policy
}

/// The worker's configuration: the programs to run, the folders skills are looked for in,
/// and the price table, if there is one. A price file that cannot be read or is malformed is
/// a `Fault::invalid` naming the problem, which the commands turn into a usage error.
pub(crate) fn worker_config(places: &Places) -> Outcome<WorkerConfig> {
    worker_config_with(places, &Room::from_env())
}

/// [`worker_config`] for the room `room` instead of the one this process's environment names (a test says its own).
pub(crate) fn worker_config_with(places: &Places, room: &Room) -> Outcome<WorkerConfig> {
    let mut config = WorkerConfig {
        claude_program: places.claude_bin.clone(),
        codex_program: places.codex_bin.clone(),
        user_skills_dirs: places.skills_dirs.clone(),
        // The room's folder, as an absolute path, which a confined worker is granted so that its own `nk room run` can take its
        // turn: its `slots` and `tickets`, for writing, and nothing else of it.
        room_dir: absolute_room_dir(room),
        ..WorkerConfig::default()
    };
    // The two folders a worker's `nk room run` writes are made here, so that the sandbox can name them; and only in a folder that
    // is granted at all (not a home folder, not the engine's own folder: see `WorkerConfig::granted_room`).
    if let Some(dir) = config.granted_room() {
        for name in ["slots", "tickets"] {
            let _ = std::fs::create_dir_all(dir.join(name));
        }
    }
    if let Some(prices) = &places.prices_file {
        config.load_prices(prices)?;
    }
    Ok(config)
}

/// The room's folder as an absolute path with its links followed, or `None` when there is none to name: it cannot be found, or it
/// is not there yet (the room makes it at its first use; a worker is granted it from the run after). A relative `NK_ROOM_DIR` is
/// made absolute against this process's working folder and not left for a worker, which would read it against its own
/// workspace and make a private room inside the repository (that `record` would commit).
pub(crate) fn absolute_room_dir(room: &Room) -> Option<PathBuf> {
    let dir = room.dir().ok()?;
    let dir = if dir.is_absolute() { dir.to_path_buf() } else { std::env::current_dir().ok()?.join(dir) };
    dir.canonicalize().ok().filter(|real| real.is_absolute() && real.is_dir())
}

/// [`worker_config`] with the sandbox settings applied. `home` and `cwd` are what `~` and a
/// relative folder mean. The second part is warnings for the person (a `--readable` path that
/// was not on the list). The runs and worktrees folders are told to the config as well, so a
/// folder the person moved is walled like the default one: the hidden list hides other runs'
/// workspaces and the whole runs folder. This is the one way every worker is configured: a
/// mission's workers, the planner, triage and the answer worker of `nk serve`, and `nk plan` and
/// `nk adopt`, so each of them has its hidden list made again for the attempt.
pub(crate) fn sandboxed_worker_config(
    places: &Places,
    sandbox: &SandboxSettings,
    home: Option<&Path>,
    cwd: Option<&Path>,
) -> Outcome<(WorkerConfig, Vec<String>)> {
    let mut config = worker_config(places)?;
    let notes = apply(sandbox, &mut config, home, cwd);
    config.runs_dir = Some(places.runs_dir.clone());
    config.worktrees_dir = Some(places.worktrees_dir.clone());
    Ok((config, notes))
}

/// The checker for a run's acceptance checks: it starts each check with the same filtered
/// environment a worker gets, and lets through the same `pass_env` names the worker's
/// configuration holds (a check has no runtime, so none of a runtime's own keys).
///
/// With a `room`, every check waits for room on this Mac before its command starts; with
/// `None` it waits for nothing, as before.
pub(crate) fn process_checker(pass_env: &[String], room: Option<Room>) -> ProcessChecker {
    let checker = ProcessChecker::new().with_pass_env(pass_env.to_vec());
    match room {
        Some(room) => checker.with_room(room),
        None => checker,
    }
}

/// The wall a mission's checks run behind: for the folder a check runs in, the paths `config`'s workers cannot read there
/// (`WorkerConfig::hidden_for`, made again at each check, so a file that appeared since is on it and the check's own workspace is not).
///
/// The wall also forbids a check to WRITE the few places that run code later outside every wall (fix round 1, review W4: shell
/// start-up files, `~/Library/LaunchAgents`, `~/.alluka/bin`, the Claude settings and hooks, git's config, `~/.ssh`), under the home
/// folder the worker's list is made from, or `$HOME`.
pub(crate) fn check_read_wall(config: &WorkerConfig) -> nk_check::ReadWall {
    let home = config.hidden_home.clone().or_else(|| std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from));
    let config = config.clone();
    let wall = nk_check::ReadWall::new(move |workdir| config.hidden_for(Some(workdir)));
    match home {
        Some(home) => wall.deny_writes(nk_check::write_denials(&home)),
        None => wall,
    }
}

/// The checker for the checks an eval case carries (fix round 1, review N1): they run the trial's worker-written code like a
/// mission's checks do, so with the sandbox on they are behind the same wall (`check_read_wall`) as a mission's; with it off they are not.
pub(crate) fn eval_checker(places: &Places, sandbox: &SandboxSettings, room: Option<Room>) -> Outcome<ProcessChecker> {
    let checker = process_checker(&sandbox.pass_env, room);
    if !sandbox.on {
        return Ok(checker);
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    let (config, _) = sandboxed_worker_config(places, sandbox, home.as_deref(), cwd.as_deref())?;
    Ok(checker.with_read_wall(check_read_wall(&config)))
}

/// `room` as it is, except that it is never a holder's child: an inherited `NK_ROOM_HELD` does not count.
pub(crate) fn not_held(room: Room) -> Room {
    let env = room.env();
    room.with_env(nk_room::RoomEnv { held: false, ..env })
}

/// The names of the room's variables a worker is given although the rule for a worker's environment drops every `NK_` name (they
/// carry no secret): `NK_ROOM_DIR` and `NK_ROOM` (so a worker queues in the room the person chose, or runs at once when the person
/// turned the room off), and `NK_ROOM_HELD` only when the engine itself is held, so that a worker's own `nk room run` inside a
/// held run passes straight through instead of waiting on the slot its own parent holds. They reach the worker only when the
/// engine's own environment has them. A worker in the sandbox cannot reach the room's folder: its `nk room run` runs without room
/// and says so.
pub(crate) fn room_variables(room: &Room) -> Vec<String> {
    let mut names = vec![nk_room::DIR_VAR.to_string(), nk_room::OFF_VAR.to_string()];
    if room.is_held() {
        names.push(nk_room::HELD_VAR.to_string());
    }
    names
}

/// Says, once in this process, that the room is off.
pub(crate) fn say_room_is_off_once() {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Ordering::SeqCst) {
        stderr_line("nk: the room is off (NK_ROOM=off): heavy work runs at once and takes no slot");
    }
}

/// The Nanika link for a run in these options: reports to `channel` and, unless the caller
/// said `no_upload`, also sends the run's events to the Nanika server.
fn nika_config(places: &Places, channel: String, no_upload: bool) -> NikaConfig {
    let mut config = NikaConfig::new(places.nika_bin.clone(), channel);
    config.upload = !no_upload;
    config
}

/// What the Nanika link sends as a run's change: it is given the run's workspace facts and asks
/// `nk-git` for the diff from the run's base commit to its branch (the workspace while it
/// exists, else the repository). Used only while the link uploads.
pub(crate) fn patch_source(git: Arc<GitWorkspaces>) -> PatchSource {
    Arc::new(move |request: &PatchRequest| git.run_patch(&request.workspace, request.repo.as_deref()).map(patch_diff))
}

/// `nk-git`'s patch as the Nanika link wants it.
fn patch_diff(patch: RunPatch) -> PatchDiff {
    PatchDiff { diff: patch.diff, cut: patch.cut, files_left_out: patch.files_left_out }
}

/// What the marker file in a run's folder says: that the run's events went to Nanika, and where.
fn nika_marker_text(channel: &str) -> String {
    serde_json::json!({ "channel": channel, "uploaded": true }).to_string()
}

/// Leaves the marker in the folder of the log at `log_path`. A failure is a warning: the run
/// goes on, and the only loss is that `nk deliver` will not tell Nanika about the delivery.
pub(crate) fn leave_nika_marker(log_path: &Path, channel: &str) {
    let Some(dir) = log_path.parent() else { return };
    let marker = dir.join(NIKA_MARKER);
    if let Err(e) = std::fs::write(&marker, nika_marker_text(channel)) {
        stderr_line(&format!("warning: cannot write {}: {e}; `nk deliver` will not tell Nanika how this run was delivered", marker.display()));
    }
}

/// How `nika run delivered` words a delivery `nk-deliver` made, or `None` for a mode it does
/// not know.
pub(crate) fn how_delivered(mode: &str) -> Option<DeliveryHow> {
    match mode {
        "patch" => Some(DeliveryHow::Patch),
        "squash" | "merge_commit" => Some(DeliveryHow::Merge),
        "pull_request" => Some(DeliveryHow::PullRequest),
        _ => None,
    }
}

/// After a successful delivery of a run whose folder is `run_dir`: tells Nanika how it was
/// delivered with `nika run delivered`, when the run reported to Nanika (its folder holds the
/// marker `nk run` leaves). Returns a warning for the person when Nanika could not be told; a
/// failure here never fails the delivery, which has already happened. A run that did not
/// report to Nanika, or a delivery mode Nanika has no word for, says nothing. The pull request's
/// address is something a program printed, so it goes to Nanika as cleaned words (a secret in its
/// query is masked); the branch is exact.
pub(crate) fn record_in_nika(places: &Places, run_dir: &Path, done: &Delivered) -> Option<String> {
    if !has_marker(run_dir) {
        return None;
    }
    let how = how_delivered(&done.mode)?;
    // A patch goes to no branch and a merge opens no pull request, so each says only what it has.
    let target = if how == DeliveryHow::Patch { None } else { done.target.as_deref() };
    let address = if how == DeliveryHow::PullRequest { done.pull_request.as_deref().map(clean) } else { None };
    let cli = NikaCli::new(places.nika_bin.clone(), None, None, NIKA_RECORD_TIMEOUT);
    match cli.record_delivery(&done.run, how, target, address.as_ref()) {
        Ok(()) => None,
        Err(fault) => Some(format!("could not tell Nanika how {} was delivered: {}", done.run, cli.redact(&fault.message))),
    }
}

/// The Jev client from `NK_JEV_KEY_FILE`, when that is set. `Ok(None)` when it is not (a
/// `~/` start is expanded with `home`); `Err` is the plain reason the file cannot be used.
pub(crate) fn jev_from_env(env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Result<Option<Jev>, String> {
    let Some(text) = env("NK_JEV_KEY_FILE").filter(|v| !v.is_empty()) else { return Ok(None) };
    Jev::from_key_file(&crate::places::expand_tilde(&text, home)).map(Some).map_err(|fault| fault.message)
}

/// Builds the engine from the real parts.
pub(crate) fn wire(places: &Places, options: &WireOptions) -> Outcome<Wired> {
    wire_with(places, options, Extras::default())
}

/// Builds the engine, using what is in `extras` in place of the defaults. Before the engine
/// exists it prints any warning the sandbox settings earned. The one line about the sandbox
/// is printed right after the run id and log path (a sandbox that is off is always said, even
/// with `--quiet`).
pub(crate) fn wire_with(places: &Places, options: &WireOptions, extras: Extras) -> Outcome<Wired> {
    // The price file is checked first: a mistake there is a usage error and should not
    // leave folders behind.
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    // Review W5: a program that is already inside a sandbox cannot start a second one, so with the sandbox on every check would
    // fail with no word of why. Found out once, here, before anything is made, and said in one sentence.
    if options.sandbox.on {
        nk_check::require_applicable(&extras.wall_probe.clone().unwrap_or_else(nk_check::probe))?;
    }
    let (mut config, notes) = sandboxed_worker_config(places, &options.sandbox, home.as_deref(), cwd.as_deref())?;
    // The reasoning effort goes to the workers that run a mission's phases only: not to the planner, triage or the answerer.
    // `--effort` is the writers' (a work phase, a fix round); the reviewers' is `--review-effort`, set on their own worker below.
    options.sandbox.cost.apply(&mut config);
    for note in &notes {
        stderr_line(&format!("warning: {note}"));
    }
    let sandbox_text = (!options.quiet || !options.sandbox.on || !options.sandbox.cost.is_default())
        .then(|| format!("{}{}{}", sandbox_line(&config), reviews_suffix(&options.sandbox), options.sandbox.cost.line_suffix()));
    // The checks get the same names let through as the worker's configuration holds.
    let (room, from_environment) = match extras.room {
        RoomUse::FromEnvironment => (Some(Room::from_env()), true),
        RoomUse::NotHeld => (Some(not_held(Room::from_env())), true),
        RoomUse::Off => (None, false),
        RoomUse::Given(room) => (Some(room), false),
    };
    if let Some(room) = &room {
        // The off switch is said once, by every command that would have waited (`nk room run` says it itself).
        if from_environment && room.is_off() {
            say_room_is_off_once();
        }
        // A worker is given the room's variables, which the rule that keeps `NK_` names from a worker would drop.
        for name in room_variables(room) {
            if !config.pass_env.contains(&name) {
                config.pass_env.push(name);
            }
        }
    }
    let process = process_checker(&config.pass_env, room);
    // With the sandbox on, a mission's checks cannot read what the workers cannot (`nk --no-sandbox` takes both away).
    let process = if options.sandbox.on { process.with_read_wall(check_read_wall(&config)) } else { process };
    // With a remote.json some checks go to another machine; a file that is wrong is refused here, by name, before anything is made.
    let (checker, remote_repos) = crate::remote::checker_from_env(process)?;
    // The reviewers have a worker of their own, so that `--effort` (the writers') never reaches them: they are started with
    // `--review-effort`, or the program's default.
    let reviewers = ProcessWorker::new(options.sandbox.cost.for_reviewers(&config));
    let worker = ProcessWorker::new(config);
    for dir in [&places.runs_dir, &places.worktrees_dir] {
        std::fs::create_dir_all(dir).map_err(|e| Fault::io(format!("cannot create {}: {e}", dir.display())))?;
    }
    let slot: SinkSlot = extras.slot.unwrap_or_default();
    let git = Arc::new(GitWorkspaces::new(places.worktrees_dir.clone()));
    let held = Arc::new(AtomicBool::new(false));
    let workspaces = NotingWorkspaces { inner: git.clone(), slot: slot.clone(), reported: Mutex::new(0), held: held.clone() };

    let nika = if options.ask == AskMode::Nika || options.nika_channel.is_some() {
        let channel = options.nika_channel.clone().unwrap_or_else(|| DEFAULT_NIKA_CHANNEL.to_string());
        let config = nika_config(places, channel, extras.no_upload).with_patch_source(patch_source(git.clone()));
        Some(Arc::new(NikaLink::new(config)?))
    } else {
        None
    };
    let gate: Option<Arc<dyn HumanGate>> = match (extras.gate, options.ask) {
        (Some(given), _) => Some(given),
        (None, AskMode::Terminal) => Some(Arc::new(TerminalGate::new(std::env::var("USER").unwrap_or_else(|_| "terminal".to_string())))),
        (None, AskMode::Nika) => nika.clone().map(|c| c as Arc<dyn HumanGate>),
        (None, AskMode::None) => None,
    };
    let nika_reporter: Option<Arc<dyn Reporter>> =
        options.nika_channel.as_ref().and(nika.clone().map(|c| c as Arc<dyn Reporter>));
    // The link that hears the run's events is the one that must also be told what the log of a
    // resumed run already holds.
    let history_link: Option<Arc<NikaLink>> = options.nika_channel.as_ref().and(nika.clone());
    // A run whose events go to the Nanika server leaves a marker in its folder.
    let uploads_to: Option<String> = options
        .nika_channel
        .clone()
        .filter(|_| nika_reporter.is_some() && !extras.no_upload)
        .or_else(|| extras.marker.clone().filter(|_| !extras.no_upload));

    let reporters: MakeReporters = {
        let (quiet, verbose) = (options.quiet, options.verbose);
        let more = extras.reporters;
        Arc::new(move |history: &[Event]| {
            let mut made: Vec<Arc<dyn Reporter>> = vec![Arc::new(ProgressPrinter::after(history, verbose, quiet))];
            // A resumed run: the link first learns what the log holds (the workspace's base
            // commit, the place), so the place it sends to Nanika is whole.
            if !history.is_empty()
                && let Some(link) = &history_link
            {
                link.catch_up(history);
            }
            made.extend(nika_reporter.clone());
            made.extend(more.iter().cloned());
            made
        })
    };

    let runs_dir = places.runs_dir.clone();
    let sink_slot = slot.clone();
    let sink_reporters = reporters.clone();
    let sink_line = sandbox_text.clone();
    let (stop, sink_held) = (extras.stop.clone(), held.clone());
    let sinks = Box::new(move |run: &RunId| {
        let log = RunLog::create(&runs_dir, run)?;
        for reporter in sink_reporters(&[]) {
            log.add_reporter(reporter);
        }
        let path = log.path().to_path_buf();
        if let Some(channel) = &uploads_to {
            leave_nika_marker(&path, channel);
        }
        stderr_line(&format!("run: {run}"));
        stderr_line(&format!("log: {}", path.display()));
        if let Some(line) = &sink_line {
            stderr_line(line);
        }
        let mut sink: Arc<dyn EventSink> = Arc::new(log);
        if let Some(stop) = &stop {
            sink = Arc::new(GentleSink { inner: sink, stop: stop.clone(), held: sink_held.clone(), run: run.clone() });
        }
        // Only when the slot is empty: a slot that holds another run's sink is left alone.
        fill_slot_for_run(&sink_slot, &sink);
        Ok((sink, path))
    });

    let personas_dir = places.personas_dir.clone();
    let policy = engine_policy(options, places);
    let defaults = (policy.default_runtime, policy.default_tier);
    // Where the run is: what the caller said, and this computer unless the caller named one.
    // The engine writes it into the run's log, with where the run starts and lands.
    let hint = place_hint(extras.place, this_computer());
    let engine = Arc::new(
        Engine::new(EngineParts {
            worker: Arc::new(worker),
            workspaces: crate::remote::noting(Arc::new(workspaces), remote_repos),
            checker,
            gate,
            sinks,
            policy,
            personas: Box::new(move |name| read_persona(&personas_dir, name)),
        })
        .with_review_worker(Arc::new(reviewers))
        .with_place(hint),
    );
    // Jev, if there is a key for it: given by the caller, else from NK_JEV_KEY_FILE. A key
    // file that cannot be used turns it off with a warning; the run goes on with the plan's tiers.
    let jev = match extras.jev {
        Some(jev) => Some(jev),
        None => match jev_from_env(&|name| std::env::var(name).ok(), home.as_deref()) {
            Ok(found) => found.map(Arc::new),
            Err(why) => {
                stderr_line(&format!("warning: Jev is off: {why}"));
                None
            }
        },
    };
    let runner: Arc<dyn MissionRunner> = match jev {
        Some(jev) => Arc::new(RoutedRunner { inner: engine.clone(), jev, runs_dir: places.runs_dir.clone(), defaults }),
        None => engine.clone(),
    };
    let runner: Arc<dyn MissionRunner> = Arc::new(SlotEmptied { inner: runner, slot: slot.clone() });
    Ok(Wired { engine, runner, slot, nika, reporters, sandbox_line: sandbox_text, held })
}

/// Makes Ctrl-C ask the run to stop: it records `CancelRequested` in the log of the run
/// in progress and trips `cancel`. A second Ctrl-C ends the process at once (exit 130),
/// for when a worker or check will not stop.
pub(crate) fn install_ctrl_c(slot: SinkSlot, cancel: CancelToken) {
    let presses = AtomicU32::new(0);
    let handler = move || {
        if presses.fetch_add(1, Ordering::SeqCst) > 0 {
            std::process::exit(130);
        }
        let sink = slot.lock().ok().and_then(|current| current.clone());
        if let Some(sink) = sink {
            let _ = sink.emit(None, None, EventKind::CancelRequested { by: "ctrl-c".to_string() });
        }
        cancel.cancel();
    };
    // A handler can be set once per process; a second attempt keeps the first one.
    let _ = ctrlc::set_handler(handler);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::narrate::tests::scripted_run;
    use nk_core::RunOutcome;
    use nk_engine::{Baseline, ReviewAccess};
    use nk_worker::{ClaudeWriteSandbox, CodexWriteSandbox};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn places(prices: Option<std::path::PathBuf>) -> Places {
        Places {
            runs_dir: "/r".into(),
            worktrees_dir: "/w".into(),
            personas_dir: "/p".into(),
            skills_dirs: vec!["/s1".into(), "/s2".into()],
            prices_file: prices,
            claude_bin: "claude".into(),
            codex_bin: "codex".into(),
            nika_bin: "crew".into(),
            git_bin: "git".into(),
            gh_bin: "gh".into(),
        }
    }

    /// The engine policy for these options with the places of [`places`].
    fn engine_policy(options: &WireOptions) -> Policy {
        super::engine_policy(options, &places(None))
    }

    /// An executable file named `name` in `dir`.
    fn program_in(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_configured_program_outside_path_counts_as_installed_and_one_that_is_not_there_does_not() {
        let elsewhere = tempfile::tempdir().unwrap();
        let on_path = tempfile::tempdir().unwrap();
        let codex = program_in(elsewhere.path(), "my-codex");
        let path = std::env::join_paths([on_path.path()]).unwrap();
        // Codex is configured at a path outside PATH and is there; Claude is configured at a path with nothing in it.
        let got = installed_runtimes(&elsewhere.path().join("no-claude"), &codex, Some(&path));
        assert_eq!(got, [Runtime::Codex]);
        // Another program of the configured name on PATH does not make a missing one installed.
        program_in(on_path.path(), "codex");
        program_in(on_path.path(), "claude");
        let got = installed_runtimes(&elsewhere.path().join("claude"), &elsewhere.path().join("codex"), Some(&path));
        assert!(got.is_empty(), "the configured programs are not there: {got:?}");
        // A bare name is looked for in PATH, as the worker looks.
        assert_eq!(installed_runtimes(Path::new("claude"), Path::new("codex"), Some(&path)), [Runtime::Claude, Runtime::Codex]);
        assert!(installed_runtimes(Path::new("claude"), Path::new("codex"), None).is_empty());
    }

    #[test]
    fn the_engine_policy_says_which_configured_runtimes_are_there() {
        let dir = tempfile::tempdir().unwrap();
        let mut at = places(None);
        at.claude_bin = dir.path().join("none");
        at.codex_bin = program_in(dir.path(), "my-codex");
        assert_eq!(super::engine_policy(&options(None, None), &at).installed, [Runtime::Codex]);
    }

    fn options(runtime: Option<Runtime>, budget_cents: Option<u64>) -> WireOptions {
        WireOptions { runtime, ask: AskMode::None, nika_channel: None, budget_cents, sandbox: SandboxSettings::default(), quiet: false, verbose: false }
    }

    fn sandbox(on: bool, writable: &[&str], readable: &[&str]) -> SandboxSettings {
        SandboxSettings {
            on,
            writable: writable.iter().map(PathBuf::from).collect(),
            readable: readable.iter().map(PathBuf::from).collect(),
            hide: Vec::new(),
            pass_env: Vec::new(),
            baseline: Baseline::default(),
            reviews: if on { ReviewAccess::MayRun } else { ReviewAccess::ReadOnly },
            cost: crate::cost::CostSettings::default(),
            later_reviews: nk_engine::LaterReviews::Fix,
            review_rounds: None,
        }
    }

    /// What a printer would print for every event of a run, in order.
    fn printed(printer: &ProgressPrinter, events: &[Event]) -> Vec<String> {
        events.iter().filter_map(|e| printer.handle(e)).collect()
    }

    #[test]
    fn codex_models_are_left_to_codex_and_claude_keeps_the_engine_names() {
        let p = policy_with(Some(Runtime::Codex), None);
        assert_eq!(p.default_runtime, Runtime::Codex);
        assert_eq!(p.model(Runtime::Codex, Tier::Apex), "");
        assert_eq!(p.model(Runtime::Claude, Tier::Work), Policy::default().model(Runtime::Claude, Tier::Work));
        assert_eq!(policy_with(None, None).default_runtime, Runtime::Claude);
    }

    const TIERS: [Tier; 4] = [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex];

    #[test]
    fn the_value_of_nk_codex_model_is_its_text_without_spaces_and_unset_or_empty_asks_for_nothing() {
        use std::ffi::OsStr;
        assert_eq!(codex_model_asked(None), None);
        assert_eq!(codex_model_asked(Some(OsStr::new(""))), None);
        assert_eq!(codex_model_asked(Some(OsStr::new("   "))), None);
        assert_eq!(codex_model_asked(Some(OsStr::new("gpt-6-luna"))), Some("gpt-6-luna".to_string()));
        assert_eq!(codex_model_asked(Some(OsStr::new(" gpt-6-luna \n"))), Some("gpt-6-luna".to_string()));
    }

    #[test]
    fn a_model_asked_of_codex_is_the_model_of_every_codex_tier_and_claude_is_left_alone() {
        for runtime in [None, Some(Runtime::Claude), Some(Runtime::Codex)] {
            let p = policy_with(runtime, Some("gpt-6-luna"));
            for tier in TIERS {
                assert_eq!(p.model(Runtime::Codex, tier), "gpt-6-luna", "{runtime:?} {tier:?}");
                assert_eq!(p.model(Runtime::Claude, tier), Policy::default().model(Runtime::Claude, tier), "{runtime:?} {tier:?}");
            }
            assert_eq!(p.default_runtime, runtime.unwrap_or(Runtime::Claude));
        }
    }

    #[test]
    fn with_no_model_asked_the_table_is_today_s_and_codex_chooses() {
        let p = policy_with(None, None);
        for tier in TIERS {
            assert_eq!(p.model(Runtime::Codex, tier), "", "{tier:?}");
        }
        // What the variable gives when it is empty is "nothing asked".
        assert_eq!(codex_model_asked(Some(std::ffi::OsStr::new(""))), None);
    }

    #[test]
    fn a_name_the_table_refuses_changes_nothing_and_is_the_tables_own_sentence() {
        let mut p = policy_with(None, None);
        let fault = apply_codex_model(&mut p, Some("Fable-5")).expect_err("a fable name is refused");
        assert!(fault.message.contains("fable"), "{}", fault.message);
        for tier in TIERS {
            assert_eq!(p.model(Runtime::Codex, tier), "", "{tier:?}");
        }
        // The policy built for such a name has the table it had without it.
        let built = policy_with(Some(Runtime::Codex), Some("gpt-fable"));
        for tier in TIERS {
            assert_eq!(built.model(Runtime::Codex, tier), "", "{tier:?}");
        }
    }

    #[test]
    fn no_policy_the_cli_makes_names_a_fable_model() {
        for runtime in [None, Some(Runtime::Claude), Some(Runtime::Codex)] {
            let p = policy(runtime);
            for tier in [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex] {
                for run_on in [Runtime::Claude, Runtime::Codex] {
                    assert!(!p.model(run_on, tier).to_lowercase().contains("fable"), "{runtime:?} {run_on:?} {tier:?}");
                }
            }
        }
    }

    #[test]
    fn the_budget_is_set_on_the_engine_policy_and_absent_means_no_limit() {
        assert_eq!(engine_policy(&options(None, Some(250))).max_cost_cents, Some(250));
        assert_eq!(engine_policy(&options(None, None)).max_cost_cents, None);
        let with_runtime = engine_policy(&options(Some(Runtime::Codex), Some(1)));
        assert_eq!((with_runtime.default_runtime, with_runtime.max_cost_cents), (Runtime::Codex, Some(1)));
    }

    #[test]
    fn the_baseline_setting_reaches_the_engine_policy_and_defaults_to_record() {
        assert_eq!(engine_policy(&options(None, None)).baseline, Baseline::Record);
        for baseline in [Baseline::Off, Baseline::Record, Baseline::Require] {
            let mut with = options(None, None);
            with.sandbox.baseline = baseline;
            assert_eq!(engine_policy(&with).baseline, baseline);
        }
    }

    #[test]
    fn the_reviews_setting_reaches_the_engine_policy_and_a_default_run_lets_reviewers_run_things() {
        assert_eq!(engine_policy(&options(None, None)).review_access, ReviewAccess::MayRun);
        for reviews in [ReviewAccess::ReadOnly, ReviewAccess::MayRun] {
            let mut with = options(None, None);
            with.sandbox.reviews = reviews;
            assert_eq!(engine_policy(&with).review_access, reviews);
        }
        let mut off = options(None, None);
        off.sandbox = sandbox(false, &[], &[]);
        assert_eq!(engine_policy(&off).review_access, ReviewAccess::ReadOnly, "with the sandbox off the reviewer stays read-only");
    }

    #[test]
    fn the_nika_link_uploads_unless_no_upload_was_asked_for() {
        let places = places(None);
        assert!(nika_config(&places, "#runs".into(), false).upload);
        assert!(!nika_config(&places, "#runs".into(), true).upload);
        assert!(!Extras::default().no_upload, "a run that reports to Nanika uploads by default");
    }

    #[test]
    fn the_skills_folders_reach_the_worker_in_order() {
        let config = worker_config(&places(None)).unwrap();
        assert_eq!(config.user_skills_dirs, [std::path::PathBuf::from("/s1"), std::path::PathBuf::from("/s2")]);
    }

    #[test]
    fn the_sandbox_is_on_by_default_and_the_settings_reach_the_worker_config() {
        let places = places(None);
        let (config, notes) = sandboxed_worker_config(&places, &SandboxSettings::default(), None, None).unwrap();
        assert!(notes.is_empty());
        assert_eq!((config.claude_write_sandbox, config.codex_write_sandbox), (ClaudeWriteSandbox::Confined, CodexWriteSandbox::Profile));
        let (config, _) = sandboxed_worker_config(&places, &sandbox(true, &["~/build", "cache"], &[]), Some(Path::new("/h")), Some(Path::new("/w"))).unwrap();
        assert_eq!(config.writable_dirs, [PathBuf::from("/h/build"), PathBuf::from("/w/cache")]);
        assert_eq!(config.user_skills_dirs.len(), 2, "the rest of the configuration is as before");
        let (config, _) = sandboxed_worker_config(&places, &sandbox(false, &[], &[]), None, None).unwrap();
        assert_eq!((config.claude_write_sandbox, config.codex_write_sandbox), (ClaudeWriteSandbox::Off, CodexWriteSandbox::Off));
        assert!(sandbox_line(&config).starts_with("sandbox: OFF"));
    }

    #[test]
    fn the_runs_and_worktrees_folders_reach_the_worker_config_so_a_moved_folder_is_walled_too() {
        let mut moved = places(None);
        moved.runs_dir = "/elsewhere/runs".into();
        moved.worktrees_dir = "/elsewhere/worktrees".into();
        for on in [true, false] {
            let (config, _) = sandboxed_worker_config(&moved, &sandbox(on, &[], &[]), None, None).unwrap();
            assert_eq!(config.runs_dir, Some(PathBuf::from("/elsewhere/runs")), "sandbox on: {on}");
            assert_eq!(config.worktrees_dir, Some(PathBuf::from("/elsewhere/worktrees")), "sandbox on: {on}");
        }
        assert_eq!((worker_config(&moved).unwrap().runs_dir, worker_config(&moved).unwrap().worktrees_dir), (None, None), "the bare config leaves them to the sandbox wiring");
    }

    #[test]
    fn hidden_paths_reach_the_worker_config_whole_and_the_hidden_list_made_for_an_attempt_holds_them() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path().canonicalize().unwrap();
        std::fs::create_dir_all(h.join("elsewhere")).unwrap();
        std::fs::write(h.join("elsewhere/serve.json"), "{}").unwrap();
        let mut with = sandbox(true, &[], &[]);
        with.hide = vec![PathBuf::from("~/elsewhere/serve.json"), PathBuf::from("rel/token")];
        let (config, _) = sandboxed_worker_config(&places(None), &with, Some(&h), Some(Path::new("/w"))).unwrap();
        assert!(config.unreadable_paths.contains(&h.join("elsewhere/serve.json")), "{:?}", config.unreadable_paths);
        assert!(config.unreadable_paths.contains(&PathBuf::from("/w/rel/token")), "made whole against the folder nk was started in");
        let list = config.hidden_for(Some(&h.join("some-workspace"))).unwrap();
        assert!(list.contains(&h.join("elsewhere/serve.json")) && list.contains(&PathBuf::from("/w/rel/token")), "{list:?}");
    }

    #[test]
    fn pass_env_names_reach_the_worker_config_and_the_checker_alike() {
        let mut with = sandbox(true, &[], &[]);
        with.pass_env = vec!["DEPLOY_TOKEN".to_string()];
        let (config, _) = sandboxed_worker_config(&places(None), &with, None, None).unwrap();
        assert_eq!(config.pass_env, ["DEPLOY_TOKEN"]);
        let parent = || {
            vec![
                (std::ffi::OsString::from("DEPLOY_TOKEN"), std::ffi::OsString::from("t")),
                (std::ffi::OsString::from("OTHER_TOKEN"), std::ffi::OsString::from("u")),
                (std::ffi::OsString::from("PLAIN_NAME"), std::ffi::OsString::from("v")),
            ]
        };
        let names = |checker: &ProcessChecker| -> Vec<String> { checker.environment().into_iter().filter_map(|(name, _)| name.into_string().ok()).collect() };
        let checker = process_checker(&config.pass_env, None).with_parent_environment(parent());
        assert_eq!(names(&checker), ["DEPLOY_TOKEN", "PLAIN_NAME"], "the same name the worker was given is let through, the other sensitive one is not");
        let without = process_checker(&[], None).with_parent_environment(parent());
        assert_eq!(names(&without), ["PLAIN_NAME"], "with no names given, every sensitive variable is dropped from a check too");
    }

    #[test]
    fn a_readable_path_that_hides_nothing_comes_back_as_a_warning() {
        let (_, notes) = sandboxed_worker_config(&places(None), &sandbox(true, &[], &["/definitely/not/hidden"]), None, None).unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("/definitely/not/hidden is not on the list"), "{notes:?}");
    }

    #[test]
    fn quiet_keeps_only_the_final_line() {
        assert!(shown_when_quiet(&EventKind::RunFinished { outcome: RunOutcome::Accepted }));
        assert!(!shown_when_quiet(&EventKind::PhaseStarted { kind: nk_core::PhaseKind::Work }));
        assert!(!shown_when_quiet(&EventKind::Note { level: Level::Error, message: "x".into() }));
    }

    #[test]
    fn a_quiet_printer_still_sums_the_whole_run_for_its_final_line() {
        // The bug: events hidden by --quiet never reached the narrator, so the final line
        // said "in 0ms, 0 attempts, $0.0000" for a run of two attempts and $0.75.
        let events = scripted_run();
        let quiet = ProgressPrinter::after(&[], false, true);
        assert_eq!(printed(&quiet, &events), ["[+1m05s] run finished: accepted in 1m05s, 2 attempts, $0.7500"]);
    }

    #[test]
    fn a_quiet_printer_prints_exactly_the_final_line_a_loud_one_does() {
        let events = scripted_run();
        let loud = printed(&ProgressPrinter::after(&[], false, false), &events);
        let quiet = printed(&ProgressPrinter::after(&[], false, true), &events);
        assert_eq!(quiet.len(), 1);
        assert_eq!(Some(&quiet[0]), loud.last());
        assert!(loud.len() > 1);
    }

    #[test]
    fn a_price_file_is_loaded_into_the_worker_config() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("prices.json");
        std::fs::write(&file, r#"{"claude-sonnet-5-5": {"input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75}}"#).unwrap();
        let config = worker_config(&places(Some(file))).unwrap();
        let price = config.price_for("claude-sonnet-5-5").unwrap();
        assert_eq!((price.input, price.output), (3.0, 15.0));
        assert!(worker_config(&places(None)).unwrap().prices.is_empty(), "no file means no prices, never a guess");
    }

    #[test]
    fn a_bad_or_missing_price_file_is_an_invalid_fault_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, r#"{"m": {"input": 1.0}}"#).unwrap();
        let fault = worker_config(&places(Some(bad.clone()))).unwrap_err();
        assert_eq!(fault.kind, nk_core::FaultKind::Invalid);
        assert!(fault.message.contains("bad.json"), "{fault}");
        let missing = worker_config(&places(Some(dir.path().join("none.json")))).unwrap_err();
        assert_eq!(missing.kind, nk_core::FaultKind::Invalid);
    }

    #[test]
    fn a_printer_primed_with_history_carries_on_its_times_and_totals() {
        let events = scripted_run();
        let printer = ProgressPrinter::after(&events[..13], false, false);
        assert_eq!(printer.handle(&events[13]).as_deref(), Some("[+1m05s] run finished: accepted in 1m05s, 2 attempts, $0.7500"));
    }

    #[test]
    fn a_quiet_printer_primed_with_history_also_carries_on() {
        let events = scripted_run();
        let printer = ProgressPrinter::after(&events[..13], false, true);
        assert_eq!(printer.handle(&events[13]).as_deref(), Some("[+1m05s] run finished: accepted in 1m05s, 2 attempts, $0.7500"));
    }

    // ------------------------------------------------------------ a gentle stop

    /// A sink that keeps what it is given, standing in for the run log.
    #[derive(Default)]
    struct Kept(Mutex<Vec<EventKind>>);

    impl EventSink for Kept {
        fn emit(&self, phase: Option<&nk_core::PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
            self.0.lock().unwrap().push(kind.clone());
            Ok(Event { seq: 1, at_ms: 1, run: "run_1".into(), phase: phase.cloned(), attempt, kind })
        }
    }

    fn gentle(stop: &CancelToken) -> (GentleSink, Arc<Kept>) {
        let kept = Arc::new(Kept::default());
        (GentleSink { inner: kept.clone(), stop: stop.clone(), held: Arc::default(), run: "run_1".into() }, kept)
    }

    #[test]
    fn a_cancelled_end_is_left_out_of_the_log_once_the_stop_has_tripped_so_the_run_can_be_resumed() {
        let stop = CancelToken::new();
        let (sink, kept) = gentle(&stop);
        sink.emit(None, None, EventKind::RunFinished { outcome: nk_core::RunOutcome::Cancelled }).unwrap();
        assert_eq!(kept.0.lock().unwrap().len(), 1, "before the stop, a cancelled end is an ordinary event");
        assert!(!sink.held.load(Ordering::SeqCst));

        stop.cancel();
        let handed_back = sink.emit(Some(&"build".into()), None, EventKind::RunFinished { outcome: nk_core::RunOutcome::Cancelled }).unwrap();
        assert_eq!((handed_back.seq, handed_back.run.as_str(), handed_back.phase), (0, "run_1", Some("build".into())), "the engine is handed an event that was never written");
        assert_eq!(kept.0.lock().unwrap().len(), 1, "nothing was written");
        assert!(sink.held.load(Ordering::SeqCst), "the workspace is to be kept");
    }

    #[test]
    fn after_the_stop_every_other_event_still_goes_into_the_log_and_so_does_an_accepted_end() {
        let stop = CancelToken::new();
        stop.cancel();
        let (sink, kept) = gentle(&stop);
        sink.emit(None, None, EventKind::Note { level: Level::Info, message: "x".into() }).unwrap();
        sink.emit(None, None, EventKind::RunFinished { outcome: nk_core::RunOutcome::Accepted }).unwrap();
        sink.emit(Some(&"p".into()), None, EventKind::PhaseFinished { outcome: nk_core::PhaseOutcome::Failed { why: nk_core::FailReason::Cancelled } }).unwrap();
        assert_eq!(kept.0.lock().unwrap().len(), 3);
        assert!(!sink.held.load(Ordering::SeqCst), "a run that really finished is not held");
    }

    #[test]
    fn a_held_workspace_is_not_released_and_a_free_one_is() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let inner = Arc::new(GitWorkspaces::new(tmp.path().join("wt")));
        let held = Arc::new(AtomicBool::new(false));
        let workspaces = NotingWorkspaces { inner: inner.clone(), slot: SinkSlot::default(), reported: Mutex::new(0), held: held.clone() };
        let spec = MissionSpec { title: "t".into(), repo: Some(repo), base: None, allow_unchecked: true, phases: vec![] };
        let workspace = workspaces.prepare(&RunId::new(1_700_000_000_000, 5), &spec).unwrap();
        held.store(true, Ordering::SeqCst);
        workspaces.release(&workspace, false).unwrap();
        assert!(workspace.path.is_dir(), "a run left resumable keeps its folder");
        held.store(false, Ordering::SeqCst);
        workspaces.release(&workspace, false).unwrap();
        assert!(!workspace.path.exists());
    }

    // ------------------------------------------------------------ where the run is

    #[test]
    fn the_wrapped_workspaces_say_where_the_run_starts_and_lands_as_the_git_ones_chose() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "lead/trunk"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let workspaces = NotingWorkspaces {
            inner: Arc::new(GitWorkspaces::new(tmp.path().join("wt"))),
            slot: SinkSlot::default(),
            reported: Mutex::new(0),
            held: Arc::default(),
        };
        let spec = MissionSpec { title: "t".into(), repo: Some(repo), base: None, allow_unchecked: true, phases: vec![] };
        let workspace = workspaces.prepare(&RunId::new(1_700_000_000_000, 9), &spec).unwrap();
        assert_eq!(
            workspaces.place(&workspace, &spec).unwrap(),
            WorkspacePlace { base_ref: Some("lead/trunk".into()), target: Some("lead/trunk".into()), target_commit: Some(head) }
        );
    }

    fn named(name: &str) -> Named {
        Named { id: None, name: name.into() }
    }

    #[test]
    fn a_computer_the_caller_named_is_kept_and_otherwise_this_computer_is_used() {
        let nika = Named { id: Some("mch_1".into()), name: "Nanika's name".into() };
        let given = PlaceHint { repository: Some(named("crew")), machine: Some(nika.clone()) };
        assert_eq!(place_hint(given, Some(named("This Mac"))), PlaceHint { repository: Some(named("crew")), machine: Some(nika) });
        assert_eq!(place_hint(PlaceHint::default(), Some(named("This Mac"))), PlaceHint { repository: None, machine: Some(named("This Mac")) });
    }

    #[test]
    fn a_computer_whose_name_cannot_be_read_is_left_out_and_nothing_fails() {
        assert_eq!(place_hint(PlaceHint::default(), crate::machine::named_by(&|| None)), PlaceHint::default());
    }

    // ------------------------------------------------------------ the change, in Nanika

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn the_patch_source_gives_the_runs_change_from_its_workspace_and_then_from_the_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let workspaces = Arc::new(GitWorkspaces::new(tmp.path().join("wt")));
        let spec = MissionSpec { title: "t".into(), repo: Some(repo.clone()), base: None, allow_unchecked: true, phases: vec![] };
        let workspace = workspaces.prepare(&RunId::new(1_700_000_000_000, 1), &spec).unwrap();
        std::fs::write(workspace.path.join("a.txt"), "one\ntwo\n").unwrap();
        workspaces.record(&workspace, "work").unwrap().unwrap();

        let source = patch_source(workspaces.clone());
        let request = PatchRequest { run: RunId::new(1_700_000_000_000, 1), repo: Some(repo.clone()), workspace: workspace.clone() };
        let while_it_exists = source(&request).unwrap();
        let text = String::from_utf8_lossy(&while_it_exists.diff).to_string();
        assert!(text.starts_with("diff --git a/a.txt b/a.txt") && text.contains("+two"), "{text}");
        assert!(!while_it_exists.cut && while_it_exists.files_left_out == 0);

        workspaces.release(&workspace, false).unwrap();
        assert_eq!(source(&request).unwrap(), while_it_exists, "after the workspace is gone the repository's branch gives the same diff");
    }

    #[test]
    fn nk_gits_patch_becomes_the_links_patch_field_for_field() {
        let patch = RunPatch { diff: b"diff --git a/x b/x\n".to_vec(), cut: true, files_left_out: 3 };
        assert_eq!(patch_diff(patch), PatchDiff { diff: b"diff --git a/x b/x\n".to_vec(), cut: true, files_left_out: 3 });
    }

    #[test]
    fn the_marker_is_left_beside_the_log_and_says_where_the_events_went() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("run_a/events.jsonl");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        leave_nika_marker(&log, "#runs");
        let text = std::fs::read_to_string(dir.path().join("run_a").join(NIKA_MARKER)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!((value["channel"].as_str(), value["uploaded"].as_bool()), (Some("#runs"), Some(true)));
    }

    #[test]
    fn each_way_of_delivering_has_its_word_for_nika_and_an_unknown_mode_has_none() {
        assert_eq!(how_delivered("patch"), Some(DeliveryHow::Patch));
        assert_eq!(how_delivered("squash"), Some(DeliveryHow::Merge));
        assert_eq!(how_delivered("merge_commit"), Some(DeliveryHow::Merge));
        assert_eq!(how_delivered("pull_request"), Some(DeliveryHow::PullRequest));
        assert_eq!(how_delivered("carrier_pigeon"), None);
    }

    fn delivered(mode: &str) -> Delivered {
        Delivered {
            run: RunId("run_a".to_string()),
            mode: mode.to_string(),
            at_ms: 0,
            branch: "nk/run_a".to_string(),
            target: Some("main".to_string()),
            commit: None,
            pull_request: Some("https://example.test/pr/7".to_string()),
            pushed_as: None,
            remote: None,
            patch: None,
        }
    }

    /// A fake `nika` that records its arguments in `calls.log` beside it and exits with the
    /// status in the file `exit`, when there is one.
    fn fake_nika(dir: &Path) -> PathBuf {
        let script = dir.join("crew");
        std::fs::write(
            &script,
            "#!/bin/sh\ndir=\"$(dirname \"$0\")\"\nprintf '%s\\n' \"$*\" >> \"$dir/calls.log\"\nif [ -f \"$dir/exit\" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi\necho '{}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn calls(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default().lines().map(str::to_string).collect()
    }

    #[test]
    fn the_marker_is_nika_json_and_a_run_that_left_the_old_crew_json_is_still_known() {
        assert_eq!(NIKA_MARKER, "nika.json");
        let tmp = tempfile::tempdir().unwrap();
        assert!(!has_marker(tmp.path()));
        std::fs::write(tmp.path().join("crew.json"), "{}").unwrap();
        assert!(has_marker(tmp.path()), "a run made before the rename left crew.json");
        let new = tempfile::tempdir().unwrap();
        std::fs::write(new.path().join("nika.json"), "{}").unwrap();
        assert!(has_marker(new.path()));
    }

    #[test]
    fn a_delivery_of_a_run_that_only_has_the_old_crew_json_is_recorded_too() {
        let tmp = tempfile::tempdir().unwrap();
        let mut places = places(None);
        places.nika_bin = fake_nika(tmp.path());
        let run_dir = tmp.path().join("run_a");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("crew.json"), "{}").unwrap();
        assert_eq!(record_in_nika(&places, &run_dir, &delivered("patch")), None);
        assert_eq!(calls(tmp.path()).len(), 1, "the delivery was told: {:?}", calls(tmp.path()));
    }

    #[test]
    fn a_delivery_of_a_run_that_reported_to_nika_is_recorded_for_each_way_of_delivering() {
        let tmp = tempfile::tempdir().unwrap();
        let mut places = places(None);
        places.nika_bin = fake_nika(tmp.path());
        let run_dir = tmp.path().join("run_a");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join(NIKA_MARKER), "{}").unwrap();

        for mode in ["patch", "squash", "merge_commit", "pull_request"] {
            assert_eq!(record_in_nika(&places, &run_dir, &delivered(mode)), None, "{mode}");
        }
        assert_eq!(
            calls(tmp.path()),
            [
                "run delivered run_a --how patch",
                "run delivered run_a --how merge --target main",
                "run delivered run_a --how merge --target main",
                "run delivered run_a --how pull_request --target main --address https://example.test/pr/7",
            ]
        );
    }

    #[test]
    fn the_address_of_a_pull_request_goes_to_nika_with_a_secret_in_its_query_masked() {
        let tmp = tempfile::tempdir().unwrap();
        let mut places = places(None);
        places.nika_bin = fake_nika(tmp.path());
        let run_dir = tmp.path().join("run_a");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join(NIKA_MARKER), "{}").unwrap();
        let mut done = delivered("pull_request");
        done.pull_request = Some("https://forge.example/pr/7?token=abc&page=2".to_string());
        assert_eq!(record_in_nika(&places, &run_dir, &done), None);
        assert_eq!(calls(tmp.path()), ["run delivered run_a --how pull_request --target main --address https://forge.example/pr/7?token=[redacted]&page=2"]);
    }

    #[test]
    fn a_run_that_never_reported_to_nika_or_an_unknown_mode_makes_no_nika_call() {
        let tmp = tempfile::tempdir().unwrap();
        let mut places = places(None);
        places.nika_bin = fake_nika(tmp.path());
        let bare = tmp.path().join("run_a");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(record_in_nika(&places, &bare, &delivered("patch")), None);
        std::fs::write(bare.join(NIKA_MARKER), "{}").unwrap();
        assert_eq!(record_in_nika(&places, &bare, &delivered("carrier_pigeon")), None);
        assert!(calls(tmp.path()).is_empty(), "{:?}", calls(tmp.path()));
    }

    #[test]
    fn failing_to_record_the_delivery_is_a_warning_naming_the_run_and_the_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let mut places = places(None);
        places.nika_bin = fake_nika(tmp.path());
        let run_dir = tmp.path().join("run_a");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join(NIKA_MARKER), "{}").unwrap();
        std::fs::write(tmp.path().join("exit"), "").unwrap();
        let warning = record_in_nika(&places, &run_dir, &delivered("squash")).expect("a failure is reported");
        assert!(warning.starts_with("could not tell Nanika how run_a was delivered") && warning.contains("cannot reach the server"), "{warning}");
        places.nika_bin = tmp.path().join("no-such-crew");
        assert!(record_in_nika(&places, &run_dir, &delivered("patch")).is_some(), "a missing program is a warning too");
    }

    // ----------------------------------------------------------------------- Jev

    /// What a sink was given: the phase, the attempt and the event's kind.
    type Emitted = (Option<nk_core::PhaseId>, Option<u32>, EventKind);

    /// A sink that keeps every event it is given.
    #[derive(Default)]
    struct Keeping(Mutex<Vec<Emitted>>);

    impl EventSink for Keeping {
        fn emit(&self, phase: Option<&nk_core::PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
            self.0.lock().unwrap().push((phase.cloned(), attempt, kind.clone()));
            Ok(Event { seq: 1, at_ms: 0, run: RunId::from("r"), phase: phase.cloned(), attempt, kind })
        }
    }

    #[test]
    fn the_tier_notes_reach_the_run_log_as_info_notes_when_the_workspace_is_prepared() {
        let tmp = tempfile::tempdir().unwrap();
        let sink = Arc::new(Keeping::default());
        let slot: SinkSlot = Arc::new(Mutex::new(Some(sink.clone() as Arc<dyn EventSink>)));
        let workspaces = NotingWorkspaces { inner: Arc::new(GitWorkspaces::new(tmp.path().join("wt"))), slot, reported: Mutex::new(0), held: Arc::default() };
        let spec = MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: true, phases: Vec::new() };
        crate::tiers::leave_notes(vec![("build".into(), "Starting on work: one.".to_string()), ("review".into(), "Starting on think: two.".to_string())]);
        workspaces.prepare(&RunId::from("run_x"), &spec).unwrap();
        let kept = sink.0.lock().unwrap().clone();
        let notes: Vec<_> = kept.iter().filter_map(|(p, a, k)| match k {
            EventKind::Note { level: Level::Info, message } => Some((p.as_ref().map(|p| p.to_string()), *a, message.clone())),
            _ => None,
        }).collect();
        assert_eq!(
            notes,
            [(Some("build".to_string()), None, "Starting on work: one.".to_string()), (Some("review".to_string()), None, "Starting on think: two.".to_string())]
        );
        // The notes are used up: a second run's workspace gets none of them.
        workspaces.prepare(&RunId::from("run_y"), &spec).unwrap();
        assert_eq!(sink.0.lock().unwrap().iter().filter(|(_, _, k)| matches!(k, EventKind::Note { .. })).count(), 2);
    }

    #[test]
    fn nk_jev_key_file_names_the_key_and_a_tilde_is_expanded() {
        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("gateway.key");
        std::fs::write(&key, "vck_env_test_key").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let env_with = |value: String| move |name: &str| (name == "NK_JEV_KEY_FILE").then(|| value.clone());
        assert!(matches!(jev_from_env(&|_| None, None), Ok(None)), "unset: Jev is off");
        assert!(matches!(jev_from_env(&env_with(String::new()), None), Ok(None)), "empty counts as unset");
        assert!(matches!(jev_from_env(&env_with(key.display().to_string()), None), Ok(Some(_))));
        assert!(matches!(jev_from_env(&env_with("~/gateway.key".to_string()), Some(tmp.path())), Ok(Some(_))), "~/ is the home folder");
        let why = jev_from_env(&env_with(tmp.path().join("nope").display().to_string()), None).unwrap_err();
        assert!(why.contains("does not exist"), "{why}");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let why = jev_from_env(&env_with(key.display().to_string()), None).unwrap_err();
        assert!(why.contains("chmod 600") && !why.contains("vck_env_test_key"), "{why}");
    }
}
