//! nk-worker: runs Claude Code and Codex as child processes for the engine.
//!
//! [`ProcessWorker`] implements [`nk_core::Worker`]. It starts the program headless in the
//! request's work directory, writes the prompt to its stdin, reads its JSON event stream,
//! and turns that stream into `WorkerText`, `ToolCall` and `ToolResult` events on the sink.
//! It ends with an [`AttemptResult`]: `Completed` only when the stream carried a final
//! success result and the exit code was 0. On timeout or cancel it kills the program's
//! whole process group, so nothing is left running.
//!
//! Workers are lean and guarded: Claude starts with only the project's settings and a short
//! tool list (so a session carries little context the engine did not give it), and with the
//! person's own memory turned off ([`CLAUDE_MEMORY_SWITCH`]); every child gets an environment
//! in which `git push` fails and from which the variables that carry a sign-in or reach an
//! agent are left out (the rule is `nk_core::env`, shared with `nk-check`), and writing workers
//! are confined the same
//! way for both programs: they may write their workspace, the temp folders, the configured
//! extra folders and (with the shell) the build tools' caches, they cannot read the person's
//! credential stores, memories, past prompts and other working folders, and the network is open.
//! Claude gets this from its own sandbox plus a write wall on its file tools (and, in a linked
//! worktree, cannot write the workspace's git pointer, its git folder or the source repository's
//! refs, config and hooks, with its shell or its file tools; a Claude Code too old to enforce the wall
//! is refused); Codex gets it from a permission profile built for each attempt (its git pointer is
//! protected by the engine, which refuses a changed one: see `nk-git`). The build tools' caches the
//! shell writes are nk's own (`WorkerConfig::nk_caches_dir`), reached through environment variables. A read-only
//! worker (a reviewer, the planner) cannot read the same hidden paths. The hidden list is made
//! again for every attempt; when it cannot be made the attempt fails. [`confinement_report`]
//! says, without starting anything, what a confined writer may touch. A model whose name
//! contains `fable` is never run. What a worker's tools print, what it says and why it failed are
//! cleaned of every value the environment rule dropped (eight characters or more), of the password
//! of any address with one and of the value of any secret query item of a printed address, before
//! the text is cut short, and a value split across two pieces of what the worker said is taken out
//! of both (see `redact.rs` for exactly what is taken out). A line of the program's output that is
//! too long to keep is not kept at all, only its length (see `pipe.rs`): a piece of it would have
//! been cut before any cleaner saw the whole.
//!
//! See `command.rs` for the command lines, `confine.rs` and `caches.rs` for what a confined
//! attempt is given, `report.rs` for the report, `parse.rs` for the stream shapes, `guard.rs`
//! for the push guard, `skills.rs` for named skills, `price.rs` for how a cost is computed
//! when the program reports none, and `resolve.rs` for how a hidden path with `..` in it is made
//! whole.

mod caches;
mod command;
mod confine;
mod effort;
mod guard;
mod parse;
mod pipe;
mod price;
mod redact;
mod report;
mod resolve;
mod skills;
mod extra_walls;

pub use nk_core::env::EnvReport;
pub use command::HEAVY_COMMAND_RULE;
pub use confine::resolve_program;
pub use effort::Effort;
pub use price::ModelPrice;
pub use report::{ConfinementReport, confinement_report};

use confine::{InitCheck, Plan};
use nk_core::{
    AttemptResult, CancelToken, EventKind, EventSink, Fault, Level, Outcome, ProcessRole, RunId, Runtime, Tier, Usage,
    WorkRequest, WorkerExit,
};
use parse::{Cleaner, Finish, Stream, cut};
use redact::Redactor;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How often the run loop looks at the clock, the cancel flag and the child.
const POLL: Duration = Duration::from_millis(25);
/// How long to keep reading output after the program has exited.
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(1500);
/// How many of the program's last stderr lines are kept for a crash report.
const STDERR_KEEP: usize = 20;
/// Longest crash detail, in characters.
const DETAIL_LIMIT: usize = 1500;

/// The environment variable, and its value, that every `claude` the engine starts gets. Claude
/// Code keeps a memory per git repository and loads its index into every session started in
/// that repository or in a worktree of it, even with `--setting-sources project`; with this set
/// the session has none. A worker must never get the person's memory. Anything else in the
/// engine that starts `claude` itself (a probe, for example) should set it the same way.
pub const CLAUDE_MEMORY_SWITCH: (&str, &str) = ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");

/// How a writing Codex worker is confined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CodexWriteSandbox {
    /// A Codex permission profile built for each attempt (`default_permissions` and
    /// `permissions.nk-worker.*`, codex-cli 0.167.0). The worker may write its workspace, the
    /// temp folders, `WorkerConfig::writable_dirs` and the build tools' caches, may read
    /// everything except the hidden list, and has the network. Approvals are
    /// never asked. The command carries `--strict-config`, so a Codex that does not know one of
    /// the profile's keys stops with an error instead of ignoring it and falling back to the
    /// person's own `sandbox_mode`. A read-only Codex worker with paths to hide runs in the
    /// same kind of profile with nothing writable and no network.
    #[default]
    Profile,
    /// Codex's own workspace-write sandbox, the behaviour of rounds 4 and 5: the work directory,
    /// the temporary folders, `WorkerConfig::writable_dirs` and the build tools' caches are
    /// writable, nothing else is, network access is allowed, and approvals are never asked. It
    /// cannot hide files from reads: a worker can read everything the person can. Kept as a
    /// named choice so a person can fall back if a Codex release changes profiles.
    WorkspaceWrite,
    /// No sandbox at all (`--dangerously-bypass-approvals-and-sandbox`): the worker can
    /// touch anything the person can. The behaviour before round 4.
    Off,
}

