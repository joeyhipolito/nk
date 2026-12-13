//! `nk serve` and `nk serve check`: run `nk` as a Nanika agent that takes tasks from people.
//!
//! The loop itself lives in `nk-serve`. This module reads the settings file, checks it and
//! says what is wrong in plain words, and wires the loop to the real planner (`nk-plan`
//! through a `ProcessWorker`), to triage (`nk-triage`: a greeting is answered at once, a
//! question is answered by one read-only worker, only work is planned) and to an engine built
//! for each mission with the Nanika reporter and gate that the loop hands over. Every worker it
//! starts has the loop's own sign-in hidden from it: the settings file (which may hold a token),
//! the token file it names and its state file, wherever they are kept.

use crate::args::{AskMode, parse_budget};
use crate::commands::{EXIT_ANOTHER_LOOP, EXIT_FAILED, EXIT_OK, EXIT_USAGE};
use crate::cost::{CostFlags, parse_carry_chars};
use crate::machine::this_computer;
use crate::places::{Places, expand_tilde, persona_names};
use crate::plan::PlanSink;
use crate::sandbox::{SandboxFlags, SandboxSettings, parse_baseline, parse_later_reviews, parse_mode, parse_pass_env_name, parse_reviews};
use crate::wiring::{Extras, GentleSink, RoomUse, SinkSlot, WireOptions, leave_nika_marker, patch_source, policy, sandboxed_worker_config, stderr_line, wire_with};
use nk_core::{
    CancelToken, EventSink, Fault, FaultKind, HumanGate, MissionRunner, Outcome, PhaseId, Reporter, RunId, RunSummary, Runtime, Tier, WorkRequest, Worker,
    WorkerExit,
};
use nk_log::{RunLog, RunState, read_events};
use nk_nika::{Arg, ControlError, NikaCli};
use nk_engine::PlaceHint;
use nk_plan::{Plan, plan_mission};
use nk_git::GitWorkspaces;
use nk_jev::Jev;
use nk_serve::{AnswerRequest, DeliverSetting, HistoryFn, PlanAsk, RunPlace, ServeConfig, Size, TriageRequest, serve};
use nk_worker::{Effort, ProcessWorker, WorkerConfig};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// What `nk serve` was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServeArgs {
    /// The settings file (`--config`); `None` means `NK_SERVE_CONFIG`, then the default.
    pub config: Option<PathBuf>,
    /// `nk serve check`: read the settings and try Nanika, but do not start the loop.
    pub check: bool,
    /// `--sandbox`, `--writable`, `--readable`, `--hide`, `--pass-env`, `--baseline`, `--reviews`:
    /// these win over the same keys of the settings file (the `--pass-env` names and the
    /// `--hide` paths are added to the file's).
    pub sandbox: SandboxFlags,
    /// `--runs-at-once N`, as it was written: it wins over `NK_RUNS_AT_ONCE` and over the settings file's `"runs_at_once"`.
    pub runs_at_once: Option<String>,
}

/// How long `nika members` may take in `nk serve check`.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one question may take to answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(300);

/// How many hours a delivery question may stay unanswered unless the settings say.
const DEFAULT_DELIVER_WAIT_HOURS: u64 = 72;

/// How many seconds pass between the loop's looks at Nanika for a stop of the run it is working on,
/// unless the settings say. Zero in the settings turns the look off.
const DEFAULT_CONTROL_POLL_SECONDS: u64 = 3;

/// How often the agent's screen on the Nanika server is brought up to date while a task is worked on.
const SCREEN_INTERVAL: Duration = Duration::from_secs(2);

/// How long the loop may take to stop after the first signal before the program exits anyway.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// How long `nika channels` may take when the answerer looks up the channel's name.
const CHANNEL_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// What the marker beside a served run's log calls its channel (only its presence is read).
const SERVE_MARKER_CHANNEL: &str = "nk serve";

/// The one exception to "a path in `hide` is hidden from every worker", said wherever `hide` is
/// explained (`nk serve check`, `nk doctor`): a worker must always be able to reach its own work.
pub(crate) const HIDE_EXCEPTION: &str = "a path that is the worker's own workspace, or above it, is opened for that worker";

/// The settings file as written. Unknown keys are refused, so a typo is not silently ignored.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    /// The program that talks to the Nanika app. Wins over the old `crew_program` when both are there.
    nika_program: Option<String>,
    /// The old name of `nika_program`, still read for this release when the new one is absent.
    #[serde(rename = "crew_program")]
    old_program: Option<String>,
    server: Option<String>,
    agent: Option<String>,
    token: Option<String>,
    token_file: Option<String>,
    allow: Option<Vec<String>>,
    channels: Option<BTreeMap<String, String>>,
    budget: Option<f64>,
    runtime: Option<String>,
    state_file: Option<String>,
    poll_seconds: Option<u64>,
    /// How many seconds pass between the loop's looks at Nanika for a stop of the run it is working
    /// on (`nika run control`). 3 when absent; 0 turns the look off.
    control_poll_seconds: Option<u64>,
    /// `false` keeps each run's events off the Nanika server (only thread messages go out).
    upload: Option<bool>,
    /// `"ask"`, `"never"` or `"patch"`: what happens to an accepted run's change.
    deliver: Option<String>,
    /// How many hours a delivery question may stay unanswered before it is withdrawn and the
    /// change is left on its branch. 72 when absent.
    deliver_wait_hours: Option<u64>,
    /// How many plans may wait for an answer at once: a new request is planned and asked about only while
    /// fewer than this many wait. 3 when absent; at least 1.
    plans_ahead: Option<u64>,
    /// How many runs may rest on a question they asked at once (a run that asks a person gives up its place and is
    /// carried on when the question is answered). 3 when absent; 0 turns it off (a run waits in place for its answer).
    rests_ahead: Option<u64>,
    /// How many runs may be in motion at once: a number from 1 to 4, 1 when absent. Read as it was written (a number or
    /// words), so that a value that is not one is refused by name and not with a message about the file's shape.
    runs_at_once: Option<serde_json::Value>,
    /// `"on"` or `"off"`: whether each message is first sorted into chat, question or work.
    triage: Option<String>,
    /// `"on"` or `"off"`: whether writing workers are confined (see `--sandbox`).
    sandbox: Option<String>,
    /// Extra folders a confined writer may write (see `--writable`).
    writable: Option<Vec<String>>,
    /// Paths taken off the list a confined writer cannot read (see `--readable`).
    readable: Option<Vec<String>>,
    /// Paths added to the list no worker can read (see `--hide`).
    hide: Option<Vec<String>>,
    /// Environment variable names workers and checks inherit although the rules would drop
    /// them (see `--pass-env`).
    pass_env: Option<Vec<String>>,
    /// `"off"`, `"record"`, `"require"` or `"proof"` (see `--baseline`).
    baseline: Option<String>,
    /// `"read-only"` or `"run"`: whether a reviewer may run the project's tests (see `--reviews`).
    reviews: Option<String>,
    /// `"fix"` or `"full"`: how a review after a send-back is run (see `--later-reviews`).
    later_reviews: Option<String>,
    /// `"on"` or `"off"`: short prose from every worker (see `--terse`).
    terse: Option<String>,
    /// `"on"` or `"off"`: the least code that passes, for work phases (see `--lean-code`).
    lean_code: Option<String>,
    /// `"default"`, `"low"`, `"medium"` or `"high"`: the reasoning effort of a Claude worker (see `--effort`).
    effort: Option<String>,
    /// `"default"`, `"low"`, `"medium"` or `"high"`: the reasoning effort of a Claude reviewer (see `--review-effort`).
    review_effort: Option<String>,
    /// A number from 200 to 20000: how much of an earlier phase a later one reads (see `--carry-chars`).
    carry_chars: Option<serde_json::Value>,
    /// `"on"` or `"off"`: a retry goes on in the session of the attempt before it (see `--resume-retry`).
    resume_retry: Option<String>,
    /// Jev, the fast evaluator model: `{"key_file": "~/.alluka/secrets/ai-gateway.key"}`.
    jev: Option<RawJev>,
}

/// The `"jev"` block of the settings file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJev {
    key_file: Option<String>,
}

/// The settings once read and checked.
#[derive(Clone, PartialEq)]
pub(crate) struct Settings {
    /// The settings file these were read from, as it was named (it may hold the token).
    pub settings_file: PathBuf,
    /// The `nika` program from the file; `None` means `NK_NIKA_BIN` (or the old `NK_CREW_BIN`), else `nika`.
    pub nika_program: Option<PathBuf>,
    /// Which key of the file `nika_program` was read from: `"nika_program"`, or the old `"crew_program"`
    /// when that was alone. `None` when the file names no program.
    pub nika_program_key: Option<&'static str>,
    pub server: Option<String>,
    /// The agent's username, without a leading `@`.
    pub agent: String,
    pub token: Option<String>,
    /// The file the token is read from (`"token_file"`), `~` expanded; `None` when the token is
    /// in the settings file or not given.
    pub token_file: Option<PathBuf>,
    /// Where the token came from, for `nk serve check`: never the token itself.
    pub token_source: String,
    pub allow: Vec<String>,
    /// Channel name (without `#`) to repository.
    pub channel_repos: BTreeMap<String, PathBuf>,
    pub budget_cents: Option<u64>,
    pub runtime: Runtime,
    pub state_file: PathBuf,
    pub poll: Duration,
    /// How often the loop asks Nanika, while a run goes on, whether a person asked for it to be
    /// stopped. 3 seconds unless the file says; zero means the loop does not ask.
    pub control_poll: Duration,
    /// Whether each run's events are sent to the Nanika server. On unless the file says not.
    pub upload: bool,
    /// What happens to an accepted run's change: asked in the thread unless the file says not.
    pub deliver: DeliverSetting,
    /// How many hours a delivery question may stay unanswered. 72 unless the file says.
    pub deliver_wait_hours: u64,
    /// How many plans may wait for an answer at once. 3 unless the file says.
    pub plans_ahead: usize,
    /// How many runs may rest on a question they asked at once. 3 unless the file says; 0 turns it off.
    pub rests_ahead: usize,
    /// How many runs may be in motion at once: 1 unless the file says; `nk serve` puts the flag and the variable over it
    /// ([`resolve_runs_at_once`]). 1 to 4.
    pub runs_at_once: usize,
    /// Whether each message is first sorted into chat, question or work. On unless the file
    /// says `"triage": "off"`, which plans every message as work.
    pub triage: bool,
    /// The file holding the Jev gateway key, from `"jev": {"key_file": ...}`. `None` means Jev
    /// is off and everything is as it was before Jev existed.
    pub jev_key_file: Option<PathBuf>,
    /// What the file says about the sandbox, the baseline and the reviews; the command line is
    /// put over it and the environment under it.
    pub sandbox: SandboxFlags,
}

impl Settings {
    /// The loop's own sign-in, each with why it is hidden: the settings file (which may hold the
    /// token itself), the token file the settings name, and the state file. Every worker the loop
    /// starts has these on its hidden list wherever they are kept, not only where the defaults put them.
    pub(crate) fn own_files(&self) -> Vec<(PathBuf, &'static str)> {
        let mut files = vec![(self.settings_file.clone(), "the settings file of this loop (it may hold the token)")];
        if let Some(token_file) = &self.token_file {
            files.push((token_file.clone(), "the token file the settings name"));
        }
        files.push((self.state_file.clone(), "the loop's state file"));
        files
    }
}

/// `sandbox` with the loop's own files (see [`Settings::own_files`]) added to the paths hidden from
/// every worker, each once.
pub(crate) fn with_own_files(mut sandbox: SandboxSettings, settings: &Settings) -> SandboxSettings {
    for (path, _) in settings.own_files() {
        if !sandbox.hide.contains(&path) {
            sandbox.hide.push(path);
        }
    }
    sandbox
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("agent", &self.agent)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("token_source", &self.token_source)
            .finish_non_exhaustive()
    }
}

/// The settings file to use: `--config`, else `NK_SERVE_CONFIG`, else
/// `~/.alluka/engine/serve.json`. `Err` says there is no home folder to default under.
pub(crate) fn config_path(flag: Option<&Path>, env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    if let Some(path) = flag {
        return Ok(path.to_path_buf());
    }
    if let Some(value) = env("NK_SERVE_CONFIG").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(value));
    }
    match env("HOME").filter(|v| !v.is_empty()) {
        Some(home) => Ok(PathBuf::from(home).join(".alluka/engine/serve.json")),
        None => Err("HOME is not set, so there is no default settings file; give one with --config or NK_SERVE_CONFIG".to_string()),
    }
}

/// A folder that looks like a git repository: absolute, a folder, with a `.git` inside
/// (a file or a folder, so a linked worktree counts). This is the rule the loop itself uses.
fn looks_like_repo(path: &Path) -> bool {
    path.is_absolute() && path.is_dir() && path.join(".git").exists()
}

/// Reads the token from `path`. Refuses a file that people other than its owner can read.
fn read_token_file(path: &Path) -> Result<String, String> {
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| format!("the token file {shown} cannot be read: {e}"))?;
    if !meta.is_file() {
        return Err(format!("the token file {shown} is not a file"));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!("the token file {shown} can be read by other people (permissions {mode:03o}); run: chmod 600 {shown}"));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("the token file {shown} cannot be read: {e}"))?;
    let token = text.trim();
    if token.is_empty() { Err(format!("the token file {shown} is empty")) } else { Ok(token.to_string()) }
}

/// A list of paths from the settings file, `~` expanded. A blank entry is a problem.
fn read_paths(key: &str, list: Option<Vec<String>>, home: Option<&Path>, problems: &mut Vec<String>) -> Vec<PathBuf> {
    let list = list.unwrap_or_default();
    if list.iter().any(|p| p.trim().is_empty()) {
        problems.push(format!("\"{key}\" has an empty path"));
    }
    list.iter().filter(|p| !p.trim().is_empty()).map(|p| expand_tilde(p.trim(), home)).collect()
}

/// The `"pass_env"` list of the settings file: each name trimmed, none empty, none with
/// whitespace, `=` or `:` in it. A bad name is a problem (never echoed, not even in part: it might
/// be `NAME=value`); a name given twice counts once.
fn read_pass_env(list: Option<Vec<String>>, problems: &mut Vec<String>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for entry in list.unwrap_or_default() {
        match parse_pass_env_name(&entry) {
            Ok(name) if !names.contains(&name) => names.push(name),
            Ok(_) => {}
            Err(why) => problems.push(format!("\"pass_env\" {why}")),
        }
    }
    names
}