/// How a writing Claude worker is confined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ClaudeWriteSandbox {
    /// Claude Code's own sandbox plus its write block on the file tools. The shell and the
    /// file tools can create and change files only in the work directory, the system temp
    /// folders and `WorkerConfig::writable_dirs` (the shell also in the build tools' caches);
    /// the hidden list cannot be read; the network
    /// stays open; and it never stops to ask. If the sandbox cannot start, or Claude Code is
    /// too old to enforce the write block, the attempt fails: it never runs unconfined. See
    /// `command.rs` for the exact settings. A read-only Claude worker gets the same hidden list
    /// (and no write rights at all).
    #[default]
    Confined,
    /// No confinement: `--permission-mode bypassPermissions` alone, so the worker can touch
    /// anything the person can. The behaviour before round 5. A read-only worker is not walled
    /// in either.
    Off,
}

/// Which programs to run, how they are started, which model each `(runtime, tier)` uses,
/// and what models cost.
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    /// The `claude` program. Defaults to `claude`, found on `PATH`.
    pub claude_program: PathBuf,
    /// The `codex` program. Defaults to `codex`, found on `PATH`.
    pub codex_program: PathBuf,
    /// Model names used when a request does not name one. An empty name means the
    /// program's own default model. A name containing `fable` is refused when an attempt
    /// would use it.
    pub models: HashMap<(Runtime, Tier), String>,
    /// Prices by model name, used only when a program reports tokens but no cost.
    /// Empty by default: there are no built-in prices.
    pub prices: HashMap<String, ModelPrice>,
    /// Claude's `--setting-sources`: which settings files it reads. Default `project`, so
    /// the person's own plugins, MCP servers and hooks are not loaded into every worker.
    /// `None` leaves the flag out (Claude then reads everything).
    pub setting_sources: Option<String>,
    /// The tools a writing Claude worker is given (`--tools`). An empty list leaves the flag
    /// out, which gives Claude its whole default tool set.
    pub claude_tools_write: Vec<String>,
    /// The tools a read-only Claude worker is given. It has no tool that writes.
    pub claude_tools_read_only: Vec<String>,
    /// Whether every child process gets an environment in which `git push` fails (see
    /// `guard.rs`). On by default. Turning it off leaves `GIT_TERMINAL_PROMPT=0` in place.
    pub block_git_push: bool,
    /// How a writing Codex worker is confined. Default: a permission profile.
    pub codex_write_sandbox: CodexWriteSandbox,
    /// How a writing Claude worker is confined. Default: Claude Code's sandbox.
    pub claude_write_sandbox: ClaudeWriteSandbox,
    /// Extra folders a confined writer may write to, such as a shared build folder. The one
    /// list for both runtimes: Codex's profile (or `writable_roots` in the workspace-write
    /// fallback), and Claude's sandbox and file-tool write list. Ignored for a runtime whose
    /// sandbox is `Off`. Use absolute paths.
    pub writable_dirs: Vec<PathBuf>,
    /// Whether a confined writer's shell is given caches for the build tools (Go, Cargo, npm, bun,
    /// pnpm, Yarn, Python, Playwright, Gradle, Maven and a few others), at the start of each
    /// confined writing attempt: nk's OWN, under [`WorkerConfig::nk_caches_dir`] (the person's caches
    /// are never opened to the shell; a tool is pointed at nk's folder by an environment
    /// variable). On by default; see `caches.rs` for the variables and what is refused.
    pub discover_tool_caches: bool,
    /// Where nk's own tool caches are (`~/.alluka/engine/caches`, one folder for each tool), set by `nk`.
    /// `None` (the default of a bare config) gives no tool caches at all. The folders are made at the start of
    /// an attempt, and the hidden list leaves `~/.alluka/engine/caches` readable.
    pub nk_caches_dir: Option<PathBuf>,
    /// Further cache folders for the shell, which the person named, beyond nk's own. Each is used only if
    /// it exists and is not `/`, the home folder or a parent of it.
    pub extra_cache_dirs: Vec<PathBuf>,
    /// Paths a confined worker cannot read: a Claude writer or read-only worker with its shell
    /// or its file tools, a Codex writer or read-only worker (in the `Profile` sandbox) with its
    /// shell. By default the ones of the usual list (see `confine::hidden_list`) that exist when
    /// the config is made: the credential stores (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`,
    /// `~/.docker/config.json`, `~/.netrc`, `~/.pypirc`, `~/.npmrc`, `~/.config/gh`,
    /// `~/.config/gcloud`, `~/.config/linear`, `~/.azure`, `~/.cargo/credentials.toml`,
    /// `~/Library/Keychains` and many more), Nanika's secrets and the app's sign-in, shell
    /// histories, other services' sign-ins, the browsers' and messengers' data, every entry
    /// directly under `~/.claude` and `~/.codex` except `skills`, `plugins`, `commands`,
    /// `agents`, `rules`, `CLAUDE.md`, `AGENTS.md` and `prompts`, every entry under `~/.alluka`
    /// except `bin` and `engine`, every entry under `~/.alluka/engine` except `worktrees`, and
    /// every entry of a worktrees folder except the attempt's own workspace. Paths the person
    /// added (`--hide`, the loop's own settings and token files) belong here too. With
    /// [`WorkerConfig::hidden_home`] set, each attempt lists the home folder again and adds what
    /// it finds to this list, so a file that appears later is hidden too. An empty list (and no
    /// `hidden_home`) means no secrets wall. Every path must be whole (absolute): one that is not
    /// fails the attempt. A path with `..` in it is made whole first: put right by its own words
    /// (`a/../b` is `b`) and resolved through links as far as it exists, both readings kept, so
    /// `/project/not-yet/../token` hides `/project/token` also when `not-yet` is made later. A
    /// path that is the attempt's workspace or a folder above it is opened up
    /// level by level, so the worker can always reach its own work. A path whose last part is not
    /// there yet is written as given and as the folder above it resolves through links, with that
    /// last part put back, so the file is hidden under both spellings when it appears. The Codex
    /// `WorkspaceWrite` fallback cannot hide files, so it ignores this list.
    pub unreadable_paths: Vec<PathBuf>,
    /// The home folder to list again at the start of every attempt, to make the hidden list
    /// fresh. `None` (the default of a bare config) uses `unreadable_paths` as it stands. A
    /// folder under it that cannot be listed fails the attempt.
    pub hidden_home: Option<PathBuf>,
    /// The runs folder, when the person moved it away from `~/.alluka/engine/runs` with a setting.
    /// A fresh hidden list hides it whole.
    pub runs_dir: Option<PathBuf>,
    /// The worktrees folder, when the person moved it away from `~/.alluka/engine/worktrees`. A
    /// fresh hidden list hides every entry of it except the attempt's own workspace, as it does
    /// for the default place.
    pub worktrees_dir: Option<PathBuf>,
    /// Paths the person made readable (`--readable`): never part of a fresh hidden list.
    pub readable_paths: Vec<PathBuf>,
    /// Environment variable names a worker inherits although the rules would drop them, by exact
    /// name (`--pass-env`). See `nk_core::env` for the rules.
    pub pass_env: Vec<String>,
    /// Whether a confined Claude writer's sandbox may reach the system's TLS trust service
    /// (`sandbox.enableWeakerNetworkIsolation`). On macOS, Go programs cannot verify a
    /// certificate without it (`x509: OSStatus -26276`), so `go get` and `go mod download`
    /// fail. Claude Code documents the setting as weakening the sandbox; with the network
    /// already open to every domain the practical cost is small. On by default (the lead
    /// confirmed). Codex needs no such setting.
    pub claude_tls_trust_service: bool,
    /// The folders the person's own skills live in, searched in this order after the
    /// workspace's `.claude/skills` when a phase names skills: the first folder that has a
    /// skill wins, and a folder that does not exist is skipped. Defaults to
    /// `~/.claude/skills`; empty when there is no home folder.
    pub user_skills_dirs: Vec<PathBuf>,
    /// The reasoning effort a Claude worker is started with (`--effort`), or `None` to leave it to the
    /// program (the default). The writers' worker and the reviewers' worker have one each: see [`WorkerConfig::for_reviewers`].
    /// Never above `high`: see [`Effort`]. A Codex worker ignores it, and says so once
    /// in each run's log.
    pub claude_effort: Option<Effort>,
    /// Whose effort `claude_effort` is, in the words of the note a Codex attempt writes about ignoring it: `"writers"` for a
    /// configuration as it is made, `"reviewers"` after [`WorkerConfig::for_reviewers`].
    pub effort_for: &'static str,
    /// The room's folder (`~/.alluka/engine/room`, or `NK_ROOM_DIR`), which a confined writer may read and write so
    /// that its own `nk room run` can take its turn. `None` (the default of a bare config) grants nothing.
    /// It is granted only when it exists. A worker is also given `NK_ROOM_DIR` with this path, because every `NK_`
    /// name is left out of its environment and its `nk room run` must find the same folder.
    pub room_dir: Option<PathBuf>,
    /// Whether a worker that may change files is told, after its prompt, to run a build or a test suite as `nk room run --`
    /// ([`HEAVY_COMMAND_RULE`]). On by default. Off for a probe that only asks whether a worker starts (`nk doctor --workers`),
    /// which builds nothing and should not pay for the words.
    pub heavy_command_rule: bool,
}

impl Default for WorkerConfig {
    /// Claude aliases `haiku`, `sonnet`, `opus`, `opus` for quick, work, think, apex: the top
    /// of the Claude ladder is Opus, so a third attempt repeats it. Codex has no default
    /// names here: it uses whatever its own config says.
    /// No prices. Lean Claude sessions, the push guard on, Codex and Claude writers confined,
    /// tool caches discovered, the credential stores that exist unreadable (listed once, now;
    /// set `hidden_home` to list them again for every attempt).
    fn default() -> Self {
        let mut models = HashMap::new();
        for (tier, name) in [(Tier::Quick, "haiku"), (Tier::Work, "sonnet"), (Tier::Think, "opus"), (Tier::Apex, "opus")] {
            models.insert((Runtime::Claude, tier), name.to_string());
            models.insert((Runtime::Codex, tier), String::new());
        }
        let tools = |list: &[&str]| list.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self {
            claude_program: PathBuf::from("claude"),
            codex_program: PathBuf::from("codex"),
            models,
            prices: HashMap::new(),
            setting_sources: Some("project".to_string()),
            claude_tools_write: tools(&["Bash", "Read", "Edit", "Write", "Glob", "Grep", "WebSearch", "WebFetch"]),
            claude_tools_read_only: tools(&["Bash", "Read", "Glob", "Grep", "WebSearch", "WebFetch"]),
            block_git_push: true,
            codex_write_sandbox: CodexWriteSandbox::Profile,
            claude_write_sandbox: ClaudeWriteSandbox::Confined,
            writable_dirs: Vec::new(),
            discover_tool_caches: true,
            nk_caches_dir: None,
            extra_cache_dirs: Vec::new(),
            unreadable_paths: confine::default_unreadable(home.as_deref()),
            hidden_home: None,
            runs_dir: None,
            worktrees_dir: None,
            readable_paths: Vec::new(),
            pass_env: Vec::new(),
            claude_tls_trust_service: true,
            user_skills_dirs: home.map(|h| h.join(".claude").join("skills")).into_iter().collect(),
            claude_effort: None,
            effort_for: "writers",
            room_dir: None,
            heavy_command_rule: true,
        }
    }
}

impl WorkerConfig {
    /// The configuration of the worker that runs REVIEW phases: this one, started with `review_effort` as its
    /// reasoning effort instead of the writers'. `claude_effort` is what a worker is started with, whatever its request
    /// says (a reviewer may run the project's tests and so may write), so the difference between a writer and a reviewer
    /// is made by giving each its own worker, never by looking at the request. `None` leaves a reviewer at the
    /// program's default, which is what `--effort` alone does.
    pub fn for_reviewers(&self, review_effort: Option<Effort>) -> WorkerConfig {
        WorkerConfig { claude_effort: review_effort, effort_for: "reviewers", ..self.clone() }
    }