/// The cost switches of the settings file (`terse`, `lean_code`, `effort`, `review_effort`, `carry_chars`, `resume_retry`). A value that
/// is not one of the allowed ones is a problem that names the key.
fn read_cost(raw: &RawSettings, problems: &mut Vec<String>) -> CostFlags {
    fn on_off(key: &str, text: Option<&str>, problems: &mut Vec<String>) -> Option<bool> {
        match parse_mode(text?) {
            Ok(on) => Some(on),
            Err(why) => {
                problems.push(format!("\"{key}\" {why}"));
                None
            }
        }
    }
    let mut effort_of = |key: &str, text: Option<&str>| match text.map(Effort::parse) {
        None => None,
        Some(Ok(effort)) => Some(effort),
        Some(Err(why)) => {
            problems.push(format!("\"{key}\" {why}"));
            None
        }
    };
    let effort = effort_of("effort", raw.effort.as_deref());
    let review_effort = effort_of("review_effort", raw.review_effort.as_deref());
    let carry_chars = match &raw.carry_chars {
        None => None,
        Some(value) => {
            let text = match value {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            match parse_carry_chars(&text) {
                Ok(n) => Some(n),
                Err(why) => {
                    problems.push(format!("\"carry_chars\" {why}"));
                    None
                }
            }
        }
    };
    CostFlags {
        terse: on_off("terse", raw.terse.as_deref(), problems),
        lean_code: on_off("lean_code", raw.lean_code.as_deref(), problems),
        effort,
        review_effort,
        carry_chars,
        resume_retry: on_off("resume_retry", raw.resume_retry.as_deref(), problems),
    }
}

/// Reads and checks the settings file. Every problem found is returned, not just the first,
/// each as a sentence that says what to change. `home` is for `~` and the default state file.
pub(crate) fn load_settings(path: &Path, home: Option<&Path>) -> Result<Settings, Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| vec![format!("the settings file {} cannot be read: {e}", path.display())])?;
    let raw: RawSettings = serde_json::from_str(&text).map_err(|e| vec![format!("the settings file {} is not valid: {e}", path.display())])?;
    let mut problems = Vec::new();
    let cost_file = read_cost(&raw, &mut problems);

    let agent = raw.agent.as_deref().map(|a| a.trim().trim_start_matches('@').to_string()).unwrap_or_default();
    if agent.is_empty() {
        problems.push("\"agent\" is missing: give the username the agent has in Nanika, for example \"nk-engine\"".to_string());
    }

    let mut token_file: Option<PathBuf> = None;
    let (token, token_source) = match (&raw.token, &raw.token_file) {
        (Some(_), Some(_)) => {
            problems.push("give either \"token\" or \"token_file\", not both".to_string());
            (None, String::new())
        }
        (Some(token), None) if token.trim().is_empty() => {
            problems.push("\"token\" is empty".to_string());
            (None, String::new())
        }
        (Some(token), None) => (Some(token.trim().to_string()), "the token in the settings file".to_string()),
        (None, Some(file)) => {
            let file = expand_tilde(file, home);
            token_file = Some(file.clone());
            match read_token_file(&file) {
                Ok(token) => (Some(token), format!("the token file {}", file.display())),
                Err(problem) => {
                    problems.push(problem);
                    (None, String::new())
                }
            }
        }
        (None, None) => (None, "none given: the nika program's own login is used".to_string()),
    };

    let allow = raw.allow.unwrap_or_default();
    if allow.iter().any(|name| name.trim().is_empty()) {
        problems.push("\"allow\" has an empty name".to_string());
    }
    let allow: Vec<String> = allow.iter().map(|n| n.trim().trim_start_matches('@').to_string()).filter(|n| !n.is_empty()).collect();

    let mut channel_repos = BTreeMap::new();
    for (channel, repo) in raw.channels.unwrap_or_default() {
        let name = channel.trim().trim_start_matches('#').to_string();
        let repo_path = expand_tilde(&repo, home);
        if name.is_empty() {
            problems.push("\"channels\" has an empty channel name".to_string());
        } else if !repo_path.is_absolute() {
            problems.push(format!("the repo for channel #{name} is \"{repo}\"; give an absolute path (or start with ~/)"));
        } else if !looks_like_repo(&repo_path) {
            problems.push(format!("the repo for channel #{name}, {}, is not a git repository (it must be a folder with a .git inside)", repo_path.display()));
        } else {
            channel_repos.insert(name, repo_path);
        }
    }

    let budget_cents = match raw.budget {
        None => None,
        Some(dollars) => match parse_budget(&dollars.to_string()) {
            Ok(cents) => Some(cents),
            Err(why) => {
                problems.push(format!("\"budget\" is {why}"));
                None
            }
        },
    };

    let runtime = match raw.runtime.as_deref() {
        None | Some("claude") => Runtime::Claude,
        Some("codex") => Runtime::Codex,
        Some(other) => {
            problems.push(format!("\"runtime\" must be \"claude\" or \"codex\", not \"{other}\""));
            Runtime::Claude
        }
    };

    let state_file = match (&raw.state_file, home) {
        (Some(file), _) => expand_tilde(file, home),
        (None, Some(home)) => home.join(".alluka/engine/serve-state.json"),
        (None, None) => {
            problems.push("\"state_file\" is not given and there is no home folder to default it under".to_string());
            PathBuf::new()
        }
    };
    if raw.poll_seconds == Some(0) {
        problems.push("\"poll_seconds\" must be at least 1".to_string());
    }

    let sandbox_mode = match raw.sandbox.as_deref() {
        None => None,
        Some(text) => match parse_mode(text) {
            Ok(on) => Some(on),
            Err(why) => {
                problems.push(format!("\"sandbox\" {why}"));
                None
            }
        },
    };
    let baseline = match raw.baseline.as_deref() {
        None => None,
        Some(text) => match parse_baseline(text) {
            Ok(baseline) => Some(baseline),
            Err(why) => {
                problems.push(format!("\"baseline\" {why}"));
                None
            }
        },
    };
    let deliver = match raw.deliver.as_deref().map(|word| word.trim().to_ascii_lowercase()).as_deref() {
        None | Some("ask") => DeliverSetting::Ask,
        Some("never") => DeliverSetting::Never,
        Some("patch") => DeliverSetting::Patch,
        Some(_) => {
            problems.push(format!("\"deliver\" must be ask, never or patch, not `{}`", raw.deliver.as_deref().unwrap_or_default()));
            DeliverSetting::Ask
        }
    };
    if raw.deliver_wait_hours == Some(0) {
        problems.push("\"deliver_wait_hours\" must be at least 1".to_string());
    }
    if raw.plans_ahead == Some(0) {
        problems.push("\"plans_ahead\" must be at least 1".to_string());
    }
    let runs_at_once = match &raw.runs_at_once {
        None => nk_serve::DEFAULT_RUNS_AT_ONCE,
        Some(value) => {
            let text = match value {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            match parse_runs_at_once(&text) {
                Ok(n) => n,
                Err(why) => {
                    problems.push(format!("\"runs_at_once\" {why}"));
                    nk_serve::DEFAULT_RUNS_AT_ONCE
                }
            }
        }
    };
    let triage = match raw.triage.as_deref() {
        None => true,
        Some(text) => match parse_mode(text) {
            Ok(on) => on,
            Err(why) => {
                problems.push(format!("\"triage\" {why}"));
                true
            }
        },
    };
    let reviews = match raw.reviews.as_deref() {
        None => None,
        Some(text) => match parse_reviews(text) {
            Ok(reviews) => Some(reviews),
            Err(why) => {
                problems.push(format!("\"reviews\" {why}"));
                None
            }
        },
    };
    let later_reviews_file = match raw.later_reviews.as_deref() {
        None => None,
        Some(text) => match parse_later_reviews(text) {
            Ok(later) => Some(later),
            Err(why) => {
                problems.push(format!("\"later_reviews\" {why}"));
                None
            }
        },
    };
    if sandbox_mode == Some(false) && reviews == Some(nk_engine::ReviewAccess::MayRun) {
        problems.push("\"reviews\": \"run\" needs \"sandbox\": \"on\", because a reviewer that may run things must be confined; turn the sandbox on, or use \"read-only\"".to_string());
    }
    let jev_key_file = match raw.jev.as_ref().map(|j| j.key_file.as_deref().map(str::trim)) {
        None => None,
        Some(None | Some("")) => {
            problems.push("\"jev\" needs a \"key_file\": the path of the file holding the gateway key".to_string());
            None
        }
        Some(Some(file)) => Some(expand_tilde(file, home)),
    };
    // The new key wins when both are there; the old one is read when it is alone.
    let nika_program = match (raw.nika_program.as_deref(), raw.old_program.as_deref()) {
        (Some(path), _) => Some(("nika_program", path)),
        (None, Some(path)) => Some(("crew_program", path)),
        (None, None) => None,
    };
    let writable = read_paths("writable", raw.writable, home, &mut problems);
    let readable = read_paths("readable", raw.readable, home, &mut problems);
    let hide = read_paths("hide", raw.hide, home, &mut problems);
    let pass_env = read_pass_env(raw.pass_env, &mut problems);

    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(Settings {
        settings_file: path.to_path_buf(),
        nika_program: nika_program.map(|(_, p)| expand_tilde(p, home)),
        nika_program_key: nika_program.map(|(key, _)| key),
        server: raw.server.filter(|s| !s.trim().is_empty()),
        agent,
        token,
        token_file,
        token_source,
        allow,
        channel_repos,
        budget_cents,
        runtime,
        state_file,
        poll: Duration::from_secs(raw.poll_seconds.unwrap_or(5)),
        control_poll: Duration::from_secs(raw.control_poll_seconds.unwrap_or(DEFAULT_CONTROL_POLL_SECONDS)),
        upload: raw.upload.unwrap_or(true),
        deliver,
        deliver_wait_hours: raw.deliver_wait_hours.unwrap_or(DEFAULT_DELIVER_WAIT_HOURS),
        plans_ahead: raw.plans_ahead.map_or(nk_serve::DEFAULT_PLANS_AHEAD, |n| usize::try_from(n).unwrap_or(usize::MAX)),
        rests_ahead: raw.rests_ahead.map_or(nk_serve::DEFAULT_RESTS_AHEAD, |n| usize::try_from(n).unwrap_or(usize::MAX)),
        runs_at_once,
        triage,
        jev_key_file,
        sandbox: SandboxFlags { mode: sandbox_mode, writable, readable, hide, pass_env, baseline, reviews, cost_file, later_reviews_file, ..SandboxFlags::default() },
    })
}

/// The room whose signals the loop reads before a run starts beside another: none with one place (the Mac is never read then), and the
/// room of the environment with more.
pub(crate) fn room_for(runs_at_once: usize) -> Option<nk_room::Room> {
    (runs_at_once > 1).then(nk_room::Room::from_env)
}

/// The number of runs in motion at once, from words (the flag, the variable or the settings file): a whole number from 1 to
/// [`nk_serve::MAX_RUNS_AT_ONCE`]. A problem says what is allowed and what was given.
pub(crate) fn parse_runs_at_once(text: &str) -> Result<usize, String> {
    let shown = text.trim();
    match shown.parse::<usize>() {
        Ok(n) if (1..=nk_serve::MAX_RUNS_AT_ONCE).contains(&n) => Ok(n),
        _ => Err(format!("must be a number from 1 to {}, not `{shown}`", nk_serve::MAX_RUNS_AT_ONCE)),
    }
}

/// How many runs are in motion at once, as `nk serve` settles it: `--runs-at-once`, else `NK_RUNS_AT_ONCE`, else the settings file's
/// `"runs_at_once"` (`file`, which is 1 when the file says nothing). A value that is not a number from 1 to 4 is refused, and the
/// problem names where it came from (the flag, the variable or the key).
pub(crate) fn resolve_runs_at_once(flag: Option<&str>, file: usize, env: &dyn Fn(&str) -> Option<String>) -> Result<usize, String> {
    if let Some(text) = flag {
        return parse_runs_at_once(text).map_err(|why| format!("--runs-at-once {why}"));
    }
    if let Some(text) = env("NK_RUNS_AT_ONCE").filter(|text| !text.trim().is_empty()) {
        return parse_runs_at_once(&text).map_err(|why| format!("NK_RUNS_AT_ONCE {why}"));
    }
    Ok(file)
}

/// The one row about stopping a run from Nanika, for `nk serve check` and `nk doctor`: how often the
/// loop asks, that it does not (the setting is zero), or that this `nika` or its server cannot be
/// asked (`available` is false: it does not know `run control`).
pub(crate) fn stop_row(control_poll: Duration, available: bool) -> String {
    if control_poll.is_zero() {
        "stop from Nanika: off".to_string()
    } else if available {
        format!("stop from Nanika: asked every {} s", control_poll.as_secs().max(1))
    } else {
        "stop from Nanika: not available (this nika has no \"run control\")".to_string()
    }
}

/// The row of [`stop_row`] for these settings, from the answer of the one question `check` asks
/// (`nika run control`): only a `nika` or a server that does not know the command is "not available". A
/// question that fails for another reason says nothing about that, so it counts as available (the
/// members check reports a Nanika that cannot be reached).
pub(crate) fn stop_line(settings: &Settings, asked: Option<&Result<nk_nika::AgentControl, ControlError>>) -> String {
    stop_row(settings.control_poll, !matches!(asked, Some(Err(ControlError::NotAvailable(_)))))
}

/// What `nika run control --json` said when `nk serve check` asked once: the answer, or that it was
/// not asked (the loop does not ask for stops either).
pub(crate) fn ask_control(settings: &Settings, cli: &NikaCli) -> Option<Result<nk_nika::AgentControl, ControlError>> {
    (!settings.control_poll.is_zero()).then(|| cli.control())
}

/// The clock time of a moment in milliseconds, `14:02 UTC`.
fn clock(ms: u64) -> String {
    let day = (ms / 1000) % 86_400;
    format!("{:02}:{:02} UTC", day / 3600, (day % 3600) / 60)
}

/// The row about the hold on managed work, for `nk serve check`: what the server says now, what the
/// loop saved, and whether the `nika` program reports the hold at all. `asked` is the answer of the one
/// question `check` asks (`None` when the loop does not ask Nanika). Nothing a program printed is shown.
pub(crate) fn hold_row(asked: Option<&Result<nk_nika::AgentControl, ControlError>>, saved: Option<&nk_serve::SavedHold>) -> String {
    let says = match asked {
        None => "this loop does not ask Nanika, so it has no gate of its own".to_string(),
        Some(Ok(control)) => match &control.hold {
            Some(hold) => {
                let by = hold.username().map_or(String::new(), |name| format!(" by @{name}"));
                let carry = if hold.carry_on.is_empty() { String::new() } else { format!(", {} run(s) let carry on", hold.carry_on.len()) };
                let state = if hold.on { format!("managed work is held{by}") } else { "managed work is not held".to_string() };
                format!("the server says {state} (change {}{carry}); this nika reports the hold", hold.seq)
            }
            None => "this nika, or its server, does not report the hold: it is older than the hold, so this loop has no gate of its own (the server still holds new tasks back)".to_string(),
        },
        Some(Err(ControlError::NotAvailable(_))) => "this nika has no \"run control\", so the hold cannot be read and this loop has no gate of its own".to_string(),
        Some(Err(ControlError::Failed(_))) => "the hold could not be read just now".to_string(),
    };
    let kept = match saved {
        None => "nothing saved yet".to_string(),
        Some(saved) => {
            let state = if saved.on { "held" } else { "not held" };
            format!("saved: change {}, {state}, read {}", saved.seq, clock(saved.read_at))
        }
    };
    format!("hold: {says}; {kept}")
}

/// The row of `nk serve check` that says the five cost switches as they resolve: the command line, else the variables, else this
/// settings file, else the defaults (the variable is over the file here, unlike the sandbox keys). `Err` is the refusal of a
/// value that is not allowed.
pub(crate) fn cost_row(flags: &CostFlags, file: &CostFlags, env: &dyn Fn(&str) -> Option<String>) -> Result<String, Fault> {
    let cost = flags.resolve(file, env)?;
    Ok(format!("cost:         {} (the flag, else the variable, else this file, else the default)", cost.words()))
}