    /// The model for this runtime and tier; empty when the program's default should be used.
    pub fn model_for(&self, runtime: Runtime, tier: Tier) -> &str {
        self.models.get(&(runtime, tier)).map(String::as_str).unwrap_or("")
    }

    /// Sets the model for one runtime and tier.
    pub fn set_model(&mut self, runtime: Runtime, tier: Tier, name: impl Into<String>) {
        self.models.insert((runtime, tier), name.into());
    }

    /// Sets the price of one model, replacing any earlier entry for that name.
    pub fn set_price(&mut self, model: impl Into<String>, price: ModelPrice) {
        self.prices.insert(model.into(), price);
    }

    /// The price of a model, if one is known.
    pub fn price_for(&self, model: &str) -> Option<&ModelPrice> {
        self.prices.get(model)
    }

    /// Loads prices from a JSON file and adds them to the table; a model already in the
    /// table is replaced by the file's entry. The file is an object of model name to
    /// `{"input", "output", "cache_read", "cache_write"}`, each in US dollars per million
    /// tokens. A file that cannot be read or is malformed is `Fault::invalid` and leaves
    /// the table unchanged.
    pub fn load_prices(&mut self, path: impl AsRef<Path>) -> Outcome<()> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|e| Fault::invalid(format!("cannot read price file {}: {e}", path.display())))?;
        let table = price::parse_prices(&text, &path.display().to_string())?;
        self.prices.extend(table);
        Ok(())
    }

    /// The paths hidden from a worker right now, with no attempt in mind: every entry of a
    /// worktrees folder is hidden. See [`WorkerConfig::hidden_for`].
    pub fn hidden_now(&self) -> Outcome<Vec<PathBuf>> {
        self.hidden_for(None)
    }

    /// The paths hidden from an attempt working in `workdir`: with `hidden_home` set, the home
    /// folder is listed again and what it finds is added to `unreadable_paths`, less what the
    /// person made readable; without it, `unreadable_paths` as it stands. Then each path is made
    /// whole (one with `..` in it is put right by its own words and resolved through links as far
    /// as it exists, see `resolve.rs`), and one rule finishes the list: every path must be whole
    /// (one that is not fails the attempt), a path that is the attempt's workspace or a folder above
    /// it is opened up level by level so the worker can always reach its own work, and each path is
    /// written as given and, when it differs, as the path it resolves to through links (resolved as
    /// far as the path exists: when its last part is not there yet, the folder above it is resolved
    /// and the last part put back on). Fails, with a plain sentence, when a folder that must be
    /// listed cannot be.
    pub fn hidden_for(&self, workdir: Option<&Path>) -> Outcome<Vec<PathBuf>> {
        self.hidden_for_noted(workdir).map(|(list, _)| list)
    }

    /// [`WorkerConfig::hidden_for`] and the plain sentences for the attempt's log: what the wall could not list (fix round 1, W3).
    fn hidden_for_noted(&self, workdir: Option<&Path>) -> Outcome<(Vec<PathBuf>, Vec<String>)> {
        let mut notes: Vec<String> = Vec::new();
        let list = match &self.hidden_home {
            None => self.unreadable_paths.clone(),
            Some(home) => {
                let named = confine::named_by_env(&|name| std::env::var(name).ok());
                let inputs = confine::HiddenInputs {
                    runs_dir: self.runs_dir.as_deref(),
                    worktrees_dir: self.worktrees_dir.as_deref(),
                    workdir,
                    named: &named,
                };
                let (mut list, found_notes) = confine::hidden_list_noted(Some(home), &inputs)?;
                notes = found_notes;
                for path in &self.unreadable_paths {
                    if !list.contains(path) {
                        list.push(path.clone());
                    }
                }
                list.retain(|path| !self.readable_paths.contains(path));
                list
            }
        };
        let hidden = confine::finish(resolve::made_whole(list), workdir)?;
        // The room's folder is hidden like the rest of `~/.alluka/engine`, unless this worker is granted it (and then only that folder).
        let hidden = match self.room_grant() {
            Some(grant) => hidden.into_iter().filter(|path| *path != grant.dir && path.canonicalize().ok().as_deref() != Some(grant.dir.as_path())).collect(),
            None => hidden,
        };
        Ok((hidden, notes))
    }

    /// What this worker is granted of the room, if anything (see `confine::room_grant`): `room_dir` when it is an absolute
    /// folder that is there and is neither a home folder nor holds the engine's own things.
    pub fn granted_room(&self) -> Option<PathBuf> {
        self.room_grant().map(|grant| grant.dir)
    }

    pub(crate) fn room_grant(&self) -> Option<confine::RoomGrant> {
        let mut homes: Vec<PathBuf> = self.hidden_home.iter().cloned().collect();
        homes.extend(std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from));
        confine::room_grant(self.room_dir.as_deref(), &homes)
    }

    /// Whether a worker of `runtime` runs behind the secrets wall at all: with the person's
    /// sandbox for that runtime off, or in Codex's older sandbox that cannot hide files, it does
    /// not.
    fn walled(&self, runtime: Runtime) -> bool {
        match runtime {
            Runtime::Claude => self.claude_write_sandbox == ClaudeWriteSandbox::Confined,
            Runtime::Codex => self.codex_write_sandbox == CodexWriteSandbox::Profile,
        }
    }

    /// This configuration as one attempt of `runtime` working in `workdir` sees it: the hidden
    /// list made again now, always (with or without a home folder to list). Fails when it cannot
    /// be made. A runtime that is not walled does not list anything.
    #[cfg(test)]
    fn for_attempt(&self, runtime: Runtime, workdir: &Path) -> Outcome<WorkerConfig> {
        self.for_attempt_noted(runtime, workdir).map(|(config, _)| config)
    }

    /// [`WorkerConfig::for_attempt`] and what the wall could not list, for a `Warn` note in the attempt's log.
    fn for_attempt_noted(&self, runtime: Runtime, workdir: &Path) -> Outcome<(WorkerConfig, Vec<String>)> {
        let mut config = self.clone();
        let mut notes = Vec::new();
        if self.walled(runtime) {
            let (list, found) = self.hidden_for_noted(Some(workdir))?;
            config.unreadable_paths = list;
            config.hidden_home = None;
            notes = found;
        }
        Ok((config, notes))
    }
}