/// The settings as plain lines for `nk serve check`. The token is never shown.
pub(crate) fn describe(settings: &Settings, nika_program: &Path) -> Vec<String> {
    let read_from = match settings.nika_program_key {
        Some("nika_program") => "the \"nika_program\" setting".to_string(),
        Some(old) => format!("the old \"{old}\" setting: rename it to \"nika_program\""),
        None => "no setting: NK_NIKA_BIN, else NK_CREW_BIN, else nika".to_string(),
    };
    let mut lines = vec![
        format!("agent:        @{}", settings.agent),
        format!("nika program: {} ({read_from})", nika_program.display()),
        format!("server:       {}", settings.server.as_deref().unwrap_or("the nika program's own setting")),
        format!("token:        {}", settings.token_source),
    ];
    lines.push(if settings.allow.is_empty() {
        "who may ask:  the agent's owner only".to_string()
    } else {
        format!("who may ask:  {}", settings.allow.iter().map(|n| format!("@{n}")).collect::<Vec<_>>().join(", "))
    });
    if settings.channel_repos.is_empty() {
        lines.push("channels:     none; a request names its repo with repo:<path>".to_string());
    } else {
        for (channel, repo) in &settings.channel_repos {
            lines.push(format!("channel:      #{channel} -> {}", repo.display()));
        }
    }
    lines.push(match settings.budget_cents {
        Some(cents) => format!("budget:       ${}.{:02} per mission", cents / 100, cents % 100),
        None => "budget:       none".to_string(),
    });
    lines.push(format!("runtime:      {}", crate::narrate::runtime_word(settings.runtime)));
    lines.push(if settings.upload {
        "upload:       each run's events go to the Nanika server".to_string()
    } else {
        "upload:       off; only the thread messages are posted".to_string()
    });
    lines.push(match settings.deliver {
        DeliverSetting::Ask => "deliver:      ask; after an accepted run the thread is asked how to deliver its change".to_string(),
        DeliverSetting::Never => "deliver:      never; an accepted run's change stays on its branch".to_string(),
        DeliverSetting::Patch => "deliver:      patch; an accepted run's change is written as a patch file, without asking".to_string(),
    });
    lines.push(format!(
        "deliver wait: {} hour(s); a delivery question nobody answers by then is withdrawn and the change stays on its branch",
        settings.deliver_wait_hours
    ));
    lines.push(format!(
        "plans ahead:  {}; up to {} plan(s) may wait for an answer at once (each asked about in its own thread); the next request stays as Nanika has it until one is settled",
        settings.plans_ahead, settings.plans_ahead
    ));
    lines.push(if settings.runs_at_once == 1 {
        "runs:         one run at a time, beside the loop; while it goes, new requests are planned and asked about, answers are taken and a stop for a paused run is seen"
            .to_string()
    } else {
        format!(
            "runs:         up to {} runs at once, each on a thread of its own beside the loop (the flag --runs-at-once, else NK_RUNS_AT_ONCE, else \"runs_at_once\"); approved plans start in the order of the yes while a place is free, and a run that starts beside another waits while this Mac's memory pressure is at warning or worse or its free disk is under the room's floor; the screen lists the queue",
            settings.runs_at_once
        )
    });
    lines.push(if settings.rests_ahead == 0 {
        "rests:        off; a run that asks a person waits in place for the answer".to_string()
    } else {
        format!(
            "rests:        a run that asks rests (at most {} at once): its question stays open in Nanika, the next plan runs, and the run is carried on when the question is answered",
            settings.rests_ahead
        )
    });
    lines.push(if settings.triage {
        "triage:       on; a greeting is answered at once, a question is answered without a plan, only work is planned".to_string()
    } else {
        "triage:       off; every message is planned as work".to_string()
    });
    lines.push(match &settings.jev_key_file {
        None => "jev:          off; no \"jev\" in the settings, so triage uses the model and phases start on the plan's tier".to_string(),
        Some(path) => match Jev::from_key_file(path) {
            Ok(_) => format!("jev:          on; key file {} is usable; triage asks Jev first and each work phase's starting tier is chosen before the run", path.display()),
            Err(fault) => format!("jev:          set, but OFF until this is fixed: {}", fault.message),
        },
    });
    lines.push(match settings.sandbox.mode {
        Some(true) => "sandbox:      on".to_string(),
        Some(false) => "sandbox:      OFF (writing workers can change and read anything you can)".to_string(),
        None => "sandbox:      on, unless --sandbox or NK_SANDBOX says otherwise".to_string(),
    });
    if !settings.sandbox.writable.is_empty() {
        lines.push(format!("writable:     {}", settings.sandbox.writable.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")));
    }
    if !settings.sandbox.readable.is_empty() {
        lines.push(format!("readable:     {}", settings.sandbox.readable.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")));
    }
    if !settings.sandbox.hide.is_empty() {
        lines.push(format!(
            "hide:         {}; hidden from every worker (with --hide and NK_HIDE paths), except that {HIDE_EXCEPTION}",
            settings.sandbox.hide.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
        ));
    }
    lines.push(format!(
        "hidden:       {}; the loop's own sign-in is hidden from every worker it starts",
        settings.own_files().iter().map(|(path, why)| format!("{} ({why})", path.display())).collect::<Vec<_>>().join(", ")
    ));
    if !settings.sandbox.pass_env.is_empty() {
        lines.push(format!(
            "pass_env:     {}; let through the environment filter for workers and checks (with --pass-env and NK_PASS_ENV names)",
            settings.sandbox.pass_env.join(", ")
        ));
    }
    lines.push(match settings.sandbox.baseline {
        Some(nk_engine::Baseline::Off) => "baseline:     off; checks are not run before the work".to_string(),
        Some(nk_engine::Baseline::Record) => "baseline:     record".to_string(),
        Some(nk_engine::Baseline::Require) => "baseline:     require; a phase whose checks all pass before any work fails".to_string(),
        Some(nk_engine::Baseline::Proof) => "baseline:     proof; the checks before the work stop at the first one that fails".to_string(),
        None => "baseline:     record, unless --baseline or NK_BASELINE says otherwise".to_string(),
    });
    lines.push(match settings.sandbox.reviews {
        Some(nk_engine::ReviewAccess::MayRun) => "reviews:      run; a reviewer may run the project's tests, and what it leaves changed is thrown away".to_string(),
        Some(nk_engine::ReviewAccess::ReadOnly) => "reviews:      read-only; a reviewer reads and runs nothing".to_string(),
        None => "reviews:      run when the sandbox is on, read-only when it is off, unless --reviews or NK_REVIEWS says otherwise".to_string(),
    });
    lines.push(match settings.sandbox.later_reviews_file {
        Some(nk_engine::LaterReviews::Fix) => "later reviews: fix; a review after a send-back judges the fix, and what else it finds is an open finding that blocks nothing".to_string(),
        Some(nk_engine::LaterReviews::Full) => "later reviews: full; every review is the first review (the old loop), no open findings, no follow-up mission".to_string(),
        None => "later reviews: fix, unless --later-reviews or NK_LATER_REVIEWS says otherwise".to_string(),
    });
    lines.push(format!("state file:   {}", settings.state_file.display()));
    lines
}

/// A member as `nika members` lists it.
#[derive(Debug, Deserialize)]
struct Member {
    id: String,
    username: String,
    #[serde(default)]
    owner_id: Option<String>,
}

/// Checks the agent against the members Nanika listed. `Ok` carries lines to print (what was
/// found, and warnings); `Err` says what is wrong in plain words.
fn check_members(members_json: &str, settings: &Settings) -> Result<Vec<String>, String> {
    let members: Vec<Member> = serde_json::from_str(members_json).map_err(|e| format!("`nika members` printed something that is not a list of members: {e}"))?;
    let Some(agent) = members.iter().find(|m| m.username.eq_ignore_ascii_case(&settings.agent)) else {
        let names: Vec<String> = members.iter().map(|m| format!("@{}", m.username)).collect();
        let known = if names.is_empty() { "the server lists no members".to_string() } else { format!("the members are {}", names.join(", ")) };
        return Err(format!("reached Nanika, but there is no member named @{} (check \"agent\" and the token); {known}", settings.agent));
    };
    let owner = agent.owner_id.as_deref().and_then(|id| members.iter().find(|m| m.id == id));
    let mut lines = vec![match owner {
        Some(owner) => format!("reached Nanika as @{} (member {}, owned by @{})", agent.username, agent.id, owner.username),
        None => format!("reached Nanika as @{} (member {})", agent.username, agent.id),
    }];
    if settings.allow.is_empty() && owner.is_none() {
        lines.push("warning: no \"allow\" list and this agent has no owner, so nobody may ask it for work".to_string());
    }
    for name in &settings.allow {
        if !members.iter().any(|m| m.username.eq_ignore_ascii_case(name)) {
            lines.push(format!("warning: \"allow\" names @{name}, who is not a member of this Nanika server"));
        }
    }
    Ok(lines)
}

fn say(text: &str) {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{text}");
}

/// Tells the person what is wrong with the settings, one problem per line.
fn report_problems(path: &Path, problems: &[String]) {
    let many = if problems.len() == 1 { "a problem" } else { "problems" };
    stderr_line(&format!("nk: the serve settings ({}) have {many}:", path.display()));
    for problem in problems {
        stderr_line(&format!("  - {problem}"));
    }
}

/// Loads the settings the way both subcommands do. `Err` is the exit code, after printing.
fn load(args: &ServeArgs) -> Result<(PathBuf, Settings), i32> {
    let env = |name: &str| std::env::var(name).ok();
    let path = config_path(args.config.as_deref(), &env).map_err(|why| {
        stderr_line(&format!("nk: {why}"));
        EXIT_USAGE
    })?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match load_settings(&path, home.as_deref()) {
        Ok(settings) => Ok((path, settings)),
        Err(problems) => {
            report_problems(&path, &problems);
            Err(EXIT_USAGE)
        }
    }
}

/// The settings with what the command line and the environment say put over them: how many runs are in motion at once, the
/// flag over the variable over the file. `Err` is the exit code, after printing what was refused.
fn settled(args: &ServeArgs, mut settings: Settings) -> Result<Settings, i32> {
    settings.runs_at_once = resolve_runs_at_once(args.runs_at_once.as_deref(), settings.runs_at_once, &|name| std::env::var(name).ok()).map_err(|why| {
        stderr_line(&format!("nk: {why}"));
        EXIT_USAGE
    })?;
    Ok(settings)
}

/// `nk answers`: prints the answer records of the state file `nk serve` uses, one JSON object a line, oldest first.
/// The settings file is found as `nk serve` finds it (`--config`, `NK_SERVE_CONFIG`, the default), and so is the state file it names;
/// the loop need not be stopped. Exit 0 (a state file with no records prints nothing); 2 for settings that cannot be read, 1 when
/// the state file cannot be.
pub(crate) fn run_answers(config: Option<&Path>) -> i32 {
    let args = ServeArgs { config: config.map(Path::to_path_buf), check: false, sandbox: SandboxFlags::default(), runs_at_once: None };
    let (_, settings) = match load(&args) {
        Ok(loaded) => loaded,
        Err(code) => return code,
    };
    match nk_serve::answer_lines(&settings.state_file) {
        Ok(lines) => {
            for line in lines {
                say(&line);
            }
            EXIT_OK
        }
        Err(fault) => {
            stderr_line(&format!("nk: cannot read the answer records in {}: {}", settings.state_file.display(), fault.message));
            EXIT_FAILED
        }
    }
}

/// `nk serve drain`: asks the loop that serves the state file (`--state`, else the one the settings file names) to finish what is
/// in motion, start nothing new and exit. It writes `<state file>.drain` and returns at once, saying what the loop will wait
/// for. Exit 0 once asked, 3 when no loop serves that state (as for a refused second loop), 2 for settings that cannot be read, 1 for
/// anything else.
pub(crate) fn run_drain(config: Option<&Path>, state: Option<&Path>, places: &Places) -> i32 {
    let state_file = match state {
        Some(state) => state.to_path_buf(),
        None => {
            let args = ServeArgs { config: config.map(Path::to_path_buf), check: false, sandbox: SandboxFlags::default(), runs_at_once: None };
            match load(&args) {
                Ok((_, settings)) => settings.state_file,
                Err(code) => return code,
            }
        }
    };
    match nk_serve::ask_drain(&state_file) {
        Ok(nk_serve::DrainAsked::NoLoop) => {
            stderr_line(&format!("nk: no loop serves {}: there is nothing to drain", state_file.display()));
            EXIT_ANOTHER_LOOP
        }
        Ok(nk_serve::DrainAsked::Asked(pid)) => {
            // What the loop waits for: the runs in motion that the loop's own process holds.
            let waits = crate::in_motion::in_motion(&places.runs_dir, 0, &crate::in_motion::lsof_holders)
                .map(|rows| rows.iter().filter(|row| pid.is_none_or(|pid| row.holder == pid)).count());
            match waits {
                Ok(0) => say("asked to drain: nothing in motion"),
                Ok(1) => say("asked to drain: 1 run in motion"),
                Ok(n) => say(&format!("asked to drain: {n} runs in motion")),
                Err(_) => say("asked to drain"),
            }
            EXIT_OK
        }
        Err(fault) => {
            stderr_line(&format!("nk: cannot ask the loop to drain: {}", fault.message));
            EXIT_FAILED
        }
    }
}

/// The row of `nk serve check` about questions naming their run: whether this `nika` takes `--run` on `ask`
/// (its help says so).
pub(crate) fn run_flag_row(takes: bool) -> String {
    if takes {
        "questions:    questions name their run (the delivery question and the release question carry --run)".to_string()
    } else {
        "questions:    this nika does not take --run: questions do not name their run".to_string()
    }
}

/// `nk serve check`: reads the settings, says what is wrong, and proves `nika members` works
/// as the agent. Exit 0 when all is well, 2 when the settings are wrong, 1 when they are
/// fine but Nanika cannot be reached as that agent. It never starts the loop. One row says whether a
/// stop from Nanika can be seen: how often the loop asks, that it is off, or that this `nika` has no
/// `run control` (found out by asking once).
pub(crate) fn run_check(args: &ServeArgs, places: &Places) -> i32 {
    let (path, settings) = match load(args).and_then(|(path, settings)| settled(args, settings).map(|settings| (path, settings))) {
        Ok(loaded) => loaded,
        Err(code) => return code,
    };
    let program = settings.nika_program.clone().unwrap_or_else(|| places.nika_bin.clone());
    say(&format!("settings: ok ({})", path.display()));
    for line in describe(&settings, &program) {
        say(&format!("  {line}"));
    }
    match cost_row(&args.sandbox.cost, &settings.sandbox.cost_file, &|name| std::env::var(name).ok()) {
        Ok(row) => say(&format!("  {row}")),
        Err(fault) => {
            stderr_line(&format!("nk: {}", fault.message));
            return EXIT_USAGE;
        }
    }
    say(&format!("  {}", loop_line(nk_serve::holder(&settings.state_file), &nk_serve::lock_path(&settings.state_file))));
    let cli = NikaCli::new(program.clone(), settings.server.clone(), settings.token.clone(), CHECK_TIMEOUT);
    // One question answers both rows: the stop and the hold come in the same answer.
    let asked = ask_control(&settings, &cli);
    say(&format!("  {}", stop_line(&settings, asked.as_ref())));
    say(&format!("  {}", hold_row(asked.as_ref(), nk_serve::saved_hold(&settings.state_file).as_ref())));
    // The program is asked what `ask` takes, as the loop asks it.
    say(&format!("  {}", run_flag_row(cli.ask_takes_run())));
    let listed = match cli.run(&[Arg::literal("members")], None) {
        Ok(listed) => listed,
        Err(fault) => {
            stderr_line(&format!("nk: could not run `{} members`: {}", program.display(), cli.redact(&fault.message)));
            return EXIT_FAILED;
        }
    };
    match check_members(&listed, &settings) {
        Ok(lines) => {
            for line in lines {
                say(&line);
            }
            EXIT_OK
        }
        Err(problem) => {
            stderr_line(&format!("nk: {problem}"));
            EXIT_FAILED
        }
    }
}

/// The row of `nk serve check` that says whether a loop holds the lock beside the state file.
pub(crate) fn loop_line(holder: nk_serve::Holder, lock: &Path) -> String {
    match holder {
        nk_serve::Holder::Free => format!("loop:         no loop holds {}: a loop started now would serve", lock.display()),
        nk_serve::Holder::Held(Some(pid)) => format!("loop:         another loop is serving this world: process id {pid} holds {}", lock.display()),
        nk_serve::Holder::Held(None) => format!("loop:         another loop is serving this world: it holds {}", lock.display()),
        nk_serve::Holder::Unknown => format!("loop:         cannot tell whether a loop holds {}", lock.display()),
    }
}

/// The tier the planner runs on for work of a given size: `Small` and `Normal` on the work
/// tier, `Large` on the think tier, because a large or unclear task is where the plan matters.
/// With no size (triage is off, or the person insisted with `do:`) it is the think tier, as it
/// was before triage existed.
pub(crate) fn planner_tier(size: Option<Size>) -> Tier {
    match size {
        Some(Size::Small | Size::Normal) => Tier::Work,
        Some(Size::Large) | None => Tier::Think,
    }
}

/// Who is answering: the agent's name in Nanika and the name of the channel the question came
/// from, when it could be found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Who {
    /// The agent's username in Nanika, without `@`.
    pub agent: String,
    /// The channel's name, without `#`.
    pub channel: Option<String>,
}

/// What the answerer is told it is, at the top of its prompt: this engine, serving as this agent
/// in a Nanika team, not a general coding assistant. The first day it answered "can you run things
/// in parallel?" as a general coding assistant would.
pub(crate) fn identity_text(who: &Who, repo: Option<&Path>) -> String {
    let place = match (&who.channel, repo) {
        (Some(channel), Some(repo)) => format!("the channel #{channel}, about the repository {}", repo.display()),
        (Some(channel), None) => format!("the channel #{channel}, with no repository"),
        (None, Some(repo)) => format!("a channel, about the repository {}", repo.display()),
        (None, None) => "a channel, with no repository".to_string(),
    };
    format!(
        "You are the Nanika engine, serving as the agent @{agent} in a Nanika team chat. When someone writes @{agent} with a request, \
it becomes a task: you plan it as a mission, wait for a person to approve the plan, run it in an isolated copy of the repository on \
its own branch, check the work, and deliver the change when asked. You work on one task at a time, so you do not run tasks in parallel. \
Right now you are only answering a question in {place}. This answer is read-only: you change nothing. If you are asked what you are \
or what you can do, answer as this engine and this agent, not as a general coding assistant.\n\n",
        agent = who.agent
    )
}

/// The prompt for answering a question: who is answering, then read, do not change, answer
/// plainly. The earlier messages of the thread come next when there are any. The answer is
/// posted in the chat as it is, so it is asked for as plain text.
pub(crate) fn answer_prompt(request: &AnswerRequest, who: &Who) -> String {
    let mut prompt = identity_text(who, request.repo.as_deref());
    prompt.push_str(
        "You are answering a question from a teammate in a chat thread. Look at whatever you need, but change nothing: \
do not edit or create files, do not run commands that change anything, and do not commit or push. \
Answer the question directly and briefly in plain text; your final message is posted in the chat as it is. \
If the answer is not in front of you, or you are not sure, say so instead of guessing.\n",
    );
    if request.repo.is_none() {
        prompt.push_str("\nThere is no repository for this question: you are in an empty folder, so answer from what you know.\n");
    }
    if !request.thread.is_empty() {
        prompt.push_str("\nEarlier messages in the thread, oldest first:\n");
        for line in &request.thread {
            prompt.push_str(&format!("- {}\n", line.replace('\n', " ")));
        }
    }
    prompt.push_str("\nThe question:\n");
    prompt.push_str(request.text.trim());
    prompt.push('\n');
    prompt
}

/// Answers a question with one read-only run of `worker` on the work tier, in the question's
/// repository or, when there is none, in an empty temporary folder, with five minutes to do
/// it. Returns the worker's final text. A crash, a time-out and a cancel are faults.
pub(crate) fn answer_question(worker: &dyn Worker, runtime: Runtime, model: &str, request: &AnswerRequest, who: &Who, cancel: &CancelToken) -> Outcome<String> {
    let empty_folder;
    let workdir = match &request.repo {
        Some(repo) => repo.clone(),
        None => {
            empty_folder = tempfile::Builder::new().prefix("nk-answer-").tempdir().map_err(|e| Fault::io(format!("could not make a folder to answer in: {e}")))?;
            empty_folder.path().to_path_buf()
        }
    };
    let work = WorkRequest {
        run: RunId::from("answer"),
        phase: PhaseId::from("answer"),
        attempt: 1,
        workdir,
        prompt: answer_prompt(request, who),
        runtime,
        model: model.to_string(),
        tier: Tier::Work,
        timeout: ANSWER_TIMEOUT,
        may_write: false,
        resume_session: None,
        skills: Vec::new(),
    };
    let result = worker.run(&work, &PlanSink::new(), cancel)?;
    match result.exit {
        WorkerExit::Completed => Ok(result.final_text),
        WorkerExit::Crashed { exit_code, detail } => {
            let code = exit_code.map_or("none".to_string(), |c| c.to_string());
            Err(Fault::io(format!("the answering program crashed (exit code {code}): {detail}")))
        }
        WorkerExit::TimedOut => Err(Fault::new(FaultKind::Timeout, format!("the answer took longer than {} minutes", ANSWER_TIMEOUT.as_secs() / 60))),
        WorkerExit::Cancelled => Err(Fault::new(FaultKind::Cancelled, "the answer was cancelled")),
    }
}

/// Decides what kind of message this is, cheapest first: the rules (no time), then Jev when
/// there is one (under a second), then one quick model call. Each step only decides when it is
/// sure; otherwise the next one does. Without Jev this is exactly `nk_triage::triage`.
pub(crate) fn triage_message(request: &TriageRequest, jev: Option<&Jev>, worker: &dyn Worker, cancel: &CancelToken) -> nk_triage::Triage {
    if let Some(decided) = nk_triage::rules(&request.text) {
        return decided;
    }
    if let Some(jev) = jev
        && let Some(decided) = nk_triage::classify_fast(request, jev)
    {
        return decided;
    }
    nk_triage::classify(request, worker, cancel)
}

/// The Jev client for the settings: `None` when the settings do not name a key file, or (with a
/// warning on stderr, never the key) when the file cannot be used.
fn jev_for(settings: &Settings) -> Option<Arc<Jev>> {
    let path = settings.jev_key_file.as_ref()?;
    match Jev::from_key_file(path) {
        Ok(jev) => Some(Arc::new(jev)),
        Err(fault) => {
            stderr_line(&format!("serve: Jev is off: {}", fault.message));
            None
        }
    }
}

/// The name of the channel `id`, from `nika channels`. `None` when Nanika cannot be asked or
/// the channel is not listed: the answerer then just does not name it.
pub(crate) fn channel_name(cli: &NikaCli, id: &str) -> Option<String> {
    let listed = cli.run(&[Arg::literal("channels")], None).ok()?;
    channel_name_in(&listed, id)
}

/// The name of channel `id` in what `nika channels` printed: a list whose items are the
/// channel itself or `{"channel": {...}, "unread": ...}`.
pub(crate) fn channel_name_in(listed: &str, id: &str) -> Option<String> {
    let items: Vec<serde_json::Value> = serde_json::from_str(listed).ok()?;
    items.iter().find_map(|item| {
        let channel = item.get("channel").unwrap_or(item);
        (channel.get("id")?.as_str()? == id).then(|| channel.get("name")?.as_str().map(|name| name.trim_start_matches('#').to_string())).flatten()
    })
}

/// The line printed when the first stop signal arrives.
pub(crate) fn stopping_line(tasks: usize) -> String {
    format!("serve: stopping; {tasks} task(s) will carry on at the next start")
}

/// Makes the first Ctrl-C or SIGTERM stop the loop gently and the second end the program at
/// once (exit 130). A gentle stop trips `cancel`: nothing new is started, the tasks in progress
/// are left as they are (see `Extras::stop` and `nk-serve`'s `ResumeFn`), and the line says how
/// many will carry on. If the loop has not stopped in ten seconds, the program exits anyway,
/// with the runs still resumable.
pub(crate) fn install_stop_signals(cancel: CancelToken, state_file: PathBuf) {
    let presses = AtomicU32::new(0);
    let handler = move || {
        if presses.fetch_add(1, Ordering::SeqCst) > 0 {
            std::process::exit(130);
        }
        stderr_line(&stopping_line(nk_serve::tasks_in_progress(&state_file)));
        cancel.cancel();
        std::thread::spawn(|| {
            std::thread::sleep(STOP_GRACE);
            stderr_line("serve: the loop did not stop in time; exiting. Runs in progress can still be resumed.");
            std::process::exit(1);
        });
    };
    // A handler can be set once per process; a second attempt keeps the first one.
    let _ = ctrlc::set_handler(handler);
}

/// The cheap parts of a refused or finished run's resume: what a log that already ended says.
fn summary_of_finished(events: &[nk_core::Event], path: &Path) -> Option<RunSummary> {
    let state = RunState::fold(events);
    let outcome = state.outcome.clone()?;
    let duration_ms = state.finished_at_ms.unwrap_or(0).saturating_sub(state.started_at_ms.unwrap_or(0));
    Some(RunSummary { run: events.first()?.run.clone(), outcome, duration_ms, cost_usd: state.cost_usd, attempts: state.attempts, log_path: path.to_path_buf() })
}

/// Carries on run `run` with the engine, as `nk resume` does, for the serve loop: the log is
/// reopened (a log another process is writing means the run is alive and is refused), the
/// engine resumes it with the task's reporter and gate, and a stop of the loop leaves it
/// resumable again. A run whose log already says it finished is not run again: its summary is
/// read from the log, so the task can be closed in the usual way. `Err` when the run cannot be
/// carried on (no such run, no events, a writer already holds it, or the engine refuses: among
/// other things, a run whose log does not hold the exact mission, because the cleaner changed the
/// mission text or a check as the log stored them; the loop closes the task with that reason in
/// plain words, and the run is to be started again).
///
/// `history` is the task's Nanika link learning what the log already holds. The link of this
/// process has seen none of the run's events, so it is told all of them, once, before anything
/// else happens (the engine's first event of the carried-on run included): it then knows the
/// workspace's base commit and the place the run wrote down, and sends the place whole, even when
/// the process that wrote them died before Nanika was told. Telling it the same place twice is
/// harmless.
pub(crate) fn resume_run(places: &Places, options: &WireOptions, extras: Extras, run: &str, history: &HistoryFn, cancel: &CancelToken) -> Outcome<RunSummary> {
    let path = crate::runs::resolve_run(&places.runs_dir, run)?;
    let log = RunLog::open(&path).map_err(|fault| {
        if fault.kind == FaultKind::Invalid && fault.message.contains("already has a writer") {
            Fault::invalid("another process is still writing its log, so it is still running")
        } else {
            Fault::new(fault.kind, format!("cannot reopen {}: {}", path.display(), fault.message))
        }
    })?;
    // The lock is ours now, so nothing else can add to the log while it is read.
    let events = read_events(&path).map_err(|fault| Fault::new(fault.kind, format!("cannot read {}: {}", path.display(), fault.message)))?;
    if events.is_empty() {
        return Err(Fault::invalid(format!("{} has no events", path.display())));
    }
    history(&events);
    if let Some(summary) = summary_of_finished(&events, &path) {
        return Ok(summary);
    }
    let marker = extras.marker.clone().filter(|_| !extras.no_upload);
    let stop = extras.stop.clone();
    let wired = wire_with(places, options, extras)?;
    for reporter in (wired.reporters)(&events) {
        log.add_reporter(reporter);
    }
    if let (Some(channel), Some(dir)) = (&marker, path.parent())
        && !crate::wiring::has_marker(dir)
    {
        leave_nika_marker(&path, channel);
    }
    stderr_line(&format!("run: {}", events[0].run));
    stderr_line(&format!("log: {}", path.display()));
    if let Some(line) = &wired.sandbox_line {
        stderr_line(line);
    }
    let mut sink: Arc<dyn EventSink> = Arc::new(log);
    if let Some(stop) = stop {
        sink = Arc::new(GentleSink { inner: sink, stop, held: wired.held.clone(), run: events[0].run.clone() });
    }
    // Only when the slot is empty: a stop finished beside another run in motion does not take its slot. Held, and
    // emptied only if it is still ours, while the carried-on run is in progress.
    // A stop that is being finished (its token is already cancelled once the log has been read: `history` cancels it)
    // starts no worker and needs no Ctrl-C target, so it never fills the slot, whatever is in it: a run that starts
    // beside it on the run's thread must find the slot as it was, and keep its own sink in it.
    let mine = if cancel.is_cancelled() { None } else { crate::wiring::fill_slot(&wired.slot, &sink).then(|| sink.clone()) };
    let _empty = crate::wiring::EmptyOnDrop::holding(wired.slot.clone(), mine);
    wired.engine.resume(&events, sink, path, cancel)
}

/// Whether run `run` has a log with at least one whole event in it, in `runs_dir`. The loop writes a run's id into
/// the task's entry before the engine is called, so a run can be named and have no log (or a log the engine had
/// not written its first event to, or whose first line is torn): such a run was never begun, and is started under
/// its id (`nk-log` takes up the folder of a run that never began); one that has an event is carried on.
pub(crate) fn run_has_log(runs_dir: &Path, run: &str) -> bool {
    if run.is_empty() || run.contains('/') {
        return false;
    }
    let log = runs_dir.join(run).join(nk_log::EVENTS_FILE);
    // At least one whole event. A log that cannot be read as events (damaged in the middle) did begin: it is
    // carried on, and the resume says why it cannot be.
    match nk_log::read_events(&log) {
        Ok(events) => !events.is_empty(),
        Err(_) => log.is_file(),
    }
}

/// What the engine is told about a task's run from what the loop told the runner: the repository
/// as Nanika names it, and the computer.
fn hint_from(place: &RunPlace) -> PlaceHint {
    PlaceHint { repository: place.repository.clone(), machine: place.machine.clone() }
}

/// The configuration of the one worker `nk serve` shares between the planner, triage and the
/// answerer. It is built the way a mission's workers are (the same wiring), so with the sandbox
/// on it holds the home folder and makes its hidden list again for every attempt: a file that
/// appears while the loop runs for days is hidden from these workers too, and a list that cannot
/// be made fails their attempt instead of leaving them a stale one. The runs and worktrees
/// folders are told to it as well, and so are the environment names let through. The second part
/// is warnings for the person (a `--readable` path that was not on the list).
pub(crate) fn serve_worker_config(places: &Places, sandbox: &SandboxSettings, home: Option<&Path>, cwd: Option<&Path>) -> Outcome<(WorkerConfig, Vec<String>)> {
    sandboxed_worker_config(places, sandbox, home, cwd)
}

/// `nk serve`: runs the loop in the foreground until Ctrl-C or SIGTERM, logging plain lines to
/// stderr. The first signal stops it gently (runs and tasks in progress are left to carry on at
/// the next start); a second ends it at once. Exit 0 after a clean stop, 2 when the settings are wrong, 1 when the loop cannot work
/// safely (for example its state file cannot be written, or the agent is not in Nanika).
pub(crate) fn run_serve(args: &ServeArgs, places: &Places) -> i32 {
    let (path, settings) = match load(args).and_then(|(path, settings)| settled(args, settings).map(|settings| (path, settings))) {
        Ok(loaded) => loaded,
        Err(code) => return code,
    };
    // The command line over the settings file over the environment, for the sandbox, the baseline, the reviews and the lists.
    // The five cost switches are the exception: the command line, then the environment, then the settings file (`CostFlags::resolve`).
    let sandbox = match args.sandbox.over(&settings.sandbox).resolve(&|name| std::env::var(name).ok()) {
        Ok(sandbox) => sandbox,
        Err(fault) => {
            stderr_line(&format!("nk: {}", fault.message));
            return EXIT_USAGE;
        }
    };
    // The loop's own sign-in (its settings file, the token file it names, its state file) is
    // hidden from every worker it starts, wherever the person keeps them.
    let sandbox = with_own_files(sandbox, &settings);
    // The planner, triage and the answerer share one worker, wired like a mission's workers.
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    let worker = match serve_worker_config(places, &sandbox, home.as_deref(), cwd.as_deref()) {
        Ok((config, notes)) => {
            for note in &notes {
                stderr_line(&format!("warning: {note}"));
            }
            Arc::new(ProcessWorker::new(config))
        }
        Err(fault) => {
            stderr_line(&format!("nk: {}", fault.message));
            return EXIT_USAGE;
        }
    };
    if let Some(parent) = settings.state_file.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        stderr_line(&format!("nk: cannot create the folder for the state file {}: {e}", settings.state_file.display()));
        return EXIT_FAILED;
    }

    let program = settings.nika_program.clone().unwrap_or_else(|| places.nika_bin.clone());
    let mut config = ServeConfig::new(program, settings.agent.clone(), settings.state_file.clone());
    config.server.clone_from(&settings.server);
    config.token.clone_from(&settings.token);
    config.allow.clone_from(&settings.allow);
    config.channel_repos = settings.channel_repos.iter().map(|(name, repo)| (name.clone(), repo.clone())).collect::<HashMap<_, _>>();
    config.poll_interval = settings.poll;
    // While a run goes on, a watcher asks Nanika whether a person pressed Stop on it.
    config.control_poll = settings.control_poll;
    config.upload = settings.upload;
    config.deliver = settings.deliver;
    config.deliver_wait = Duration::from_secs(settings.deliver_wait_hours * 3600);
    config.plans_ahead = settings.plans_ahead;
    config.rests_ahead = settings.rests_ahead;
    // How many runs are in motion at once. With more than one, a run that starts beside another first reads this Mac
    // (`nk_room`: memory pressure, free disk), as the room's own waiters do; with one the Mac is never read.
    config.runs_at_once = settings.runs_at_once;
    config.room = room_for(settings.runs_at_once);
    // The loop names a run in the task's entry before the engine makes its log: after a crash in between, a run
    // with no log is started under the id it was given, and one with a log is carried on.
    let logs_dir = places.runs_dir.clone();
    config.run_logged = Some(Arc::new(move |run: &str| run_has_log(&logs_dir, run)));
    config.screen = Some(SCREEN_INTERVAL);
    // The loop knows where the work happens: it asks Nanika where the channel's repository is on
    // this computer, says in each plan where the run will start and land, and tells Nanika what
    // this computer has. This computer's name is said in the plan when Nanika does not give one.
    config.places = true;
    config.machine = this_computer().map(|computer| computer.name);
    // The change of each run goes to the Nanika server with its events, read from the same
    // worktrees folder the engines below work in.
    config.patch_source = Some(patch_source(Arc::new(GitWorkspaces::new(places.worktrees_dir.clone()))));

    let runtime = settings.runtime;
    // One Jev client, shared by triage and by the tier choice for every mission.
    let jev = jev_for(&settings);
    if settings.triage {
        // Triage: the rules, then one quick read-only model call. Answers: one read-only
        // run on the work tier. Both use the same worker as the planner.
        let (triage_worker, quick_model, triage_jev) = (Arc::clone(&worker), policy(Some(runtime)).model(runtime, Tier::Quick), jev.clone());
        config.triage = Some(Arc::new(move |request: &TriageRequest, cancel: &CancelToken| {
            let mut request = request.clone();
            request.runtime = runtime;
            request.model.clone_from(&quick_model);
            triage_message(&request, triage_jev.as_deref(), triage_worker.as_ref(), cancel)
        }));
        let (answer_worker, work_model) = (Arc::clone(&worker), policy(Some(runtime)).model(runtime, Tier::Work));
        // The answerer is told what it is, and which channel it is in: the name is looked up
        // with its own `nika channels` call, so the loop's calls stay as they were.
        let (agent, names) = (settings.agent.clone(), NikaCli::new(config.nika_program.clone(), settings.server.clone(), settings.token.clone(), CHANNEL_LOOKUP_TIMEOUT));
        config.answer = Some(Arc::new(move |request: &AnswerRequest, cancel: &CancelToken| {
            let who = Who { agent: agent.clone(), channel: channel_name(&names, &request.channel) };
            answer_question(answer_worker.as_ref(), runtime, &work_model, request, &who, cancel)
        }));
    }

    let cancel = CancelToken::new();
    install_stop_signals(cancel.clone(), settings.state_file.clone());
    // With a remote.json the loop looks, once a minute, at a machine that has sat unused and stops it. A file that is wrong
    // is refused here, by name, before the loop starts. The look ends with the loop (when this goes away).
    let _idle_watch = match crate::remote::start_idle_watch(&|name| std::env::var(name).ok(), Arc::new(|line: &str| stderr_line(&format!("serve: {line}")))) {
        Ok(watch) => watch,
        Err(fault) => {
            stderr_line(&format!("nk: {}", fault_text(&fault)));
            return EXIT_USAGE;
        }
    };

    // The planner: nk-plan through the worker, asked read-only in the task's repo. The tier
    // follows the size triage gave the work (see `planner_tier`).
    let personas_dir = places.personas_dir.clone();
    let plan = move |ask: &PlanAsk, cancel: &CancelToken| -> Outcome<Plan> {
        let tier = planner_tier(ask.size);
        let mut request = ask.request.clone();
        request.runtime = runtime;
        request.tier = tier;
        request.model = policy(Some(runtime)).model(runtime, tier);
        request.personas = persona_names(&personas_dir);
        plan_mission(&request, worker.as_ref(), &PlanSink::new(), cancel)
    };

    // The runner: a fresh engine for each mission, with that task's Nanika reporter and gate.
    // The reporter is given every event of the run, its end included: the Nanika link built by
    // `nk-serve` does not announce the end (the loop's closing message does) but uploads it.
    let upload = settings.upload;
    let (places, options) = (
        places.clone(),
        WireOptions {
            runtime: Some(settings.runtime),
            ask: AskMode::None,
            nika_channel: None,
            budget_cents: settings.budget_cents,
            sandbox,
            quiet: false,
            verbose: false,
        },
    );
    // A run that is carried on after a restart goes through the same wiring: the engine's
    // `resume` with this task's reporter and gate. A stop of the loop leaves a run resumable. The
    // task's Nanika link is taught what the run's log already holds (`history`) before the run goes
    // on, so the place it tells Nanika is whole.
    let (resume_places, resume_options, resume_jev, resume_stop) = (places.clone(), options.clone(), jev.clone(), cancel.clone());
    config.resume = Some(Arc::new(move |run: &str, reporter: Arc<dyn Reporter>, gate: Arc<dyn HumanGate>, history: Arc<HistoryFn>, cancel: &CancelToken| {
        let extras = Extras {
            gate: Some(gate),
            reporters: vec![reporter],
            // A sink slot of this run's own: with more than one run in motion a slot they share would hand a run
            // the notes of another, and a run would be told another's sink is its own.
            slot: Some(SinkSlot::default()),
            jev: resume_jev.clone(),
            no_upload: !upload,
            stop: Some(resume_stop.clone()),
            marker: Some(SERVE_MARKER_CHANNEL.to_string()),
            place: PlaceHint::default(),
            room: RoomUse::NotHeld,
            wall_probe: None,
        };
        resume_run(&resume_places, &resume_options, extras, run, history.as_ref(), cancel)
    }));
    let stop = cancel.clone();
    // One way to build a mission's engine, told where the run happens: the loop's runner for a
    // task whose place it knows gets the repository and computer; the plain one gets none.
    let build = Arc::new(move |reporter: Arc<dyn Reporter>, gate: Arc<dyn HumanGate>, place: PlaceHint| -> Outcome<Arc<dyn MissionRunner>> {
        let extras = Extras {
            gate: Some(gate),
            reporters: vec![reporter],
            // A sink slot of this run's own, as for a run carried on above.
            slot: Some(SinkSlot::default()),
            jev: jev.clone(),
            no_upload: !upload,
            stop: Some(stop.clone()),
            marker: Some(SERVE_MARKER_CHANNEL.to_string()),
            place,
            room: RoomUse::NotHeld,
            wall_probe: None,
        };
        let wired = wire_with(&places, &options, extras)?;
        Ok(wired.runner)
    });
    let placed = Arc::clone(&build);
    config.placed_runner = Some(Arc::new(move |reporter: Arc<dyn Reporter>, gate: Arc<dyn HumanGate>, place: &RunPlace| placed(reporter, gate, hint_from(place))));
    let runner = move |reporter: Arc<dyn Reporter>, gate: Arc<dyn HumanGate>| -> Outcome<Arc<dyn MissionRunner>> { build(reporter, gate, PlaceHint::default()) };

    stderr_line(&format!("serve: settings from {}", path.display()));
    // Every line the loop gives is cleaned text (see `nk-serve`'s `Server::note`).
    let log = |line: &str| stderr_line(&format!("serve: {line}"));
    match serve(&config, &plan, &runner, &log, &cancel) {
        // `serve` returns `Ok` without a stop only when it was asked to drain (`nk serve drain`) and has nothing left to finish.
        Ok(()) if !cancel.is_cancelled() => {
            stderr_line("drained");
            EXIT_OK
        }
        Ok(()) => EXIT_OK,
        Err(fault) if nk_serve::is_another_loop(&fault) => {
            stderr_line(&format!("nk: {}", fault_text(&fault)));
            EXIT_ANOTHER_LOOP
        }
        Err(fault) => {
            stderr_line(&format!("nk: serve stopped: {}", fault_text(&fault)));
            EXIT_FAILED
        }
    }
}

fn fault_text(fault: &Fault) -> &str {
    &fault.message
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{AttemptResult, EventSink, Usage};
    use nk_engine::{Baseline, ReviewAccess};
    use std::sync::Mutex;

    /// A throwaway home with a settings file, and the repos and token files tests refer to.
    struct Home {
        dir: tempfile::TempDir,
    }

    impl Home {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }
        fn path(&self) -> &Path {
            self.dir.path()
        }
        fn repo(&self, name: &str) -> PathBuf {
            let repo = self.path().join(name);
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            repo
        }
        fn token_file(&self, mode: u32, text: &str) -> PathBuf {
            let file = self.path().join("crew.token");
            std::fs::write(&file, text).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            file
        }
        fn load(&self, json: &str) -> Result<Settings, Vec<String>> {
            let file = self.path().join("serve.json");
            std::fs::write(&file, json).unwrap();
            load_settings(&file, Some(self.path()))
        }
    }

    #[test]
    fn the_smallest_settings_file_names_only_the_agent_and_gets_the_defaults() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk-engine"}"#).unwrap();
        assert_eq!(s.agent, "nk-engine");
        assert_eq!((s.token.is_none(), s.allow.is_empty(), s.channel_repos.is_empty(), s.budget_cents), (true, true, true, None));
        assert_eq!(s.runtime, Runtime::Claude);
        assert_eq!(s.state_file, home.path().join(".alluka/engine/serve-state.json"));
        assert_eq!(s.poll, Duration::from_secs(5));
        assert_eq!(s.token_source, "none given: the nika program's own login is used");
        assert!(s.upload, "runs are uploaded unless the file says not");
        assert!(s.triage, "messages are triaged unless the file says not");
        assert_eq!(s.sandbox, SandboxFlags::default(), "nothing about the sandbox, baseline or reviews unless the file says");
        assert_eq!(s.settings_file, home.path().join("serve.json"));
        assert_eq!(s.token_file, None);
    }

    #[test]
    fn every_setting_is_read_and_tilde_and_hash_are_understood() {
        let home = Home::new();
        home.repo("code/sched");
        let token = home.token_file(0o600, "  secret-token \n");
        let json = format!(
            r##"{{
                "crew_program": "~/bin/crew", "server": "http://127.0.0.1:7777", "agent": "@nk-engine",
                "token_file": "{}", "allow": ["joan", "@ana"], "channels": {{"#sched": "~/code/sched", "dev": "{}"}},
                "budget": 5, "runtime": "codex", "state_file": "~/state.json", "poll_seconds": 2, "upload": false
            }}"##,
            token.display(),
            home.path().join("code/sched").display()
        );
        let s = home.load(&json).unwrap();
        assert_eq!(s.nika_program, Some(home.path().join("bin/crew")), "a settings file written before the rename still names its program");
        assert_eq!(s.server.as_deref(), Some("http://127.0.0.1:7777"));
        assert_eq!(s.agent, "nk-engine", "a leading @ is dropped");
        assert_eq!(s.token.as_deref(), Some("secret-token"), "the token file's text is trimmed");
        assert_eq!(s.token_file, Some(token), "the file the token came from is kept, for the hidden list");
        assert_eq!(s.allow, ["joan", "ana"]);
        assert_eq!(s.channel_repos.keys().collect::<Vec<_>>(), ["dev", "sched"], "# is dropped from channel names");
        assert_eq!(s.channel_repos["sched"], home.path().join("code/sched"));
        assert_eq!((s.budget_cents, s.runtime, s.poll), (Some(500), Runtime::Codex, Duration::from_secs(2)));
        assert_eq!(s.state_file, home.path().join("state.json"));
        assert!(s.token_source.contains("crew.token") && !s.token_source.contains("secret"), "{}", s.token_source);
        assert!(!s.upload, "\"upload\": false turns the upload off");
    }

    #[test]
    fn the_nika_program_key_is_read_and_says_it_was_the_one_read() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "nika_program": "~/bin/nika"}"#).unwrap();
        assert_eq!(s.nika_program, Some(home.path().join("bin/nika")));
        assert_eq!(s.nika_program_key, Some("nika_program"));
    }

    #[test]
    fn the_old_crew_program_key_is_still_read_when_it_is_alone_and_says_it_was_the_one_read() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "crew_program": "~/bin/crew"}"#).unwrap();
        assert_eq!(s.nika_program, Some(home.path().join("bin/crew")));
        assert_eq!(s.nika_program_key, Some("crew_program"));
    }

    #[test]
    fn the_new_key_wins_when_both_keys_are_there() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "crew_program": "~/bin/crew", "nika_program": "~/bin/nika"}"#).unwrap();
        assert_eq!(s.nika_program, Some(home.path().join("bin/nika")), "the new key wins, whatever order they are written in");
        assert_eq!(s.nika_program_key, Some("nika_program"));
        let s = home.load(r#"{"agent": "nk", "nika_program": "~/bin/nika", "crew_program": "~/bin/crew"}"#).unwrap();
        assert_eq!(s.nika_program, Some(home.path().join("bin/nika")));
    }

    #[test]
    fn with_neither_key_no_program_is_set_and_no_key_is_named() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk"}"#).unwrap();
        assert_eq!((s.nika_program, s.nika_program_key), (None, None));
    }

    #[test]
    fn describe_names_the_key_the_program_was_read_from() {
        let home = Home::new();
        let program = Path::new("/bin/nika");
        let new = home.load(r#"{"agent": "nk", "nika_program": "/bin/nika"}"#).unwrap();
        let line = describe(&new, program).into_iter().find(|l| l.starts_with("nika program:")).unwrap();
        assert_eq!(line, "nika program: /bin/nika (the \"nika_program\" setting)");
        let old = home.load(r#"{"agent": "nk", "crew_program": "/bin/nika"}"#).unwrap();
        let line = describe(&old, program).into_iter().find(|l| l.starts_with("nika program:")).unwrap();
        assert_eq!(line, "nika program: /bin/nika (the old \"crew_program\" setting: rename it to \"nika_program\")");
        let none = home.load(r#"{"agent": "nk"}"#).unwrap();
        let line = describe(&none, program).into_iter().find(|l| l.starts_with("nika program:")).unwrap();
        assert_eq!(line, "nika program: /bin/nika (no setting: NK_NIKA_BIN, else NK_CREW_BIN, else nika)");
    }

    #[test]
    fn upload_must_be_true_or_false() {
        let home = Home::new();
        assert!(home.load(r#"{"agent": "nk", "upload": true}"#).unwrap().upload);
        assert!(!home.load(r#"{"agent": "nk", "upload": false}"#).unwrap().upload);
        let why = home.load(r#"{"agent": "nk", "upload": "no"}"#).unwrap_err();
        assert!(why[0].contains("is not valid"), "{why:?}");
    }

    #[test]
    fn the_sandbox_and_baseline_keys_are_read_with_tilde_expanded() {
        let home = Home::new();
        let s = home
            .load(r#"{"agent": "nk", "sandbox": "off", "writable": ["~/build", "/cache"], "readable": ["~/.config/gh"], "baseline": "require"}"#)
            .unwrap();
        assert_eq!(s.sandbox.mode, Some(false));
        assert_eq!(s.sandbox.writable, [home.path().join("build"), PathBuf::from("/cache")]);
        assert_eq!(s.sandbox.readable, [home.path().join(".config/gh")]);
        assert_eq!(s.sandbox.baseline, Some(Baseline::Require));
        assert_eq!(home.load(r#"{"agent": "nk", "sandbox": "ON", "baseline": "Off"}"#).unwrap().sandbox.mode, Some(true));
    }

    #[test]
    fn the_hide_key_is_read_with_tilde_expanded_an_empty_path_is_a_problem_and_absent_means_none() {
        let home = Home::new();
        assert!(home.load(r#"{"agent": "nk"}"#).unwrap().sandbox.hide.is_empty());
        let s = home.load(r#"{"agent": "nk", "hide": ["~/.secrets/x", "/etc/other"]}"#).unwrap();
        assert_eq!(s.sandbox.hide, [home.path().join(".secrets/x"), PathBuf::from("/etc/other")]);
        let problems = home.load(r#"{"agent": "nk", "hide": ["/a", " "]}"#).unwrap_err();
        assert_eq!(problems, ["\"hide\" has an empty path"]);
        let wrong_type = home.load(r#"{"agent": "nk", "hide": "/a"}"#).unwrap_err();
        assert!(wrong_type[0].contains("is not valid"), "a list is required: {wrong_type:?}");
    }

    #[test]
    fn the_pass_env_key_is_read_trimmed_without_repeats_and_absent_means_none() {
        let home = Home::new();
        assert!(home.load(r#"{"agent": "nk"}"#).unwrap().sandbox.pass_env.is_empty());
        let s = home.load(r#"{"agent": "nk", "pass_env": ["GH_TOKEN", " AWS_PROFILE ", "GH_TOKEN"]}"#).unwrap();
        assert_eq!(s.sandbox.pass_env, ["GH_TOKEN", "AWS_PROFILE"]);
        let wrong_type = home.load(r#"{"agent": "nk", "pass_env": "GH_TOKEN"}"#).unwrap_err();
        assert!(wrong_type[0].contains("is not valid"), "a list is required: {wrong_type:?}");
    }

    #[test]
    fn a_bad_pass_env_name_is_reported_with_the_other_problems_and_never_repeated_even_in_part() {
        let home = Home::new();
        let problems = home
            .load(r#"{"agent": "nk", "pass_env": ["GH_TOKEN", "", "  ", "TWO WORDS", "NAME=hunter2", "A:B", "https://user:pw@host=x"], "budget": 0}"#)
            .unwrap_err();
        let all = problems.join("\n");
        assert_eq!(problems.len(), 7, "six bad names and the budget: {problems:?}");
        assert!(all.contains("\"pass_env\" needs a variable name") && all.contains("\"pass_env\" has a space in it"), "{all}");
        assert!(all.contains("\"pass_env\" has an `=` in it") && all.contains("\"pass_env\" has a `:` in it"), "{all}");
        for piece in ["hunter2", "NAME=", "https", "user:pw", "pw@host"] {
            assert!(!all.contains(piece), "`{piece}` was repeated: {all}");
        }
    }

    #[test]
    fn the_pass_env_names_of_the_command_line_and_the_file_are_added_together_then_nk_pass_env() {
        let home = Home::new();
        let file = home.load(r#"{"agent": "nk", "pass_env": ["FROM_FILE", "SHARED"]}"#).unwrap().sandbox;
        let flags = SandboxFlags { pass_env: vec!["SHARED".to_string(), "FROM_FLAG".to_string()], ..SandboxFlags::default() };
        let settled = flags.over(&file).resolve(&|name| (name == "NK_PASS_ENV").then(|| "FROM_ENV:FROM_FILE".to_string())).unwrap();
        assert_eq!(settled.pass_env, ["SHARED", "FROM_FLAG", "FROM_FILE", "FROM_ENV"]);
    }

    #[test]
    fn the_check_says_whether_questions_name_their_run() {
        assert_eq!(run_flag_row(true), "questions:    questions name their run (the delivery question and the release question carry --run)");
        assert_eq!(run_flag_row(false), "questions:    this nika does not take --run: questions do not name their run");
    }

    #[test]
    fn runs_at_once_is_one_unless_the_file_says_and_the_file_refuses_0_5_and_two_by_name() {
        let home = Home::new();
        assert_eq!(home.load(r#"{"agent": "nk"}"#).unwrap().runs_at_once, 1, "one run at a time unless the file says");
        assert_eq!(home.load(r#"{"agent": "nk", "runs_at_once": 1}"#).unwrap().runs_at_once, 1);
        assert_eq!(home.load(r#"{"agent": "nk", "runs_at_once": 3}"#).unwrap().runs_at_once, 3);
        assert_eq!(home.load(r#"{"agent": "nk", "runs_at_once": "4"}"#).unwrap().runs_at_once, 4, "a number written as words is a number");
        for (written, shown) in [("0", "0"), ("5", "5"), ("\"two\"", "two"), ("-1", "-1"), ("2.5", "2.5"), ("[1]", "[1]")] {
            let problems = home.load(&format!(r#"{{"agent": "nk", "runs_at_once": {written}}}"#)).unwrap_err();
            assert_eq!(problems, [format!("\"runs_at_once\" must be a number from 1 to 4, not `{shown}`")], "{written} is refused, by name");
        }
    }

    #[test]
    fn the_room_is_read_only_when_the_loop_keeps_more_than_one_run_in_motion() {
        assert!(room_for(1).is_none(), "with one place the Mac is never read: no room is given to the loop");
        assert!(room_for(2).is_some() && room_for(4).is_some());
    }

    #[test]
    fn runs_at_once_is_settled_by_the_flag_then_the_variable_then_the_file_and_a_bad_one_names_where_it_came_from() {
        let none = |_: &str| None;
        let with = |value: &'static str| move |name: &str| (name == "NK_RUNS_AT_ONCE").then(|| value.to_string());
        assert_eq!(resolve_runs_at_once(None, 1, &none), Ok(1), "the default");
        assert_eq!(resolve_runs_at_once(None, 2, &none), Ok(2), "the file");
        assert_eq!(resolve_runs_at_once(None, 2, &with("3")), Ok(3), "the variable over the file");
        assert_eq!(resolve_runs_at_once(Some("4"), 2, &with("3")), Ok(4), "the flag over the variable");
        assert_eq!(resolve_runs_at_once(None, 2, &with("  ")), Ok(2), "a variable that says nothing says nothing");
        assert_eq!(resolve_runs_at_once(Some("0"), 1, &none), Err("--runs-at-once must be a number from 1 to 4, not `0`".to_string()));
        assert_eq!(resolve_runs_at_once(None, 1, &with("5")), Err("NK_RUNS_AT_ONCE must be a number from 1 to 4, not `5`".to_string()));
        assert_eq!(resolve_runs_at_once(None, 1, &with("two")), Err("NK_RUNS_AT_ONCE must be a number from 1 to 4, not `two`".to_string()));
        assert_eq!(resolve_runs_at_once(Some("2"), 1, &with("two")), Ok(2), "a flag settles it whole: the variable is not read");
        // The loop refuses to start on a setting it was given wrong.
        let home = Home::new();
        let settings = home.load(r#"{"agent": "nk"}"#).unwrap();
        let args = ServeArgs { config: None, check: false, sandbox: SandboxFlags::default(), runs_at_once: Some("two".to_string()) };
        assert_eq!(settled(&args, settings.clone()).map(|s| s.runs_at_once), Err(EXIT_USAGE));
        let args = ServeArgs { runs_at_once: Some("3".to_string()), ..args };
        assert_eq!(settled(&args, settings).map(|s| s.runs_at_once), Ok(3));
    }

    #[test]
    fn serve_check_says_how_many_runs_go_at_once_and_with_one_it_says_what_it_always_said() {
        let home = Home::new();
        let one = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(one.contains("runs:         one run at a time, beside the loop;"), "{one}");
        let three = describe(&home.load(r#"{"agent": "nk", "runs_at_once": 3}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(three.contains("runs:         up to 3 runs at once, each on a thread of its own beside the loop"), "{three}");
        assert!(three.contains("memory pressure") && three.contains("the screen lists the queue"), "{three}");
    }

    #[test]
    fn plans_ahead_is_three_unless_the_file_says_it_is_at_least_one_and_serve_check_says_it() {
        let home = Home::new();
        assert_eq!(home.load(r#"{"agent": "nk"}"#).unwrap().plans_ahead, 3, "three plans may wait for an answer unless the file says");
        assert_eq!(home.load(r#"{"agent": "nk", "plans_ahead": 5}"#).unwrap().plans_ahead, 5);
        assert_eq!(home.load(r#"{"agent": "nk", "plans_ahead": 0}"#).unwrap_err(), ["\"plans_ahead\" must be at least 1"]);
        assert!(home.load(r#"{"agent": "nk", "plans_ahead": "many"}"#).unwrap_err()[0].contains("is not valid"));
        let said = describe(&home.load(r#"{"agent": "nk", "plans_ahead": 2}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(said.contains("plans ahead:  2; up to 2 plan(s) may wait for an answer at once"), "`nk serve check` says how many plans may wait: {said}");
        assert!(describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n").contains("plans ahead:  3;"));
    }

    #[test]
    fn rests_ahead_is_three_unless_the_file_says_zero_turns_it_off_and_serve_check_says_it() {
        let home = Home::new();
        assert_eq!(home.load(r#"{"agent": "nk"}"#).unwrap().rests_ahead, 3, "three runs may rest on a question unless the file says");
        assert_eq!(home.load(r#"{"agent": "nk", "rests_ahead": 5}"#).unwrap().rests_ahead, 5);
        assert_eq!(home.load(r#"{"agent": "nk", "rests_ahead": 0}"#).unwrap().rests_ahead, 0, "never less than 0, and 0 is allowed: it turns the whole of it off");
        assert!(home.load(r#"{"agent": "nk", "rests_ahead": "many"}"#).unwrap_err()[0].contains("is not valid"));
        let on = describe(&home.load(r#"{"agent": "nk", "rests_ahead": 2}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(on.contains("rests:        a run that asks rests (at most 2 at once)"), "`nk serve check` says it: {on}");
        let default = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(default.contains("a run that asks rests (at most 3 at once)"), "{default}");
        let off = describe(&home.load(r#"{"agent": "nk", "rests_ahead": 0}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(off.contains("rests:        off; a run that asks a person waits in place for the answer"), "{off}");
    }

    #[test]
    fn a_run_has_a_log_only_when_its_log_file_has_an_event_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let run = |name: &str, contents: Option<&str>| {
            if let Some(contents) = contents {
                std::fs::create_dir_all(dir.path().join(name)).unwrap();
                std::fs::write(dir.path().join(name).join("events.jsonl"), contents).unwrap();
            }
            run_has_log(dir.path(), name)
        };
        assert!(!run("run_none", None), "named, and the engine never made a log");
        assert!(!run("run_empty", Some("")), "a log with no event in it was never begun");
        let event = serde_json::to_string(&nk_core::Event {
            seq: 1,
            at_ms: 5,
            run: nk_core::RunId::from("run_begun"),
            phase: None,
            attempt: None,
            kind: nk_core::EventKind::Note { level: nk_core::Level::Info, message: "x".into() },
        })
        .unwrap();
        assert!(run("run_begun", Some(&format!("{event}\n"))), "a log with a whole event is carried on");
        assert!(!run("run_torn", Some(&event[..event.len() / 2])), "a log whose only line is torn was never begun");
        assert!(!run("run_torn_after", Some("")), "(an empty one again, for the order of the checks)");
        assert!(!run_has_log(dir.path(), ""), "no name, no log");
        assert!(!run_has_log(dir.path(), "../run_begun"), "a name is not a path");
    }

    #[test]
    fn serve_check_says_that_one_run_goes_at_a_time_beside_the_loop() {
        let home = Home::new();
        let said = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(said.contains("runs:         one run at a time, beside the loop"), "`nk serve check` says where a run goes on: {said}");
    }

    #[test]
    fn the_loop_row_of_serve_check_says_who_holds_the_lock_or_that_nobody_does() {
        let lock = Path::new("/s/serve-state.json.lock");
        let free = loop_line(nk_serve::Holder::Free, lock);
        assert!(free.starts_with("loop:") && free.contains("no loop holds /s/serve-state.json.lock") && free.contains("a loop started now would serve"), "{free}");
        let held = loop_line(nk_serve::Holder::Held(Some(4242)), lock);
        assert!(held.contains("another loop is serving this world: process id 4242 holds /s/serve-state.json.lock"), "{held}");
        let unnamed = loop_line(nk_serve::Holder::Held(None), lock);
        assert!(unnamed.contains("another loop is serving this world: it holds"), "{unnamed}");
        assert!(loop_line(nk_serve::Holder::Unknown, lock).contains("cannot tell whether a loop holds"));
    }

    #[test]
    fn describe_shows_a_pass_env_line_only_when_there_are_names_and_never_a_value() {
        let home = Home::new();
        let bare = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(!bare.contains("pass_env:"), "{bare}");
        let set = describe(&home.load(r#"{"agent": "nk", "pass_env": ["GH_TOKEN", "AWS_PROFILE"]}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(set.contains("pass_env:     GH_TOKEN, AWS_PROFILE;"), "{set}");
    }

    #[test]
    fn the_deliver_key_is_ask_unless_the_file_says_never_or_patch_and_a_bad_word_is_reported() {
        let home = Home::new();
        assert_eq!(home.load(r#"{"agent": "nk"}"#).unwrap().deliver, DeliverSetting::Ask);
        assert_eq!(home.load(r#"{"agent": "nk", "deliver": "ask"}"#).unwrap().deliver, DeliverSetting::Ask);
        assert_eq!(home.load(r#"{"agent": "nk", "deliver": "Never"}"#).unwrap().deliver, DeliverSetting::Never);
        assert_eq!(home.load(r#"{"agent": "nk", "deliver": "patch"}"#).unwrap().deliver, DeliverSetting::Patch);
        let problems = home.load(r#"{"agent": "nk", "deliver": "merge"}"#).unwrap_err();
        assert_eq!(problems, ["\"deliver\" must be ask, never or patch, not `merge`"]);
        let said = describe(&home.load(r#"{"agent": "nk", "deliver": "never"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(said.contains("deliver:      never; an accepted run's change stays on its branch"), "{said}");
    }

    #[test]
    fn the_triage_key_is_on_unless_the_file_says_off_and_a_bad_word_is_reported() {
        let home = Home::new();
        assert!(home.load(r#"{"agent": "nk"}"#).unwrap().triage);
        assert!(home.load(r#"{"agent": "nk", "triage": "on"}"#).unwrap().triage);
        assert!(!home.load(r#"{"agent": "nk", "triage": "off"}"#).unwrap().triage);
        assert!(!home.load(r#"{"agent": "nk", "triage": "OFF"}"#).unwrap().triage);
        let problems = home.load(r#"{"agent": "nk", "triage": "maybe"}"#).unwrap_err();
        assert_eq!(problems, ["\"triage\" must be on or off, not `maybe`"]);
        let wrong_type = home.load(r#"{"agent": "nk", "triage": false}"#).unwrap_err();
        assert!(wrong_type[0].contains("is not valid"), "{wrong_type:?}");
    }

    #[test]
    fn describe_says_whether_triage_is_on() {
        let home = Home::new();
        let on = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(on.contains("triage:       on; a greeting is answered at once, a question is answered without a plan, only work is planned"), "{on}");
        let off = describe(&home.load(r#"{"agent": "nk", "triage": "off"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(off.contains("triage:       off; every message is planned as work"), "{off}");
    }

    #[test]
    fn the_reviews_key_is_read_and_a_bad_word_is_reported_with_the_other_problems() {
        let home = Home::new();
        assert_eq!(home.load(r#"{"agent": "nk", "reviews": "read-only"}"#).unwrap().sandbox.reviews, Some(ReviewAccess::ReadOnly));
        assert_eq!(home.load(r#"{"agent": "nk", "reviews": "RUN"}"#).unwrap().sandbox.reviews, Some(ReviewAccess::MayRun));
        assert_eq!(home.load(r#"{"agent": "nk"}"#).unwrap().sandbox.reviews, None);
        let problems = home.load(r#"{"agent": "nk", "reviews": "readonly", "budget": 0}"#).unwrap_err();
        let all = problems.join("\n");
        assert!(all.contains("\"reviews\" must be read-only or run, not `readonly`"), "{all}");
        assert_eq!(problems.len(), 2, "{problems:?}");
        let wrong_type = home.load(r#"{"agent": "nk", "reviews": true}"#).unwrap_err();
        assert!(wrong_type[0].contains("is not valid"), "{wrong_type:?}");
    }

    #[test]
    fn reviews_that_may_run_are_refused_in_the_file_when_it_also_turns_the_sandbox_off() {
        let home = Home::new();
        let problems = home.load(r#"{"agent": "nk", "sandbox": "off", "reviews": "run"}"#).unwrap_err();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("\"reviews\": \"run\" needs \"sandbox\": \"on\"") && problems[0].contains("must be confined"), "{problems:?}");
        assert!(home.load(r#"{"agent": "nk", "sandbox": "off", "reviews": "read-only"}"#).is_ok());
        assert!(home.load(r#"{"agent": "nk", "sandbox": "on", "reviews": "run"}"#).is_ok());
        assert!(home.load(r#"{"agent": "nk", "sandbox": "off"}"#).is_ok(), "no word about reviews: they follow the sandbox and stay read-only");
    }

    #[test]
    fn bad_sandbox_and_baseline_keys_are_reported_together_with_the_other_problems() {
        let home = Home::new();
        let problems = home.load(r#"{"agent": "nk", "sandbox": "maybe", "baseline": "strict", "writable": ["/a", " "], "readable": [""]}"#).unwrap_err();
        let all = problems.join("\n");
        assert!(all.contains("\"sandbox\" must be on or off, not `maybe`"), "{all}");
        assert!(all.contains("\"baseline\" must be off, record, require or proof, not `strict`"), "{all}");
        assert!(all.contains("\"writable\" has an empty path") && all.contains("\"readable\" has an empty path"), "{all}");
        assert_eq!(problems.len(), 4, "{problems:?}");
        let wrong_type = home.load(r#"{"agent": "nk", "sandbox": true}"#).unwrap_err();
        assert!(wrong_type[0].contains("is not valid"), "{wrong_type:?}");
    }

    #[test]
    fn the_command_line_beats_the_file_which_beats_the_environment() {
        let home = Home::new();
        let file = home.load(r#"{"agent": "nk", "sandbox": "off", "baseline": "require", "writable": ["/file"]}"#).unwrap().sandbox;
        let flags = SandboxFlags { mode: Some(true), ..SandboxFlags::default() };
        let settled = flags
            .over(&file)
            .resolve(&|name| match name {
                "NK_BASELINE" => Some("off".to_string()),
                "NK_WRITABLE_DIRS" => Some("/env".to_string()),
                "NK_READABLE" => Some("/env-readable".to_string()),
                _ => None,
            })
            .unwrap();
        assert!(settled.on, "the flag beat the file's off");
        assert_eq!(settled.baseline, Baseline::Require, "the file beat the variable");
        assert_eq!(settled.writable, [PathBuf::from("/file")]);
        assert_eq!(settled.readable, [PathBuf::from("/env-readable")], "neither named it, so the variable counts");
    }

    #[test]
    fn the_reviews_word_follows_the_same_order_command_line_then_file_then_variable() {
        let home = Home::new();
        let file = home.load(r#"{"agent": "nk", "reviews": "read-only"}"#).unwrap().sandbox;
        let env_run = |name: &str| (name == "NK_REVIEWS").then(|| "run".to_string());
        let from_file = SandboxFlags::default().over(&file).resolve(&env_run).unwrap();
        assert_eq!(from_file.reviews, ReviewAccess::ReadOnly, "the file beat the variable");
        let flag = SandboxFlags { reviews: Some(ReviewAccess::MayRun), ..SandboxFlags::default() };
        assert_eq!(flag.over(&file).resolve(&|_| None).unwrap().reviews, ReviewAccess::MayRun, "the flag beat the file");
        let empty = home.load(r#"{"agent": "nk"}"#).unwrap().sandbox;
        assert_eq!(SandboxFlags::default().over(&empty).resolve(&env_run).unwrap().reviews, ReviewAccess::MayRun, "nothing in the file, so the variable counts");
    }

    #[test]
    fn an_unreadable_invalid_or_misspelt_file_is_one_plain_problem() {
        let home = Home::new();
        let missing = load_settings(&home.path().join("nope.json"), Some(home.path())).unwrap_err();
        assert!(missing[0].contains("cannot be read") && missing[0].contains("nope.json"), "{missing:?}");
        let broken = home.load("{ not json").unwrap_err();
        assert!(broken[0].contains("is not valid"), "{broken:?}");
        let typo = home.load(r#"{"agent": "nk", "alow": ["x"]}"#).unwrap_err();
        assert!(typo[0].contains("unknown field `alow`"), "{typo:?}");
    }

    #[test]
    fn a_missing_or_empty_agent_is_refused() {
        let home = Home::new();
        for json in ["{}", r#"{"agent": ""}"#, r#"{"agent": "@"}"#, r#"{"agent": "  "}"#] {
            let problems = home.load(json).unwrap_err();
            assert!(problems[0].contains("\"agent\" is missing"), "{json}: {problems:?}");
        }
    }

    #[test]
    fn a_token_file_that_other_people_can_read_is_refused_and_the_fix_is_given() {
        let home = Home::new();
        for mode in [0o644, 0o640, 0o604, 0o660, 0o666] {
            let file = home.token_file(mode, "tok");
            let problems = home.load(&format!(r#"{{"agent": "nk", "token_file": "{}"}}"#, file.display())).unwrap_err();
            assert_eq!(problems.len(), 1, "{mode:o}: {problems:?}");
            assert!(problems[0].contains("can be read by other people") && problems[0].contains(&format!("{mode:03o}")), "{problems:?}");
            assert!(problems[0].contains(&format!("chmod 600 {}", file.display())), "{problems:?}");
        }
        for mode in [0o600, 0o400] {
            let file = home.token_file(mode, "tok");
            assert!(home.load(&format!(r#"{{"agent": "nk", "token_file": "{}"}}"#, file.display())).is_ok(), "{mode:o}");
        }
    }

    #[test]
    fn a_missing_empty_or_doubled_token_is_refused() {
        let home = Home::new();
        let gone = home.load(r#"{"agent": "nk", "token_file": "~/nope.token"}"#).unwrap_err();
        assert!(gone[0].contains("cannot be read"), "{gone:?}");
        let empty_file = home.token_file(0o600, "  \n");
        let empty = home.load(&format!(r#"{{"agent": "nk", "token_file": "{}"}}"#, empty_file.display())).unwrap_err();
        assert!(empty[0].contains("is empty"), "{empty:?}");
        let blank = home.load(r#"{"agent": "nk", "token": " "}"#).unwrap_err();
        assert!(blank[0].contains("\"token\" is empty"), "{blank:?}");
        let both = home.load(&format!(r#"{{"agent": "nk", "token": "x", "token_file": "{}"}}"#, empty_file.display())).unwrap_err();
        assert!(both[0].contains("either \"token\" or \"token_file\""), "{both:?}");
        let inline = home.load(r#"{"agent": "nk", "token": "abc"}"#).unwrap();
        assert_eq!(inline.token.as_deref(), Some("abc"));
    }

    #[test]
    fn channel_repos_must_be_absolute_git_repositories() {
        let home = Home::new();
        let plain = home.path().join("plain-folder");
        std::fs::create_dir_all(&plain).unwrap();
        let problems = home
            .load(&format!(
                r##"{{"agent": "nk", "channels": {{"#a": "relative/path", "#b": "{}", "#c": "/no/such/folder", "#": "{}"}}}}"##,
                plain.display(),
                plain.display()
            ))
            .unwrap_err();
        let all = problems.join("\n");
        assert!(all.contains("the repo for channel #a is \"relative/path\"; give an absolute path"), "{all}");
        assert!(all.contains("channel #b") && all.contains("is not a git repository"), "{all}");
        assert!(all.contains("channel #c") && all.contains("/no/such/folder"), "{all}");
        assert!(all.contains("empty channel name"), "{all}");
    }

    #[test]
    fn budget_runtime_allow_and_poll_are_checked_and_every_problem_is_reported_together() {
        let home = Home::new();
        let problems = home
            .load(r#"{"agent": "nk", "budget": 0, "runtime": "gpt", "allow": ["joan", " "], "poll_seconds": 0}"#)
            .unwrap_err();
        let all = problems.join("\n");
        assert!(all.contains("\"budget\" is not a positive amount of dollars"), "{all}");
        assert!(all.contains("\"runtime\" must be \"claude\" or \"codex\", not \"gpt\""), "{all}");
        assert!(all.contains("\"allow\" has an empty name"), "{all}");
        assert!(all.contains("\"poll_seconds\" must be at least 1"), "{all}");
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(home.load(r#"{"agent": "nk", "budget": -1}"#).is_err());
        assert_eq!(home.load(r#"{"agent": "nk", "budget": 0.5}"#).unwrap().budget_cents, Some(50));
    }

    #[test]
    fn the_default_settings_file_is_found_from_the_flag_then_the_variable_then_home() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
        };
        assert_eq!(config_path(Some(Path::new("/flag.json")), &env(&[("NK_SERVE_CONFIG", "/env.json")])), Ok(PathBuf::from("/flag.json")));
        assert_eq!(config_path(None, &env(&[("NK_SERVE_CONFIG", "/env.json"), ("HOME", "/h")])), Ok(PathBuf::from("/env.json")));
        assert_eq!(config_path(None, &env(&[("HOME", "/h")])), Ok(PathBuf::from("/h/.alluka/engine/serve.json")));
        assert_eq!(config_path(None, &env(&[("NK_SERVE_CONFIG", ""), ("HOME", "/h")])), Ok(PathBuf::from("/h/.alluka/engine/serve.json")));
        assert!(config_path(None, &env(&[])).unwrap_err().contains("HOME is not set"));
    }

    #[test]
    fn describe_lists_the_settings_and_never_the_token() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "token": "super-secret", "allow": ["joan"], "budget": 2.5}"#).unwrap();
        let text = describe(&s, Path::new("crew")).join("\n");
        assert!(text.contains("agent:        @nk") && text.contains("who may ask:  @joan") && text.contains("budget:       $2.50 per mission"), "{text}");
        assert!(text.contains("token:        the token in the settings file"), "{text}");
        assert!(text.contains("upload:       each run's events go to the Nanika server"), "{text}");
        assert!(!text.contains("super-secret") && !format!("{s:?}").contains("super-secret"));
        let bare = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(bare.contains("who may ask:  the agent's owner only") && bare.contains("channels:     none") && bare.contains("budget:       none"), "{bare}");
        let off = describe(&home.load(r#"{"agent": "nk", "upload": false}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(off.contains("upload:       off; only the thread messages are posted"), "{off}");
    }

    #[test]
    fn describe_says_the_sandbox_and_baseline_in_words_and_off_in_capitals() {
        let home = Home::new();
        let bare = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(bare.contains("sandbox:      on, unless --sandbox or NK_SANDBOX says otherwise"), "{bare}");
        assert!(bare.contains("baseline:     record, unless --baseline or NK_BASELINE says otherwise"), "{bare}");
        assert!(!bare.contains("writable:") && !bare.contains("readable:"), "{bare}");
        let set = describe(
            &home.load(r#"{"agent": "nk", "sandbox": "off", "writable": ["/cache"], "readable": ["/h/.config/gh"], "baseline": "require"}"#).unwrap(),
            Path::new("crew"),
        )
        .join("\n");
        assert!(set.contains("sandbox:      OFF (writing workers can change and read anything you can)"), "{set}");
        assert!(set.contains("writable:     /cache") && set.contains("readable:     /h/.config/gh"), "{set}");
        assert!(set.contains("baseline:     require; a phase whose checks all pass before any work fails"), "{set}");
        let on = describe(&home.load(r#"{"agent": "nk", "sandbox": "on", "baseline": "off"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(on.contains("sandbox:      on\n") && on.contains("baseline:     off; checks are not run before the work"), "{on}");
    }

    #[test]
    fn the_cost_keys_are_read_and_the_variable_is_put_over_the_file_and_the_flag_over_both() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "terse": "on", "lean_code": "off", "effort": "high", "carry_chars": 700, "resume_retry": "on"}"#).unwrap();
        let file = &s.sandbox.cost_file;
        assert_eq!(
            (file.terse, file.lean_code, file.effort, file.carry_chars, file.resume_retry),
            (Some(true), Some(false), Some(Some(Effort::High)), Some(700), Some(true))
        );
        assert_eq!(s.sandbox.cost, CostFlags::default(), "what the file says is not what the command line said");
        // A number may also be written as text.
        assert_eq!(home.load(r#"{"agent": "nk", "carry_chars": "300"}"#).unwrap().sandbox.cost_file.carry_chars, Some(300));
        // The order is flag, variable, file, default.
        let resolve = |flags: SandboxFlags, env: &[(&str, &str)]| {
            let owned: Vec<(String, String)> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            flags.over(&s.sandbox).resolve(&move |name| owned.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())).unwrap().cost
        };
        let from_file = resolve(SandboxFlags::default(), &[]);
        assert_eq!((from_file.terse, from_file.effort, from_file.carry_chars, from_file.resume_retry), (true, Some(Effort::High), 700, true));
        let from_env = resolve(SandboxFlags::default(), &[("NK_TERSE", "off"), ("NK_CARRY_CHARS", "500")]);
        assert_eq!((from_env.terse, from_env.carry_chars, from_env.effort), (false, 500, Some(Effort::High)), "the variable over the file");
        let flag = SandboxFlags { cost: CostFlags { terse: Some(true), effort: Some(None), ..CostFlags::default() }, ..SandboxFlags::default() };
        let from_flag = resolve(flag, &[("NK_TERSE", "off"), ("NK_EFFORT", "low")]);
        assert_eq!((from_flag.terse, from_flag.effort), (true, None), "the flag over the variable and the file");
        // Nothing in the file: every switch is at its default.
        let bare = home.load(r#"{"agent": "nk"}"#).unwrap();
        assert_eq!(bare.sandbox.cost_file, CostFlags::default());
    }

    #[test]
    fn serve_check_says_the_five_resolved_values_on_one_line_and_refuses_a_bad_variable() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "terse": "on", "carry_chars": 700}"#).unwrap();
        let none = |_: &str| None::<String>;
        let row = cost_row(&CostFlags::default(), &s.sandbox.cost_file, &none).unwrap();
        assert!(row.starts_with("cost:         terse on, lean-code off, effort default, carry-chars 700, resume-retry off"), "{row}");
        assert!(!row.contains('\n'));
        // The variable is over the file, the flag over both.
        let env = |name: &str| (name == "NK_TERSE").then(|| "off".to_string());
        assert!(cost_row(&CostFlags::default(), &s.sandbox.cost_file, &env).unwrap().contains("terse off,"));
        let flags = CostFlags { terse: Some(true), ..CostFlags::default() };
        assert!(cost_row(&flags, &s.sandbox.cost_file, &env).unwrap().contains("terse on,"));
        let bad = |name: &str| (name == "NK_EFFORT").then(|| "max".to_string());
        assert!(cost_row(&CostFlags::default(), &s.sandbox.cost_file, &bad).unwrap_err().message.starts_with("NK_EFFORT: must be default, low, medium or high"));
    }

    #[test]
    fn a_bad_cost_key_is_a_problem_that_names_the_key_and_the_allowed_values() {
        let home = Home::new();
        let problems = home
            .load(r#"{"agent": "nk", "terse": "yes", "lean_code": "maybe", "effort": "max", "carry_chars": 50, "resume_retry": "1"}"#)
            .unwrap_err()
            .join("\n");
        for said in [
            "\"terse\" must be on or off, not `yes`",
            "\"lean_code\" must be on or off, not `maybe`",
            "\"effort\" must be default, low, medium or high, not `max`",
            "\"carry_chars\" must be a number from 200 to 20000, not `50`",
            "\"resume_retry\" must be on or off, not `1`",
        ] {
            assert!(problems.contains(said), "{said}\n{problems}");
        }
        let odd = home.load(r#"{"agent": "nk", "carry_chars": [1]}"#).unwrap_err().join("\n");
        assert!(odd.contains("\"carry_chars\" must be a number from 200 to 20000"), "{odd}");
    }

    #[test]
    fn effort_flags_the_review_effort_key_is_read_ordered_like_the_others_and_a_bad_one_is_refused_by_name() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "effort": "low", "review_effort": "medium"}"#).unwrap();
        assert_eq!(s.sandbox.cost_file.review_effort, Some(Some(Effort::Medium)));
        assert_eq!(s.sandbox.cost_file.effort, Some(Some(Effort::Low)));
        let resolve = |flags: SandboxFlags, env: &[(&str, &str)]| {
            let owned: Vec<(String, String)> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            flags.over(&s.sandbox).resolve(&move |name| owned.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())).unwrap().cost
        };
        assert_eq!(resolve(SandboxFlags::default(), &[]).review_effort, Some(Effort::Medium), "the file");
        assert_eq!(resolve(SandboxFlags::default(), &[("NK_REVIEW_EFFORT", "high")]).review_effort, Some(Effort::High), "the variable over the file");
        let flag = SandboxFlags { cost: CostFlags { review_effort: Some(Some(Effort::Low)), ..CostFlags::default() }, ..SandboxFlags::default() };
        assert_eq!(resolve(flag, &[("NK_REVIEW_EFFORT", "high")]).review_effort, Some(Effort::Low), "the flag over both");
        let flag = SandboxFlags { cost: CostFlags { review_effort: Some(None), ..CostFlags::default() }, ..SandboxFlags::default() };
        assert_eq!(resolve(flag, &[]).review_effort, None, "`default` said by flag is a choice, over the file");
        assert_eq!(resolve(SandboxFlags::default(), &[("NK_EFFORT", "high")]).review_effort, Some(Effort::Medium), "the writers' variable does not touch it");
        let bare = home.load(r#"{"agent": "nk", "effort": "low"}"#).unwrap();
        assert_eq!(bare.sandbox.cost_file.review_effort, None, "`effort` alone says nothing of the reviewers");
        let problems = home.load(r#"{"agent": "nk", "review_effort": "max"}"#).unwrap_err().join("\n");
        assert!(problems.contains("\"review_effort\" must be default, low, medium or high, not `max`"), "{problems}");
    }

    #[test]
    fn describe_says_what_a_reviewer_may_do() {
        let home = Home::new();
        let bare = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(bare.contains("reviews:      run when the sandbox is on, read-only when it is off, unless --reviews or NK_REVIEWS says otherwise"), "{bare}");
        let run = describe(&home.load(r#"{"agent": "nk", "reviews": "run"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(run.contains("reviews:      run; a reviewer may run the project's tests"), "{run}");
        let read_only = describe(&home.load(r#"{"agent": "nk", "reviews": "read-only"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(read_only.contains("reviews:      read-only"), "{read_only}");
    }

    // ------------------------------------------- round 5: the loop's own sign-in is hidden

    #[test]
    fn the_loops_own_settings_token_and_state_files_are_hidden_from_every_worker_wherever_they_are_kept() {
        let home = Home::new();
        let kept_elsewhere = tempfile::tempdir().unwrap();
        let k = kept_elsewhere.path();
        let token = k.join("crew.token");
        std::fs::write(&token, "tok").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let state = k.join("state/serve-state.json");
        let file = k.join("serve.json");
        std::fs::write(
            &file,
            format!(r#"{{"agent": "nk", "token_file": "{}", "state_file": "{}", "hide": ["~/extra"]}}"#, token.display(), state.display()),
        )
        .unwrap();
        let settings = load_settings(&file, Some(home.path())).unwrap();
        assert_eq!(
            settings.own_files().iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
            [file.clone(), token.clone(), state.clone()],
            "the settings file, the token file the settings name, and the state file"
        );
        assert!(settings.own_files().iter().all(|(_, why)| !why.is_empty()), "each says why");

        // Added to what `nk serve` resolves, once each, beside the person's own `hide`.
        let resolved = SandboxFlags::default().over(&settings.sandbox).resolve(&|_| None).unwrap();
        let sandbox = with_own_files(resolved, &settings);
        for path in [&file, &token, &state, &home.path().join("extra")] {
            assert!(sandbox.hide.contains(path), "{path:?}: {:?}", sandbox.hide);
        }
        assert_eq!(with_own_files(sandbox.clone(), &settings), sandbox, "no repeats");

        // And it reaches the worker the planner, triage and the answerer share, and the hidden
        // list that worker makes for an attempt in some workspace.
        let h = home.path().canonicalize().unwrap();
        let (config, _) = serve_worker_config(&test_places(), &sandbox, Some(&h), Some(&h)).unwrap();
        let list = config.hidden_for(Some(&h.join("workspace"))).unwrap();
        for path in [&file, &token] {
            let resolved = path.canonicalize().unwrap();
            assert!(list.contains(path) || list.contains(&resolved), "{path:?} is hidden: {list:?}");
        }
        assert!(list.contains(&state), "a state file that does not exist yet is on the list too: {list:?}");
    }

    #[test]
    fn describe_names_the_loops_own_files_as_hidden_and_the_hide_paths_the_person_added() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "hide": ["/h/.secrets"]}"#).unwrap();
        let text = describe(&s, Path::new("crew")).join("\n");
        assert!(text.contains("hide:         /h/.secrets;"), "{text}");
        assert!(text.contains(&format!("hidden:       {}", home.path().join("serve.json").display())) && text.contains("the loop's own sign-in is hidden from every worker"), "{text}");
        assert!(text.contains("the settings file of this loop") && text.contains("the loop's state file"), "{text}");
        let bare = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(!bare.contains("hide:         "), "{bare}");
    }

    #[test]
    fn the_line_that_explains_hide_says_its_one_exception() {
        let home = Home::new();
        let s = home.load(r#"{"agent": "nk", "hide": ["/h/.secrets"]}"#).unwrap();
        let text = describe(&s, Path::new("crew")).join("\n");
        let hide_line = text.lines().find(|line| line.starts_with("hide:")).unwrap_or_default();
        assert!(hide_line.contains("a path that is the worker's own workspace, or above it, is opened for that worker"), "{hide_line}");
        assert!(hide_line.contains(HIDE_EXCEPTION), "{hide_line}");
    }

    const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;

    fn settings_for(agent: &str, allow: &[&str]) -> Settings {
        let home = Home::new();
        let allow_json = allow.iter().map(|a| format!("\"{a}\"")).collect::<Vec<_>>().join(",");
        home.load(&format!(r#"{{"agent": "{agent}", "allow": [{allow_json}]}}"#)).unwrap()
    }

    #[test]
    fn the_agent_is_found_among_the_members_with_its_owner() {
        let lines = check_members(MEMBERS, &settings_for("nk", &["joan"])).unwrap();
        assert_eq!(lines, ["reached Nanika as @nk (member mem_nk, owned by @joan)"]);
        assert_eq!(check_members(MEMBERS, &settings_for("NK", &[])).unwrap().len(), 1, "usernames match in any case");
    }

    #[test]
    fn an_agent_that_is_not_a_member_is_refused_with_the_members_listed() {
        let why = check_members(MEMBERS, &settings_for("nobody", &[])).unwrap_err();
        assert!(why.contains("no member named @nobody") && why.contains("the members are @joan, @nk"), "{why}");
        let empty = check_members("[]", &settings_for("nk", &[])).unwrap_err();
        assert!(empty.contains("the server lists no members"), "{empty}");
        let unreadable = check_members("<html>", &settings_for("nk", &[])).unwrap_err();
        assert!(unreadable.contains("not a list of members"), "{unreadable}");
    }

    #[test]
    fn warnings_cover_an_allowed_name_nobody_has_and_an_agent_nobody_may_ask() {
        let lines = check_members(MEMBERS, &settings_for("nk", &["joan", "ghost"])).unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("\"allow\" names @ghost, who is not a member"), "{lines:?}");
        let orphan = r#"[{"id":"mem_nk","username":"nk","owner_id":null}]"#;
        let lines = check_members(orphan, &settings_for("nk", &[])).unwrap();
        assert!(lines[1].contains("nobody may ask it for work"), "{lines:?}");
    }

    // ------------------------------------------------------------ triage and answering

    #[test]
    fn small_and_normal_work_is_planned_on_the_work_tier_and_large_or_unsized_on_the_think_tier() {
        assert_eq!(planner_tier(Some(Size::Small)), Tier::Work);
        assert_eq!(planner_tier(Some(Size::Normal)), Tier::Work);
        assert_eq!(planner_tier(Some(Size::Large)), Tier::Think);
        assert_eq!(planner_tier(None), Tier::Think, "no size means triage was off: planning is as it was before");
    }

    #[test]
    fn the_answer_prompt_asks_for_a_plain_read_only_answer_with_the_thread_and_the_question() {
        let request = AnswerRequest { text: "  why is it slow?  ".into(), repo: Some(PathBuf::from("/r")), channel: "chan_1".into(), thread: vec!["joan: the cache\nis slow".into(), "nk: which part?".into()] };
        let prompt = answer_prompt(&request, &who());
        assert!(prompt.contains("answering a question from a teammate") && prompt.contains("change nothing") && prompt.contains("do not commit or push"), "{prompt}");
        assert!(prompt.contains("Earlier messages in the thread, oldest first:\n- joan: the cache is slow\n- nk: which part?\n"), "{prompt}");
        assert!(prompt.trim_end().ends_with("The question:\nwhy is it slow?"), "{prompt}");
        assert!(!prompt.contains("empty folder"), "a question with a repo is not told it has none");
        let bare = answer_prompt(&AnswerRequest { text: "what is a monad?".into(), repo: None, channel: "chan_1".into(), thread: vec![] }, &who());
        assert!(bare.contains("you are in an empty folder"), "{bare}");
        assert!(!bare.contains("Earlier messages"), "{bare}");
    }

    fn who() -> Who {
        Who { agent: "nk-engine".into(), channel: Some("runs".into()) }
    }

    #[test]
    fn the_answerer_is_told_at_the_top_what_it_is_and_where() {
        let request = AnswerRequest { text: "can you run things in parallel?".into(), repo: Some(PathBuf::from("/r")), channel: "chan_1".into(), thread: vec![] };
        let prompt = answer_prompt(&request, &who());
        assert!(
            prompt.starts_with("You are the Nanika engine, serving as the agent @nk-engine in a Nanika team chat."),
            "the identity is the first thing: {prompt}"
        );
        for expected in [
            "you plan it as a mission",
            "You work on one task at a time, so you do not run tasks in parallel.",
            "only answering a question in the channel #runs, about the repository /r.",
            "This answer is read-only: you change nothing.",
            "not as a general coding assistant",
        ] {
            assert!(prompt.contains(expected), "missing `{expected}` in:\n{prompt}");
        }
        assert!(prompt.find("serving as the agent").unwrap() < prompt.find("answering a question from a teammate").unwrap(), "who comes before how");
    }

    #[test]
    fn the_place_is_worded_for_a_missing_channel_name_or_repository() {
        let bare = Who { agent: "nk".into(), channel: None };
        assert!(identity_text(&bare, None).contains("only answering a question in a channel, with no repository."));
        assert!(identity_text(&bare, Some(Path::new("/x"))).contains("in a channel, about the repository /x."));
        assert!(identity_text(&who(), None).contains("in the channel #runs, with no repository."));
    }

    #[test]
    fn a_channels_name_is_found_by_its_id_whether_or_not_the_listing_wraps_it() {
        let wrapped = r##"[{"channel":{"id":"c1","name":"runs"},"unread":0},{"channel":{"id":"c2","name":"#ops"},"unread":1}]"##;
        assert_eq!(channel_name_in(wrapped, "c1").as_deref(), Some("runs"));
        assert_eq!(channel_name_in(wrapped, "c2").as_deref(), Some("ops"), "a leading # is dropped");
        assert_eq!(channel_name_in(r#"[{"id":"c3","name":"plain"}]"#, "c3").as_deref(), Some("plain"));
        assert_eq!(channel_name_in(wrapped, "c9"), None);
        assert_eq!(channel_name_in("nonsense", "c1"), None);
    }

    #[test]
    fn the_stopping_line_says_how_many_tasks_carry_on() {
        assert_eq!(stopping_line(2), "serve: stopping; 2 task(s) will carry on at the next start");
        assert_eq!(stopping_line(0), "serve: stopping; 0 task(s) will carry on at the next start");
    }

    #[test]
    fn the_delivery_wait_is_72_hours_unless_the_file_says_and_zero_is_refused() {
        let home = Home::new();
        assert_eq!(home.load(r#"{"agent": "nk"}"#).unwrap().deliver_wait_hours, 72);
        assert_eq!(home.load(r#"{"agent": "nk", "deliver_wait_hours": 6}"#).unwrap().deliver_wait_hours, 6);
        assert_eq!(home.load(r#"{"agent": "nk", "deliver_wait_hours": 0}"#).unwrap_err(), ["\"deliver_wait_hours\" must be at least 1"]);
        let said = describe(&home.load(r#"{"agent": "nk", "deliver_wait_hours": 6}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(said.contains("deliver wait: 6 hour(s)"), "{said}");
    }

    #[test]
    fn what_the_loop_tells_a_runner_about_a_task_is_what_the_engine_is_told() {
        use nk_core::Named;
        let place = RunPlace {
            repository: Some(Named { id: Some("repo_1".into()), name: "crew".into() }),
            machine: Some(Named { id: Some("mch_1".into()), name: "Joan's MacBook".into() }),
        };
        let hint = hint_from(&place);
        assert_eq!((hint.repository, hint.machine), (place.repository, place.machine));
        assert_eq!(hint_from(&RunPlace::default()), PlaceHint::default());
    }

    // -------------------------------------------- the shared worker's configuration

    fn test_places() -> Places {
        Places {
            runs_dir: "/serve-runs".into(),
            worktrees_dir: "/serve-worktrees".into(),
            personas_dir: "/p".into(),
            skills_dirs: vec![],
            prices_file: None,
            claude_bin: "claude".into(),
            codex_bin: "codex".into(),
            nika_bin: "crew".into(),
            git_bin: "git".into(),
            gh_bin: "gh".into(),
        }
    }

    fn sandbox_settings(on: bool) -> SandboxSettings {
        SandboxSettings { on, reviews: if on { ReviewAccess::MayRun } else { ReviewAccess::ReadOnly }, ..SandboxSettings::default() }
    }

    #[test]
    fn with_the_sandbox_on_the_shared_worker_lists_the_home_folder_again_for_each_attempt_and_knows_the_moved_folders() {
        let home = Path::new("/serve-home");
        let (config, notes) = serve_worker_config(&test_places(), &sandbox_settings(true), Some(home), None).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(config.hidden_home, Some(home.to_path_buf()), "the list is made again for every attempt, not once at start");
        assert_eq!(config.runs_dir, Some(PathBuf::from("/serve-runs")));
        assert_eq!(config.worktrees_dir, Some(PathBuf::from("/serve-worktrees")));
    }

    #[test]
    fn with_the_sandbox_off_the_shared_worker_hides_nothing_new_and_lists_nothing() {
        let (config, _) = serve_worker_config(&test_places(), &sandbox_settings(false), Some(Path::new("/serve-home")), None).unwrap();
        assert_eq!(config.hidden_home, None);
        assert_eq!(config.runs_dir, Some(PathBuf::from("/serve-runs")), "the folders are told either way");
    }

    #[test]
    fn the_shared_worker_gets_the_pass_env_names_too() {
        let mut with = sandbox_settings(true);
        with.pass_env = vec!["GH_TOKEN".to_string()];
        let (config, _) = serve_worker_config(&test_places(), &with, None, None).unwrap();
        assert_eq!(config.pass_env, ["GH_TOKEN"]);
    }

    #[test]
    fn a_file_that_appears_after_the_shared_worker_was_built_is_hidden_from_its_next_attempt() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        let (config, _) = serve_worker_config(&test_places(), &sandbox_settings(true), Some(home.path()), None).unwrap();
        // Created after the config was built, as a long-running `nk serve` would see.
        std::fs::write(home.path().join(".claude/new-file"), "x").unwrap();
        let hidden = config.hidden_for(None).unwrap();
        assert!(hidden.iter().any(|p| p.ends_with(".claude/new-file")), "the new file is on the list: {hidden:?}");
    }

    #[test]
    fn a_program_folder_that_cannot_be_listed_fails_the_list_for_the_shared_worker_and_is_never_an_empty_list() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("history.jsonl"), "").unwrap();
        let (config, _) = serve_worker_config(&test_places(), &sandbox_settings(true), Some(home.path()), None).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let failed = config.hidden_for(None);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        match failed {
            Err(fault) => assert!(fault.message.contains(".claude"), "{}", fault.message),
            // Running as a user that can list anything (root) cannot show this case.
            Ok(list) => assert!(list.iter().any(|p| p.ends_with("history.jsonl")), "{list:?}"),
        }
    }

    /// A worker that answers with a scripted result and remembers the request it was given.
    struct Answerer {
        exit: WorkerExit,
        text: &'static str,
        seen: Mutex<Option<(WorkRequest, bool)>>,
    }

    impl Answerer {
        fn new(exit: WorkerExit, text: &'static str) -> Self {
            Self { exit, text, seen: Mutex::new(None) }
        }
    }

    impl Worker for Answerer {
        fn run(&self, request: &WorkRequest, _sink: &dyn EventSink, _cancel: &CancelToken) -> Outcome<AttemptResult> {
            let empty = std::fs::read_dir(&request.workdir).map(|mut d| d.next().is_none()).unwrap_or(false);
            *self.seen.lock().unwrap() = Some((request.clone(), empty));
            Ok(AttemptResult { exit: self.exit.clone(), usage: Usage::default(), session: None, final_text: self.text.to_string() })
        }
    }

    #[test]
    fn a_question_is_answered_by_one_read_only_work_tier_run_in_the_repo_with_five_minutes() {
        let home = Home::new();
        let repo = home.repo("repo");
        let worker = Answerer::new(WorkerExit::Completed, "It caches pages.");
        let request = AnswerRequest { text: "what does the cache do?".into(), repo: Some(repo.clone()), channel: "chan_1".into(), thread: vec![] };
        let answer = answer_question(&worker, Runtime::Claude, "sonnet-x", &request, &who(), &CancelToken::new()).unwrap();
        assert_eq!(answer, "It caches pages.");
        let (sent, _) = worker.seen.lock().unwrap().clone().unwrap();
        assert_eq!((sent.workdir, sent.tier, sent.may_write, sent.model.as_str()), (repo, Tier::Work, false, "sonnet-x"));
        assert_eq!(sent.timeout, Duration::from_secs(300));
        assert!(sent.prompt.contains("what does the cache do?") && sent.skills.is_empty() && sent.resume_session.is_none());
    }

    #[test]
    fn a_question_with_no_repo_is_answered_in_an_empty_folder_that_is_gone_afterwards() {
        let worker = Answerer::new(WorkerExit::Completed, "42");
        let request = AnswerRequest { text: "what is six times seven?".into(), repo: None, channel: "chan_1".into(), thread: vec![] };
        answer_question(&worker, Runtime::Claude, "", &request, &who(), &CancelToken::new()).unwrap();
        let (sent, was_empty) = worker.seen.lock().unwrap().clone().unwrap();
        assert!(was_empty, "the worker starts in an empty folder");
        assert!(!sent.workdir.exists(), "the temporary folder is removed");
    }

    #[test]
    fn a_crash_a_time_out_and_a_cancel_are_faults_with_a_plain_reason() {
        let ask = AnswerRequest { text: "why?".into(), repo: None, channel: "chan_1".into(), thread: vec![] };
        let run = |exit| answer_question(&Answerer::new(exit, "ignored"), Runtime::Claude, "", &ask, &who(), &CancelToken::new()).unwrap_err();
        let crashed = run(WorkerExit::Crashed { exit_code: Some(2), detail: "boom".into() });
        assert_eq!((crashed.kind, crashed.message.as_str()), (FaultKind::Io, "the answering program crashed (exit code 2): boom"));
        let slow = run(WorkerExit::TimedOut);
        assert_eq!((slow.kind, slow.message.as_str()), (FaultKind::Timeout, "the answer took longer than 5 minutes"));
        assert_eq!(run(WorkerExit::Cancelled).kind, FaultKind::Cancelled);
    }

    // ----------------------------------------------------------------------- Jev

    use std::sync::atomic::AtomicUsize;

    /// A worker that says `work, normal` and counts how often it was asked.
    struct CountingModel {
        asked: AtomicUsize,
    }

    impl Worker for CountingModel {
        fn run(&self, _request: &WorkRequest, _sink: &dyn nk_core::EventSink, _cancel: &CancelToken) -> Outcome<nk_core::AttemptResult> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(nk_core::AttemptResult {
                exit: WorkerExit::Completed,
                usage: nk_core::Usage::default(),
                session: None,
                final_text: r#"{"kind":"question"}"#.to_string(),
            })
        }
    }

    /// A Jev whose fake curl answers `choice` at `probability` and notes that it was run.
    fn jev_saying(dir: &Path, choice: &str, probability: f64) -> Jev {
        let key = dir.join("key");
        std::fs::write(&key, "vck_serve_test_key").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let curl = dir.join("curl");
        let answer = format!(r#"{{"answers":{{"pick":{{"choice":"{choice}","probabilities":{{"{choice}":{probability}}}}}}}}}"#);
        std::fs::write(&curl, format!("#!/bin/sh\n/bin/cat > /dev/null\n/usr/bin/touch {}\nprintf '%s' '{answer}'\n", dir.join("curl-ran").display())).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        Jev::from_key_file(&key).unwrap().with_curl(curl).with_timeout(Duration::from_secs(30))
    }

    fn triaged(text: &str, jev: Option<&Jev>, model: &CountingModel) -> nk_triage::Triage {
        triage_message(&TriageRequest::new(text), jev, model, &CancelToken::new())
    }

    #[test]
    fn the_rules_decide_first_so_neither_jev_nor_the_model_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let (jev, model) = (jev_saying(dir.path(), "normal work", 0.99), CountingModel { asked: AtomicUsize::new(0) });
        let decided = triaged("yow", Some(&jev), &model);
        assert_eq!(decided.by, nk_triage::By::Rules);
        assert!(!dir.path().join("curl-ran").exists());
        assert_eq!(model.asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn when_the_rules_are_not_sure_jev_decides_and_the_model_is_not_asked() {
        let dir = tempfile::tempdir().unwrap();
        let (jev, model) = (jev_saying(dir.path(), "normal work", 0.9), CountingModel { asked: AtomicUsize::new(0) });
        let decided = triaged("please fix the flaky login test", Some(&jev), &model);
        assert_eq!((decided.kind, decided.size, decided.by), (nk_triage::Kind::Work, Some(nk_triage::Size::Normal), nk_triage::By::Jev));
        assert!(dir.path().join("curl-ran").exists());
        assert_eq!(model.asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn when_jev_is_unsure_the_model_call_follows_and_chat_below_eighty_five_percent_is_unsure() {
        let dir = tempfile::tempdir().unwrap();
        let model = CountingModel { asked: AtomicUsize::new(0) };
        let unsure = jev_saying(dir.path(), "normal work", 0.3);
        assert_eq!(triaged("please fix the flaky login test", Some(&unsure), &model).by, nk_triage::By::Model);
        assert_eq!(model.asked.load(Ordering::SeqCst), 1, "asked once, after Jev");
        let doubtful_chat = jev_saying(dir.path(), "chat", 0.8);
        assert_eq!(triaged("what a day it has been today", Some(&doubtful_chat), &model).by, nk_triage::By::Model);
        assert_eq!(model.asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn without_jev_the_model_follows_the_rules_exactly_as_before() {
        let model = CountingModel { asked: AtomicUsize::new(0) };
        let decided = triaged("please fix the flaky login test", None, &model);
        assert_eq!((decided.kind, decided.by), (nk_triage::Kind::Question, nk_triage::By::Model));
        assert_eq!(model.asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_jev_setting_is_off_without_the_block_and_a_tilde_path_is_expanded() {
        let home = Home::new();
        assert_eq!(home.load(r#"{"agent": "nk"}"#).unwrap().jev_key_file, None);
        let s = home.load(r#"{"agent": "nk", "jev": {"key_file": "~/.alluka/secrets/ai-gateway.key"}}"#).unwrap();
        assert_eq!(s.jev_key_file, Some(home.path().join(".alluka/secrets/ai-gateway.key")));
    }

    #[test]
    fn a_jev_block_without_a_key_file_or_with_an_unknown_word_is_a_problem() {
        let home = Home::new();
        for json in [r#"{"agent": "nk", "jev": {}}"#, r#"{"agent": "nk", "jev": {"key_file": "  "}}"#] {
            let problems = home.load(json).unwrap_err();
            assert_eq!(problems, ["\"jev\" needs a \"key_file\": the path of the file holding the gateway key"], "{json}");
        }
        assert!(home.load(r#"{"agent": "nk", "jev": {"key": "x"}}"#).is_err(), "unknown words are refused");
    }

    #[test]
    fn describe_says_whether_jev_is_on_and_the_key_file_usable_without_showing_the_key() {
        let home = Home::new();
        let off = describe(&home.load(r#"{"agent": "nk"}"#).unwrap(), Path::new("crew")).join("\n");
        assert!(off.contains("jev:          off;"), "{off}");
        let key = home.path().join("gateway.key");
        let settings = home.load(&format!(r#"{{"agent": "nk", "jev": {{"key_file": "{}"}}}}"#, key.display())).unwrap();
        let missing = describe(&settings, Path::new("crew")).join("\n");
        assert!(missing.contains("jev:          set, but OFF until this is fixed:") && missing.contains("does not exist"), "{missing}");
        std::fs::write(&key, "vck_describe_secret").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let wide = describe(&settings, Path::new("crew")).join("\n");
        assert!(wide.contains("OFF") && wide.contains("chmod 600"), "{wide}");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let on = describe(&settings, Path::new("crew")).join("\n");
        assert!(on.contains("jev:          on; key file") && on.contains("is usable"), "{on}");
        assert!(!on.contains("vck_describe_secret") && !wide.contains("vck_describe_secret"), "the key is never shown");
    }

    // ------------------------------------------------- stopping a run from Nanika

    #[test]
    fn a_stop_from_nika_is_asked_every_three_seconds_unless_the_file_says_and_zero_turns_it_off() {
        let home = Home::new();
        assert_eq!(home.load(r#"{"agent": "nk"}"#).unwrap().control_poll, Duration::from_secs(3));
        assert_eq!(home.load(r#"{"agent": "nk", "control_poll_seconds": 10}"#).unwrap().control_poll, Duration::from_secs(10));
        assert_eq!(home.load(r#"{"agent": "nk", "control_poll_seconds": 0}"#).unwrap().control_poll, Duration::ZERO);
        let wrong = home.load(r#"{"agent": "nk", "control_poll_seconds": "soon"}"#).unwrap_err();
        assert!(wrong[0].contains("is not valid"), "{wrong:?}");
    }

    #[test]
    fn the_stop_row_says_how_often_it_asks_that_it_is_off_or_that_this_nika_has_no_run_control() {
        assert_eq!(stop_row(Duration::from_secs(3), true), "stop from Nanika: asked every 3 s");
        assert_eq!(stop_row(Duration::ZERO, true), "stop from Nanika: off");
        assert_eq!(stop_row(Duration::ZERO, false), "stop from Nanika: off", "a loop that does not ask has nothing to be unavailable");
        assert_eq!(stop_row(Duration::from_secs(3), false), "stop from Nanika: not available (this nika has no \"run control\")");
    }

    /// A fake `nika` whose `run control` ends the way the settings test says: it prints `{}`, fails
    /// with exit status 4 (a server that does not know the command), or fails for another reason.
    fn nika_that(how: &str) -> (tempfile::TempDir, NikaCli) {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("crew");
        let body = match how {
            "knows" => "echo '{}'",
            "old" => "echo 'crew: this server does not know \"run control\": it is older than this nika, so it cannot do that yet' >&2; exit 4",
            _ => "echo 'crew: cannot reach the server' >&2; exit 1",
        };
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cli = NikaCli::new(script, None, None, Duration::from_secs(10));
        (dir, cli)
    }

    #[test]
    fn the_hold_row_says_what_the_server_says_what_is_saved_and_whether_the_nika_reports_the_hold_at_all() {
        use nk_nika::{AgentControl, HoldAsked};
        let saved = nk_serve::SavedHold { seq: 3, on: true, by: Some("joan".into()), read_at: (14 * 3600 + 2 * 60) * 1000, runner: Some("nk-1".into()) };
        let said = |on: bool, seq: u64, carry: &[&str]| -> Result<AgentControl, ControlError> {
            let hold = HoldAsked { seq, on, by: Some("mem_j".into()), by_username: Some("@joan".into()), at: Some(5), carry_on: carry.iter().map(|run| run.to_string()).collect() };
            Ok(AgentControl { stops: vec![], hold: Some(hold) })
        };
        assert_eq!(
            hold_row(Some(&said(true, 3, &[])), Some(&saved)),
            "hold: the server says managed work is held by @joan (change 3); this nika reports the hold; saved: change 3, held, read 14:02 UTC"
        );
        assert_eq!(
            hold_row(Some(&said(false, 4, &["run_a", "run_b"])), None),
            "hold: the server says managed work is not held (change 4, 2 run(s) let carry on); this nika reports the hold; nothing saved yet"
        );
        let older = Ok(AgentControl { stops: vec![], hold: None });
        let row = hold_row(Some(&older), None);
        assert!(row.starts_with("hold: this nika, or its server, does not report the hold: it is older than the hold, so this loop has no gate of its own"), "{row}");
        assert!(hold_row(Some(&Err(ControlError::NotAvailable("x".into()))), None).contains("has no \"run control\""));
        let failed = hold_row(Some(&Err(ControlError::Failed(nk_core::Fault::io("/secret/path said something")))), None);
        assert!(failed.contains("could not be read just now") && !failed.contains("secret"), "what a program printed is not shown: {failed}");
        assert!(hold_row(None, Some(&saved)).starts_with("hold: this loop does not ask Nanika"));
    }

    #[test]
    fn the_check_row_asks_nika_once_and_only_a_nika_that_does_not_know_run_control_is_not_available() {
        let home = Home::new();
        let on = home.load(r#"{"agent": "nk"}"#).unwrap();
        let off = home.load(r#"{"agent": "nk", "control_poll_seconds": 0}"#).unwrap();
        let (_keep, knows) = nika_that("knows");
        let (_keep_old, old) = nika_that("old");
        let (_keep_down, down) = nika_that("down");
        let row = |settings: &Settings, cli: &NikaCli| stop_line(settings, ask_control(settings, cli).as_ref());
        assert_eq!(row(&on, &knows), "stop from Nanika: asked every 3 s");
        assert_eq!(row(&on, &old), "stop from Nanika: not available (this nika has no \"run control\")");
        assert_eq!(row(&on, &down), "stop from Nanika: asked every 3 s", "an outage says nothing about whether the command exists");
        assert_eq!(row(&off, &old), "stop from Nanika: off", "a loop that does not ask is not asked about, either");
    }
}