/// The variable names the rules drop from this process's environment for a worker of `runtime`
/// under `config`, and the sensitive names let through, for the doctor. Names only: no value is
/// put into the result.
pub fn env_report(config: &WorkerConfig, runtime: Runtime) -> EnvReport {
    env_report_for(std::env::vars_os(), Some(runtime), &config.pass_env)
}

/// [`env_report`] for the variables given; with `runtime` `None` it is the report for a check,
/// which is no runtime and keeps none of the runtimes' own keys. A value is looked at (for an
/// address with a password in it) and never put into the result.
pub fn env_report_for(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    runtime: Option<Runtime>,
    pass_env: &[String],
) -> EnvReport {
    let vars = vars.into_iter().filter_map(|(name, value)| Some((name.into_string().ok()?, value.to_string_lossy().into_owned())));
    nk_core::env::report_for(vars, runtime, pass_env)
}

/// The variables a child of `runtime` inherits from `parent` (`None`: a check, which is no
/// runtime and keeps none of the runtimes' own keys), with the `pass_env` names let through and
/// the parent's own `NK_PASS_ENV` honoured. This is `nk_core::env::inherited`, the one rule every
/// worker and every check starts with.
pub fn inherited_env(
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    runtime: Option<Runtime>,
    pass_env: &[String],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    nk_core::env::inherited(parent, runtime, pass_env)
}

/// The environment an agent program of `runtime` is started with: what it inherits from `parent` under `nk_core::env`'s rule,
/// without the person's own `CARGO_TARGET_DIR`. A shared build folder of the person's is not the
/// worker's to write, because a compiled proc macro planted there is loaded by the person's next build; with the variable gone,
/// cargo builds in `<workspace>/target`, inside the wall. This is the one place the worker's environment is made.
fn worker_env(parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>, runtime: Runtime, pass_env: &[String]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    nk_core::env::inherited(parent, Some(runtime), pass_env).into_iter().filter(|(name, _)| name != "CARGO_TARGET_DIR").collect()
}

/// Runs agent programs as child processes.
#[derive(Clone, Debug)]
pub struct ProcessWorker {
    config: WorkerConfig,
    /// The runs whose log already says that a Codex worker ignores the effort (once a run).
    effort_noted: Arc<Mutex<HashSet<RunId>>>,
}

impl ProcessWorker {
    /// A worker that runs the programs and models in `config`.
    pub fn new(config: WorkerConfig) -> Self {
        Self { config, effort_noted: Arc::default() }
    }

    /// The configuration this worker was built with.
    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    /// What an attempt is given, and whether the Claude Code version must be checked.
    /// A writer gets what [`report::plan_for`] works out (the same function answers
    /// [`confinement_report`]); a read-only attempt gets only the hidden list
    /// ([`Self::read_only_plan`]). An attempt that is not walled gets an empty plan. Refused
    /// caches are one `Warn` note. The hidden list is made again here, for this attempt; when
    /// it cannot be, the attempt fails.
    fn confinement(&self, request: &WorkRequest, sink: &dyn EventSink) -> Outcome<(Plan, bool)> {
        let (config, wall_notes) = self.config.for_attempt_noted(request.runtime, &request.workdir)?;
        for message in wall_notes {
            sink.emit(Some(&request.phase), Some(request.attempt), EventKind::Note { level: Level::Warn, message })?;
        }
        if !request.may_write {
            return Ok((Self::read_only_plan(&config, request.runtime), false));
        }
        let planned = report::plan_for(&config, request.runtime, request.may_write, &request.workdir);
        // nk's own tool caches: made now, for a real attempt (the report that only says what a worker would be given makes nothing).
        caches::make_ready(planned.plan.cache_root.as_deref(), &planned.plan.cache_make, planned.plan.cargo_config.as_ref())?;
        if !planned.skipped.is_empty() {
            let message = format!("not given as tool caches, because they are too wide: {}", planned.skipped.join("; "));
            sink.emit(Some(&request.phase), Some(request.attempt), EventKind::Note { level: Level::Warn, message })?;
        }
        Ok((planned.plan, planned.check_version))
    }

    /// When an effort is set and this attempt is a Codex one, says once in the run's log that Codex ignores it.
    fn say_codex_ignores_effort(&self, request: &WorkRequest, sink: &dyn EventSink) -> Outcome<()> {
        let Some(effort) = self.config.claude_effort.filter(|_| request.runtime == Runtime::Codex) else { return Ok(()) };
        if !self.effort_noted.lock().unwrap_or_else(|e| e.into_inner()).insert(request.run.clone()) {
            return Ok(());
        }
        let message = format!(
            "the reasoning effort for the {} ({}) is a setting for Claude workers; a Codex worker ignores it",
            self.config.effort_for,
            effort.as_str()
        );
        sink.emit(Some(&request.phase), Some(request.attempt), EventKind::Note { level: Level::Info, message }).map(|_| ())
    }

    /// What a read-only attempt (a reviewer, the planner) is given: the same hidden list as a
    /// writer, and nothing writable. It follows the writers' switch: with the person's sandbox
    /// `Off` for the runtime, or in Codex's older `WorkspaceWrite` sandbox (which cannot hide
    /// files), the plan is empty.
    fn read_only_plan(config: &WorkerConfig, runtime: Runtime) -> Plan {
        if config.walled(runtime) { Plan { unreadable: config.unreadable_paths.clone(), ..Plan::default() } } else { Plan::default() }
    }
}

/// Refuses a model whose name contains `fable`, in any case. No worker runs a Fable model, whoever
/// asks: not a request, not the config's table.
fn refuse_fable(model: &str) -> Outcome<()> {
    if model.to_lowercase().contains("fable") {
        return Err(Fault::invalid(format!(
            "the model `{model}` is not allowed: no worker runs a model whose name contains `fable`. Use another model, such as opus"
        )));
    }
    Ok(())
}

/// How the supervising loop ended.
enum End {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

/// The skills a request names: the phase's `skills`, made usable for Claude only.
fn requested_skills(request: &WorkRequest) -> &[String] {
    &request.skills
}

impl nk_core::Worker for ProcessWorker {
    fn run(&self, request: &WorkRequest, sink: &dyn EventSink, cancel: &CancelToken) -> Outcome<AttemptResult> {
        self.run_with_skills(request, requested_skills(request), sink, cancel)
    }
}

impl ProcessWorker {
    /// One attempt. `skill_names` are the skills to make usable (Claude only).
    fn run_with_skills(
        &self,
        request: &WorkRequest,
        skill_names: &[String],
        sink: &dyn EventSink,
        cancel: &CancelToken,
    ) -> Outcome<AttemptResult> {
        let model = if request.model.is_empty() {
            self.config.model_for(request.runtime, request.tier).to_string()
        } else {
            request.model.clone()
        };
        refuse_fable(&model)?;
        self.say_codex_ignores_effort(request, sink)?;
        let redactor = Arc::new(Redactor::for_worker(std::env::vars_os(), request.runtime, &self.config.pass_env));
        // The stream cleans every piece of free text with the redactor before it cuts the text
        // short, so a long value cannot survive as a piece of what was kept.
        let cleaner: Cleaner = {
            let redactor = Arc::clone(&redactor);
            Arc::new(move |text: &str| redactor.text(text))
        };
        let mut stream = Stream::new(request.runtime).cleaned_by(cleaner);
        if cancel.is_cancelled() {
            return Ok(attempt_result(request, &stream, &model, WorkerExit::Cancelled, &redactor, &self.config));
        }
        if !request.workdir.is_dir() {
            return Err(Fault::invalid(format!("work directory {} does not exist", request.workdir.display())));
        }

        // Named skills: Claude only. Codex's prompt already names them. The folder lives
        // until this function returns, then removes itself.
        let skill_folder = if request.runtime == Runtime::Claude && !skill_names.is_empty() {
            let prepared = skills::prepare(skill_names, &request.workdir, &self.config.user_skills_dirs)?;
            for warning in prepared.warnings {
                let note = EventKind::Note { level: Level::Warn, message: warning };
                sink.emit(Some(&request.phase), Some(request.attempt), note)?;
            }
            prepared.folder
        } else {
            None
        };

        // What the attempt is given (temp folders, tool caches, hidden credential stores,
        // protected refs), and whether the first event must prove a new enough Claude.
        let (plan, mut awaiting_init) = self.confinement(request, sink)?;

        let parent_count = std::env::var("GIT_CONFIG_COUNT").ok();
        let pushurls = if self.config.block_git_push { guard::pushurl_remotes(&request.workdir) } else { Vec::new() };
        let git_env = guard::git_env(parent_count.as_deref(), self.config.block_git_push, &pushurls);
        // Codex strips environment variables with KEY in their name from its commands, so its
        // copy of the guard is written into its own environment policy and starts at entry 0.
        let codex_git_env = guard::git_env(None, self.config.block_git_push, &pushurls);
        let command_env = if request.runtime == Runtime::Codex { &codex_git_env } else { &git_env };
        let invocation = command::invocation(
            &self.config,
            request,
            &model,
            skill_folder.as_ref().map(|f| f.path()),
            command_env,
            &plan,
        );
        // The one call that starts every `claude` and `codex` the engine runs: writers, reviewers,
        // the planner, triage and direct answers all come through here.
        let mut command = Command::new(&invocation.program);
        command
            .args(&invocation.args)
            .current_dir(&request.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The worker gets its parent's variables without the ones that carry a sign-in or reach
        // an agent (see `nk_core::env`); what the engine sets below is set after, so it is never
        // lost.
        command.env_clear();
        command.envs(worker_env(std::env::vars_os(), request.runtime, &self.config.pass_env));
        // `nk` must be findable by the worker, and its `nk room run` must find the room the sandbox opened.
        if let Some(path) = path_with_nk(command_path(&command).as_deref(), std::env::current_exe().ok().as_deref().and_then(Path::parent)) {
            command.env("PATH", path);
        }
        // Only a room that is granted is named to the worker, as an absolute path (a relative one would mean a private room in the
        // worker's own workspace). The off switch goes with it, as the folder does: every `NK_` name is otherwise dropped.
        if let Some(grant) = self.config.room_grant() {
            for (name, value) in room_environment(&grant.dir, std::env::var_os("NK_ROOM")) {
                command.env(name, value);
            }
        }
        for (name, value) in &git_env {
            command.env(name, value);
        }
        // Each build tool uses nk's own cache folder, whatever the person's environment says.
        for (name, value) in &plan.cache_env {
            command.env(name, value);
        }
        // What the program itself needs set (for Claude, the person's memory turned off).
        for (name, value) in &invocation.env {
            command.env(name, value);
        }
        // The program is owned: it starts in a session of its own (no terminal to be stopped
        // on, see nk-proc) carrying a tag that everything it starts inherits. The tag is written
        // down before the start, so that an engine that dies in between leaves a program that
        // the next start can still find; the three numbers are written down right after it.
        let tag = nk_proc::new_tag();
        sink.emit(
            Some(&request.phase),
            Some(request.attempt),
            EventKind::ProcessStarted { pid: 0, started: 0, tag, role: ProcessRole::Worker },
        )?;
        let (child, owned) = nk_proc::start_owned_tagged(&mut command, tag)
            .map_err(|e| Fault::io(format!("cannot start {}: {e}", invocation.program.display())))?;
        let mut running = Running { child, owned, watch: None, over: false, status: None };
        let marked = sink.emit(
            Some(&request.phase),
            Some(request.attempt),
            EventKind::ProcessStarted { pid: owned.pid, started: owned.started, tag: owned.tag, role: ProcessRole::Worker },
        );
        if let Err(fault) = marked {
            running.end(sink, request);
            return Err(fault);
        }
        // Looks at the processes while the program runs, so that what it leaves behind after it
        // is gone (a command it put in a session of its own) can still be found and ended.
        let watch = nk_proc::Watch::start(&owned);
        if !watch.is_looking() {
            let message = "the program is not watched: the thread that looks at its processes could not be started, so what it leaves behind after it ends may not be found".to_string();
            let _ = sink.emit(Some(&request.phase), Some(request.attempt), EventKind::Note { level: Level::Warn, message });
        }
        running.watch = Some(watch);
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (running.child.stdin.take(), running.child.stdout.take(), running.child.stderr.take())
        else {
            running.end(sink, request);
            return Err(Fault::internal("child process has no pipes"));
        };

        // The prompt is written on its own thread so a program that does not read stdin
        // cannot block us; dropping the handle closes the pipe.
        let prompt = invocation.stdin;
        thread::spawn(move || {
            let mut stdin = stdin;
            let _ = stdin.write_all(prompt.as_bytes());
        });
        let (tx, rx) = mpsc::channel::<String>();
        thread::spawn(move || {
            pipe::pump_lines(stdout, pipe::MAX_LINE_BYTES, |line| tx.send(line).is_ok());
        });
        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::default();
        let stderr_thread = {
            let tail = Arc::clone(&stderr_tail);
            thread::spawn(move || {
                pipe::pump_lines(stderr, 64 * 1024, |line| {
                    let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                    if tail.len() == STDERR_KEEP {
                        tail.pop_front();
                    }
                    tail.push_back(line.trim_end().to_string());
                    true
                });
            })
        };

        let deadline = Instant::now() + request.timeout;
        let mut status: Option<ExitStatus> = None;
        let mut open = true;
        let mut drain_until = deadline;
        let end = loop {
            if cancel.is_cancelled() {
                break End::Cancelled;
            }
            if Instant::now() >= deadline {
                break End::TimedOut;
            }
            if open {
                match rx.recv_timeout(POLL) {
                    Ok(line) => {
                        // A confined Claude writer must prove, with its first event and
                        // before any model turn, that it is new enough to enforce the wall.
                        if awaiting_init {
                            match confine::check_init(&line) {
                                InitCheck::Pass => awaiting_init = false,
                                InitCheck::Wait => {}
                                InitCheck::Refuse(detail) => {
                                    running.end(sink, request);
                                    let exit = WorkerExit::Crashed { exit_code: None, detail: cut(&redactor.text(&detail), DETAIL_LIMIT) };
                                    return Ok(attempt_result(request, &stream, &model, exit, &redactor, &self.config));
                                }
                            }
                        }
                        for kind in stream.feed(&line) {
                            if let Err(fault) = sink.emit(Some(&request.phase), Some(request.attempt), redactor.kind(kind)) {
                                running.end(sink, request);
                                return Err(fault);
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => open = false,
                }
            } else {
                thread::sleep(POLL);
            }
            if status.is_none() && nk_proc::has_ended(&running.owned) {
                // The end is looked for without collecting the program: until it is collected
                // its number is its own, and so is the session it led, so whatever is left in
                // that session is certainly its (see `nk_proc::Owned`). Everything is ended
                // through the watch first (what it put in a session of its own, and what it
                // started that no look had seen), and the program is collected after.
                running.end(sink, request);
                match running.status {
                    Some(s) => {
                        status = Some(s);
                        drain_until = Instant::now() + DRAIN_AFTER_EXIT;
                    }
                    None => return Err(Fault::io(format!("cannot wait for {}", invocation.program.display()))),
                }
            }
            if let Some(s) = status
                && (!open || Instant::now() >= drain_until)
            {
                break End::Exited(s);
            }
        };

        let exit = match end {
            End::Cancelled => {
                running.end(sink, request);
                WorkerExit::Cancelled
            }
            End::TimedOut => {
                running.end(sink, request);
                WorkerExit::TimedOut
            }
            End::Exited(status) => {
                wait_briefly(&stderr_thread);
                let tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect::<Vec<_>>();
                classify(&stream.finish, status.code(), &redactor.text(&tail.join("\n")))
            }
        };
        Ok(attempt_result(request, &stream, &model, exit, &redactor, &self.config))
    }
}

/// Decides how a finished program ended from what its stream said and how it exited.
/// The `PATH` that `command` was given, once its environment is as the worker will have it.
fn command_path(command: &Command) -> Option<std::ffi::OsString> {
    command.get_envs().find(|(name, _)| *name == "PATH").and_then(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
}

/// The room's variables a worker is given: `NK_ROOM_DIR` with the granted folder, and `NK_ROOM` as the engine has it when it is
/// set (so that a person who turned the room off turned it off for the workers too).
fn room_environment(dir: &Path, off: Option<std::ffi::OsString>) -> Vec<(&'static str, std::ffi::OsString)> {
    let mut vars = vec![("NK_ROOM_DIR", dir.as_os_str().to_os_string())];
    vars.extend(off.filter(|value| !value.is_empty()).map(|value| ("NK_ROOM", value)));
    vars
}

/// `path` with `nk_dir` added at the end, when it is not already one of its folders (as written or
/// once links are followed). `None` when nothing needs to change: the folder is there, the folder is
/// not known, it is not an absolute path to a folder that is there (a relative entry would be looked
/// up in the worker's own workspace, where the repository could put an `nk`), or there is no `PATH`
/// to add to (a worker with none finds programs its own way, and a `PATH` made of one folder would
/// take every other program away). What is added is the folder's real path, links followed.
fn path_with_nk(path: Option<&std::ffi::OsStr>, nk_dir: Option<&Path>) -> Option<std::ffi::OsString> {
    let (path, nk_dir) = (path?, nk_dir?);
    if !nk_dir.is_absolute() {
        return None;
    }
    let wanted = nk_dir.canonicalize().ok().filter(|real| real.is_absolute() && real.is_dir())?;
    let there = std::env::split_paths(path).any(|folder| folder == nk_dir || folder == wanted || folder.canonicalize().ok().as_ref() == Some(&wanted));
    if there {
        return None;
    }
    let mut folders: Vec<PathBuf> = std::env::split_paths(path).collect();
    folders.push(wanted);
    std::env::join_paths(folders).ok()
}

fn classify(finish: &Option<Finish>, exit_code: Option<i32>, stderr_tail: &str) -> WorkerExit {
    let how = match exit_code {
        Some(code) => format!("exit code {code}"),
        None => "killed by a signal".to_string(),
    };
    let detail = match finish {
        Some(Finish::Success) if exit_code == Some(0) => return WorkerExit::Completed,
        Some(Finish::Success) => format!("the program reported success but ended with {how}"),
        Some(Finish::Failure(reason)) => format!("{reason} ({how})"),
        None => format!("the output ended without a final result ({how})"),
    };
    let detail = if stderr_tail.trim().is_empty() { detail } else { format!("{detail}; stderr: {stderr_tail}") };
    WorkerExit::Crashed { exit_code, detail: cut(&detail, DETAIL_LIMIT) }
}

/// Assembles the result from what the stream gave and how the program ended. The model
/// is the one the program reported, else the one requested; it is also the key for
/// computing a cost when the program reported none. A crash's words are cleaned here too: the
/// provider's reason was cleaned when the stream read it and the program's stderr before it was
/// joined to it, and this pass makes sure that nothing the redactor knows leaves in `AttemptFinished`.
fn attempt_result(
    request: &WorkRequest,
    stream: &Stream,
    requested_model: &str,
    exit: WorkerExit,
    redactor: &Redactor,
    config: &WorkerConfig,
) -> AttemptResult {
    let mut usage: Usage = stream.usage.clone();
    usage.provider = match request.runtime {
        Runtime::Claude => "anthropic",
        Runtime::Codex => "openai",
    }
    .to_string();
    let model = stream.model.as_deref().or(Some(requested_model).filter(|m| !m.is_empty()));
    usage.model = model.unwrap_or("default").to_string();
    price::fill_cost(&mut usage, model, &config.prices);
    AttemptResult { exit: redactor.exit(exit), usage, session: stream.session.clone(), final_text: redactor.text(&stream.final_text()) }
}

/// The program of one attempt: its handle, the three numbers that name it, and the watch that
/// remembers what it started. An agent starts each of its shell commands in a session of its
/// own, which one signal to the agent's group does not reach; `end` goes through the watch, and
/// so also finds what the agent left behind after it was gone.
struct Running {
    child: Child,
    owned: nk_proc::Owned,
    watch: Option<nk_proc::Watch>,
    /// Whether the program and what it started have been ended already.
    over: bool,
    /// How the program ended, once it has been collected.
    status: Option<ExitStatus>,
}

impl Running {
    /// Ends the program and everything proven to be its, and reaps it. When something that
    /// could be found is left, or the processes could not be listed, a `Note` says so. Done
    /// once: later calls do nothing.
    fn end(&mut self, sink: &dyn EventSink, request: &WorkRequest) {
        if let Some(message) = self.finish().as_ref().and_then(end_note) {
            let note = EventKind::Note { level: Level::Warn, message };
            let _ = sink.emit(Some(&request.phase), Some(request.attempt), note);
        }
    }

    fn finish(&mut self) -> Option<nk_proc::Ended> {
        if self.over {
            return None;
        }
        self.over = true;
        let ended = match self.watch.take() {
            Some(watch) => watch.end(),
            None => nk_proc::end_owned(&self.owned),
        };
        // Covers a signal that did not reach it; harmless when it is already gone.
        let _ = self.child.kill();
        self.status = self.child.wait().ok();
        Some(ended)
    }
}

impl Drop for Running {
    /// An attempt that is left in any other way (a panic, an early return) still ends what it
    /// started, quietly.
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// What to tell a person about how ending an attempt's processes went: `None` when everything
/// that could be found is gone and the processes could be looked at.
fn end_note(ended: &nk_proc::Ended) -> Option<String> {
    if !ended.looked {
        return Some(
            "the system's list of processes could not be read, so only the program and what was seen while it ran were ended; what it left behind may still be running"
                .to_string(),
        );
    }
    (ended.left > 0).then(|| format!("{} process(es) the program started are still running after it was ended", ended.left))
}

/// Gives a reader thread a moment to hit end of input so its last lines are not lost.
fn wait_briefly(handle: &thread::JoinHandle<()>) {
    let until = Instant::now() + Duration::from_millis(300);
    while !handle.is_finished() && Instant::now() < until {
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod sandbox_tests;
#[cfg(test)]
mod round2_tests;
#[cfg(test)]
mod round3_tests;
#[cfg(test)]
mod round4_tests;
#[cfg(test)]
mod round5_tests;
#[cfg(test)]
mod after_tests;
#[cfg(test)]
mod codex_start_tests;
#[cfg(test)]
mod claude_effort_tests;
#[cfg(test)]
mod reviewer_effort_tests;
#[cfg(test)]
mod room_heavy_commands_tests;
#[cfg(test)]
mod claude_projects_tests;
