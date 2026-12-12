//! What a confined writer is given or denied beyond its work directory, worked out at the
//! start of each attempt and handed to `command.rs` as a [`Plan`].
//!
//! - the system temp folders (writable);
//! - the build tools' caches (writable for the shell only; see `caches.rs`);
//! - the credential stores, the person's memories and past prompts, and the person's other
//!   working folders that a worker must not read (a read-only worker is given the same list);
//! - for a linked git worktree, the workspace's git pointer and the source repository's refs, config
//!   and hooks (not writable by the shell or the file tools);
//! - for a Codex permission profile, every writable folder with its symlinks resolved;
//! - the Claude Code version check: the file-tool write wall needs a minimum version.

use nk_core::{Fault, Outcome};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The oldest Claude Code whose `permissions.blockWritesOutsideWorkingDirectories` exists. An
/// older one ignores the key, so its file tools would be unconfined while everything says
/// confined. Documented as "2.1.314 or newer" in Claude Code's settings reference.
pub(crate) const MIN_CLAUDE_VERSION: [u64; 3] = [2, 1, 314];

/// What one confined attempt is given. Built in `report::plan_for`, used by `command.rs`, which
/// only formats it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The system temp folders: writable by both the shell and the file tools.
    pub(crate) temp: Vec<PathBuf>,
    /// The build tools' caches: writable by the shell only (for a Codex worker, which has one
    /// list, they become writable roots).
    pub(crate) tool_caches: Vec<PathBuf>,
    /// The variables that point each build tool at nk's own cache folder. Set on the worker's program after
    /// the environment it inherits.
    pub(crate) cache_env: Vec<(String, String)>,
    /// nk's own cache folders, made before a real attempt starts.
    pub(crate) cache_make: Vec<PathBuf>,
    /// nk's caches folder, which every folder of `cache_make` is inside (made without following a link).
    pub(crate) cache_root: Option<PathBuf>,
    /// The person's cargo config and where its copy goes, when there is one.
    pub(crate) cargo_config: Option<(PathBuf, PathBuf)>,
    /// The `.nk-keep` file in each of nk's tool folders: unwritable by the shell and the file tools, so that a
    /// worker can never empty, remove or rename the folder it is in.
    pub(crate) cache_keep: Vec<PathBuf>,
    /// Credential stores and memories that neither the shell nor the file tools may read.
    pub(crate) unreadable: Vec<PathBuf>,
    /// Paths inside the source repository's git folder that stay unwritable even though a
    /// linked worktree is otherwise allowed to write there.
    pub(crate) git_deny_write: Vec<PathBuf>,
    /// For a Codex permission profile only: everything the worker may write (the work
    /// directory, the temp folders, `writable_dirs` and the tool caches), each with its
    /// symlinks resolved (Codex refuses a symlinked writable root) and listed once.
    pub(crate) codex_writable: Vec<PathBuf>,
    /// The room's folder (`WorkerConfig::room_dir`) when it is there: written by the worker's own
    /// `nk room run`, and nothing else beside it. Writable by the shell and the file tools alike
    /// (and, for Codex, one of `codex_writable`).
    pub(crate) room: Vec<PathBuf>,
}

/// The system temp folders a confined writer may use: `/tmp`, `/private/tmp` (macOS), and the
/// process's own temp folder (`$TMPDIR`) as given and with symlinks resolved. Only ones that
/// exist, without a trailing slash, each once.
pub(crate) fn temp_folders() -> Vec<PathBuf> {
    let own = std::env::temp_dir();
    let candidates = [PathBuf::from("/tmp"), PathBuf::from("/private/tmp"), own.clone(), own.canonicalize().unwrap_or(own)];
    let mut out: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        let path = trim_slash(&candidate);
        if path.is_dir() && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// `path` without trailing slashes (the root stays `/`).
fn trim_slash(path: &Path) -> PathBuf {
    let text = path.display().to_string();
    let trimmed = if text.len() > 1 { text.trim_end_matches('/') } else { text.as_str() };
    PathBuf::from(trimmed)
}

/// Each path with its symlinks resolved (a path that does not exist is kept as written),
/// trailing slashes removed, listed once, in order. Codex refuses a symlinked writable root,
/// and the same folder reached two ways would be a duplicate key in its profile.
pub(crate) fn resolve_all<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for path in paths {
        let resolved = trim_slash(&path.canonicalize().unwrap_or_else(|_| path.clone()));
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

/// The real file a program name stands for: a name with no `/` is looked for, in order, in the
/// folders of `path_var` (the way the system would find it), and the first executable file found
/// is followed through every link it passes. `None` when it is not there. Codex needs this: it
/// starts a helper under the sandbox that runs ITS OWN PROGRAM again by the path it was started
/// with, and when that path goes through a link into a folder the hidden list names (the Codex
/// installer keeps its program in `~/.codex/packages` and links to it from `~/.local/bin`), the
/// sandbox refuses to read the link and the worker dies before it does anything. Started by its
/// real path the program needs no link to be read.
pub fn resolve_program(program: &Path, path_var: Option<&OsStr>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let is_executable_file = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let found = if program.components().count() > 1 || program.is_absolute() {
        Some(program.to_path_buf()).filter(|p| is_executable_file(p))
    } else {
        std::env::split_paths(path_var?).map(|dir| dir.join(program)).find(|candidate| is_executable_file(candidate))
    }?;
    found.canonicalize().ok()
}

/// What stays readable under `~/.claude` and `~/.codex`: the folders and files that hold the
/// person's skills, plugins, commands, agents, rules and instructions. Everything else there is
/// hidden, named or not: past prompts (`history.jsonl`), settings, shell snapshots, session
/// files, sign-ins, and whatever a later version of either program adds.
pub(crate) const KEEP_UNDER_PROGRAM_FOLDERS: [&str; 8] =
    ["skills", "plugins", "commands", "agents", "rules", "CLAUDE.md", "AGENTS.md", "prompts"];

/// What stays readable under `~/.alluka`: the person's own tools and the engine's folder (which
/// is listed in turn). Everything else there is hidden, named or not: the vault, the tracker, the
/// scheduler, the learnings, and whatever is added later.
pub(crate) const KEEP_UNDER_ALLUKA: [&str; 2] = ["bin", "engine"];

/// What stays readable under `~/.alluka/engine`: the folder the runs' workspaces are made in
/// (which is listed in turn). Everything else there is hidden: the serve settings (which may hold
/// a token), the runs' logs and whatever is added later, the room's folder too: its slot and ticket
/// files name the folder and the job of every heavy job on this Mac. A worker that is granted the
/// room (see [`room_grant`]) has that one folder taken off the hidden list again, and nothing else.
///
/// `caches` stays readable too: nk's own tool caches (`~/.alluka/engine/caches/<tool>`) are what a worker's
/// shell writes, and a folder that is both hidden and writable would be neither.
pub(crate) const KEEP_UNDER_ENGINE: [&str; 2] = ["worktrees", "caches"];

/// What a worker is granted of the room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoomGrant {
    /// The room's folder, absolute and with its links followed: readable, and not writable as a whole.
    pub dir: PathBuf,
    /// The folders a worker's own `nk room run` writes: `<room>/slots` and `<room>/tickets`, those that are there. The
    /// settings file `room.json` is in `dir` and is NOT writable: a worker that could write it could turn the limit off for
    /// the whole Mac, or make every job on it fail.
    pub write: Vec<PathBuf>,
}

/// Names that, found in a folder, show it is not a room but a folder with the engine's own things in it.
const NOT_A_ROOM: [&str; 3] = ["serve.json", "runs", "worktrees"];

/// The grant for the room folder `room_dir`, or `None` when there is none to give: the folder is not given, is not an absolute
/// path, is not there, is a home folder (one of `homes`) or has the engine's `serve.json`, `runs` or `worktrees` in it (a
/// `NK_ROOM_DIR` that names `~/.alluka/engine` must never open the runs' logs). Any other room folder is granted for what a
/// worker's `nk room run` writes, which is `slots` and `tickets` and nothing else.
pub(crate) fn room_grant(room_dir: Option<&Path>, homes: &[PathBuf]) -> Option<RoomGrant> {
    let dir = room_dir?;
    if !dir.is_absolute() {
        return None;
    }
    let dir = dir.canonicalize().ok().filter(|d| d.is_dir())?;
    if homes.iter().any(|home| home.canonicalize().ok().is_some_and(|home| home == dir)) || NOT_A_ROOM.iter().any(|name| dir.join(name).exists()) {
        return None;
    }
    let write: Vec<PathBuf> =
        ["slots", "tickets"].iter().filter_map(|name| dir.join(name).canonicalize().ok().filter(|d| d.is_dir() && d.starts_with(&dir))).collect();
    Some(RoomGrant { dir, write })
}

/// What else decides the hidden list besides the home folder.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HiddenInputs<'a> {
    /// The runs folder, when the person moved it with a setting: hidden whole when it exists.
    pub(crate) runs_dir: Option<&'a Path>,
    /// The worktrees folder, when the person moved it: every entry of it is hidden except the
    /// attempt's own workspace, just as in the default place under `~/.alluka/engine`.
    pub(crate) worktrees_dir: Option<&'a Path>,
    /// The attempt's work directory: the one entry of a worktrees folder that stays readable is
    /// the one that holds it. With none, every entry is hidden.
    pub(crate) workdir: Option<&'a Path>,
    /// Files and folders the person's environment names as a sign-in or configuration of a tool
    /// (see [`named_by_env`]); each is hidden when it exists.
    pub(crate) named: &'a [PathBuf],
}

/// The files and folders that `KUBECONFIG` (a `:`-separated list), `DOCKER_CONFIG`,
/// `NPM_CONFIG_USERCONFIG` and `PIP_CONFIG_FILE` name in `env`, when they are absolute paths that
/// exist. Only names are looked at; nothing is opened.
pub(crate) fn named_by_env(env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for variable in ["KUBECONFIG", "DOCKER_CONFIG", "NPM_CONFIG_USERCONFIG", "PIP_CONFIG_FILE"] {
        let Some(value) = env(variable) else { continue };
        for part in value.split(':').filter(|p| !p.is_empty()) {
            let path = PathBuf::from(part);
            if path.is_absolute() && path.exists() && !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// The paths a worker cannot read by default, relative to the home folder: those that exist.
///
/// - Credential stores: `.ssh`, `.aws`, `.gnupg`, `.kube`, `.docker/config.json`, `.netrc`,
///   `.pypirc`, `.config/gh`, `.config/gcloud`, `.config/linear`, `.azure`, `.cargo/credentials.toml`,
///   `Library/Keychains`, the two programs' own sign-in files (`.codex/auth.json`,
///   `.claude/.credentials.json`) and `.npmrc`, which is on the list because the probes showed
///   `npm ls` and `bun add` work without it (a private registry that needs its token will not).
/// - The person's own secrets and sign-ins in the places Nanika keeps them: `.alluka/secrets`
///   (a folder), `.alluka/secrets.env`, `.alluka/youtube-oauth.json`, `.config/crew` (the
///   app's sign-in on this computer), `.config/nanika-secrets`.
/// - The person's memories and past sessions: `.claude/projects`, `.claude.json`,
///   `.codex/sessions` and `.codex/memories`. (Letting a Claude attempt read the one folder of `.claude/projects` that holds its
///   own saved tool outputs, by hiding the folder entry by entry, broke argv on a real home. The folder is hidden whole for
///   every attempt, Claude's too.)
/// - Shell and tool histories (`.zsh_history`, `.bash_history`, `.zsh_sessions`,
///   `.python_history`, `.node_repl_history`, `.psql_history`, `.lesshst`, `.viminfo`), the
///   git credential files (`.gitconfig-credentials`, `.git-credentials`), other services'
///   sign-ins (`.config/op`, `.config/fly`, `.fly`, `.vercel`, `.netlify`) and the browsers'
///   cookies and profiles (`Library/Cookies`, `Library/Application Support/Google/Chrome`,
///   `Library/Application Support/Firefox`).
/// - Round 4's additions: `.config/git/credentials`, `.config/stripe`, `.sentryclirc`,
///   `.m2/settings.xml`, `.gradle/gradle.properties`, `.config/pip`, `.config/pypoetry`,
///   `Library/Mail`, `Library/Messages`, `Library/Safari`, and under `Library/Application
///   Support` the folders `BraveSoftware`, `Arc`, `Microsoft Edge`, `Slack`, `discord`,
///   `Signal`, `Telegram Desktop`, `1Password` and `Bitwarden`. `~/.gitconfig` stays readable:
///   git needs it.
/// - Every entry directly under `~/.claude` and `~/.codex` except [`KEEP_UNDER_PROGRAM_FOLDERS`],
///   every entry under `~/.alluka` except [`KEEP_UNDER_ALLUKA`], every entry under
///   `~/.alluka/engine` except [`KEEP_UNDER_ENGINE`], and every entry of a worktrees folder
///   except the attempt's own workspace (`inputs.workdir`), found by listing names. Nothing is
///   opened, so a file the person cannot read is listed all the same.
/// - What `inputs` adds: a moved runs folder, a moved worktrees folder (listed like the default
///   one), and the files the environment names (`inputs.named`).
///
/// The list can still hold a folder above the attempt's workspace (a moved worktrees folder under
/// `~/.alluka/engine`, say); [`finish`] opens it up.
///
/// Fails, with a plain sentence, when one of the listed folders exists and cannot be listed: a
/// list that came out short because of that would be no wall at all.
pub(crate) fn hidden_list(home: Option<&Path>, inputs: &HiddenInputs<'_>) -> Outcome<Vec<PathBuf>> {
    hidden_list_noted(home, inputs).map(|(list, _)| list)
}

/// [`hidden_list`] and the plain sentences the walk of the person's code folders has for the attempt's log (fix round 1, W3): a code
/// folder with more folders than its budget leaves some `.env` files off the list, and that is said, never silent.
pub(crate) fn hidden_list_noted(home: Option<&Path>, inputs: &HiddenInputs<'_>) -> Outcome<(Vec<PathBuf>, Vec<String>)> {
    let mut notes: Vec<String> = Vec::new();
    const RELATIVE: [&str; 62] = [
        ".ssh",
        ".aws",
        ".gnupg",
        ".kube",
        ".docker/config.json",
        ".netrc",
        ".pypirc",
        ".npmrc",
        ".config/gh",
        ".config/gcloud",
        ".config/linear",
        ".azure",
        ".codex/auth.json",
        ".claude/.credentials.json",
        ".cargo/credentials.toml",
        "Library/Keychains",
        ".alluka/secrets",
        ".alluka/secrets.env",
        ".alluka/youtube-oauth.json",
        ".config/crew",
        ".config/nanika-secrets",
        ".claude/projects",
        ".claude.json",
        ".codex/sessions",
        ".codex/memories",
        ".zsh_history",
        ".bash_history",
        ".zsh_sessions",
        ".python_history",
        ".node_repl_history",
        ".psql_history",
        ".lesshst",
        ".viminfo",
        ".gitconfig-credentials",
        ".git-credentials",
        ".config/op",
        ".config/fly",
        ".fly",
        ".vercel",
        ".netlify",
        "Library/Cookies",
        "Library/Application Support/Google/Chrome",
        "Library/Application Support/Firefox",
        ".config/git/credentials",
        ".config/stripe",
        ".sentryclirc",
        ".m2/settings.xml",
        ".gradle/gradle.properties",
        ".config/pip",
        ".config/pypoetry",
        "Library/Mail",
        "Library/Messages",
        "Library/Safari",
        "Library/Application Support/BraveSoftware",
        "Library/Application Support/Arc",
        "Library/Application Support/Microsoft Edge",
        "Library/Application Support/Slack",
        "Library/Application Support/discord",
        "Library/Application Support/Signal",
        "Library/Application Support/Telegram Desktop",
        "Library/Application Support/1Password",
        "Library/Application Support/Bitwarden",
    ];
    let mut out: Vec<PathBuf> = Vec::new();
    let add = |path: PathBuf, out: &mut Vec<PathBuf>| {
        if !out.contains(&path) {
            out.push(path);
        }
    };
    if let Some(home) = home {
        for rel in RELATIVE {
            let path = home.join(rel);
            if path.exists() {
                add(path, &mut out);
            }
        }
        // More sign-in folders, and the `.env` files of other repositories (see `extra_walls`).
        let extra = crate::extra_walls::extra_hidden(home, inputs.workdir);
        notes.extend(extra.notes);
        for path in extra.paths {
            add(path, &mut out);
        }
        for (folder, keep) in [(".claude", &KEEP_UNDER_PROGRAM_FOLDERS[..]), (".codex", &KEEP_UNDER_PROGRAM_FOLDERS[..]), (".alluka", &KEEP_UNDER_ALLUKA[..]), (".alluka/engine", &KEEP_UNDER_ENGINE[..])] {
            for path in list_except(&home.join(folder), &|name| keep.iter().any(|k| name == *k))? {
                add(path, &mut out);
            }
        }
    }
    // The folders runs' workspaces are made in: the default one (kept readable above, but only
    // as a folder) and a moved one. Each entry is hidden except the attempt's own workspace.
    let default_worktrees = home.map(|h| h.join(".alluka/engine/worktrees"));
    let mut worktrees: Vec<PathBuf> = default_worktrees.into_iter().collect();
    if let Some(moved) = inputs.worktrees_dir.map(trim_slash)
        && !worktrees.contains(&moved)
    {
        worktrees.push(moved);
    }
    for folder in &worktrees {
        for path in list_except(folder, &|name| inputs.workdir.is_some_and(|work| holds(&folder.join(name), work)))? {
            add(path, &mut out);
        }
    }
    if let Some(runs) = inputs.runs_dir.map(trim_slash)
        && runs.exists()
    {
        add(runs, &mut out);
    }
    for path in inputs.named {
        if path.exists() {
            add(path.clone(), &mut out);
        }
    }
    Ok((out, notes))
}

/// [`hidden_list`] with nothing moved, no work directory and no named files: the list a bare
/// home folder gives.
pub(crate) fn try_hidden(home: Option<&Path>) -> Outcome<Vec<PathBuf>> {
    hidden_list(home, &HiddenInputs::default())
}

/// Every entry directly under `dir` whose name `keep` does not accept, sorted. A folder that is
/// not there has nothing to hide; one that is there and cannot be listed is a failure.
fn list_except(dir: &Path, keep: &dyn Fn(&OsStr) -> bool) -> Outcome<Vec<PathBuf>> {
    if std::fs::symlink_metadata(dir).is_err() {
        return Ok(Vec::new());
    }
    let mut named: Vec<PathBuf> = Vec::new();
    for path in entries_of(dir)? {
        if path.file_name().is_some_and(|name| !keep(name)) {
            named.push(path);
        }
    }
    Ok(named)
}

/// Every entry directly under `dir`, sorted, as whole paths. Fails when `dir` cannot be listed.
fn entries_of(dir: &Path) -> Outcome<Vec<PathBuf>> {
    let listing = std::fs::read_dir(dir).map_err(|e| unlistable(dir, &e))?;
    let mut found: Vec<PathBuf> = Vec::new();
    for entry in listing {
        found.push(entry.map_err(|e| unlistable(dir, &e))?.path());
    }
    found.sort();
    Ok(found)
}

/// Whether `entry` is `work` or a folder above it, with the symlinks of either followed when they
/// can be.
fn holds(entry: &Path, work: &Path) -> bool {
    if work.starts_with(entry) {
        return true;
    }
    match (entry.canonicalize(), work.canonicalize()) {
        (Ok(entry), Ok(work)) => work.starts_with(entry),
        _ => false,
    }
}

/// Whether `entry` is `work` itself, by name or with the symlinks of either followed.
fn is_work(entry: &Path, work: &Path) -> bool {
    entry == work || matches!((entry.canonicalize(), work.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Opens `path`, a hidden folder that holds `work`, level by level: every entry in it is added to
/// `out` except the way down to `work`, which is opened in turn. When `path` is `work` itself
/// nothing is added. A folder on the way that cannot be listed is a failure.
fn open_way(path: &Path, work: &Path, out: &mut Vec<PathBuf>) -> Outcome<()> {
    if is_work(path, work) {
        return Ok(());
    }
    for entry in entries_of(path)? {
        if holds(&entry, work) {
            open_way(&entry, work, out)?;
        } else {
            out.push(entry);
        }
    }
    Ok(())
}

/// The failure when a hidden path is not whole.
fn not_whole(path: &Path) -> Fault {
    Fault::invalid(format!(
        "the hidden path `{}` is not a whole path (it does not start at the root), so it cannot be applied for certain. The worker was not started, because a path that is skipped is a file that stays readable. Give the whole path",
        path.display()
    ))
}

/// `path` resolved through links as far as it exists. A path that is there is resolved whole. When
/// its last part (or more) is not there yet, the nearest folder above it that is there is resolved
/// and the missing parts are put back on, so a file that does not exist yet is known by the
/// spelling it will have once it appears (`/project/link/new-token` is `/project/data/new-token`
/// when `link` leads to `data`). `None` when nothing of it can be resolved.
fn resolve_as_far_as_it_exists(path: &Path) -> Option<PathBuf> {
    if let Ok(whole) = path.canonicalize() {
        return Some(whole);
    }
    let mut missing: Vec<&OsStr> = Vec::new();
    let mut cursor = path;
    loop {
        missing.push(cursor.file_name()?);
        cursor = cursor.parent()?;
        if let Ok(mut resolved) = cursor.canonicalize() {
            for part in missing.iter().rev() {
                resolved.push(part);
            }
            return Some(resolved);
        }
    }
}

/// Makes a hidden list ready to hand to a worker, for an attempt working in `workdir`:
///
/// - every path must be whole (absolute): one that is not fails the attempt, it is never skipped;
/// - a path that is the attempt's workspace or a folder above it is opened level by level, hiding
///   everything in it except the way down to the workspace (so a worker can always reach its
///   own work, wherever the worktrees folder was moved to);
/// - every path is written as given and, when the path it resolves to through links differs, as
///   that too (unless that is a folder that holds the workspace). A path whose last part is not
///   there yet is resolved as far as it exists: the folder above it is resolved through links and
///   the last part put back on, so the file is hidden under both spellings when it appears;
/// - each path is listed once, in order.
pub(crate) fn finish(list: Vec<PathBuf>, workdir: Option<&Path>) -> Outcome<Vec<PathBuf>> {
    let mut opened: Vec<PathBuf> = Vec::new();
    for path in list {
        if !path.is_absolute() {
            return Err(not_whole(&path));
        }
        match workdir {
            Some(work) if holds(&path, work) => open_way(&path, work, &mut opened)?,
            _ => opened.push(path),
        }
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for path in opened {
        let resolved = resolve_as_far_as_it_exists(&path).filter(|r| *r != path && !workdir.is_some_and(|work| holds(r, work)));
        for candidate in std::iter::once(path).chain(resolved) {
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    Ok(out)
}

/// The failure when a folder cannot be listed.
fn unlistable(dir: &Path, error: &std::io::Error) -> Fault {
    Fault::io(format!(
        "cannot list {} to decide which of its files a worker must not read ({error}). The worker was not started, because without that list it would have no protection. Fix the folder's permissions and try again",
        dir.display()
    ))
}

/// The hidden list as far as it can be made now, left empty when it cannot be listed. Only a
/// first value for a configuration; each attempt makes the list again with [`hidden_list`] and
/// fails when that cannot be done.
pub(crate) fn default_unreadable(home: Option<&Path>) -> Vec<PathBuf> {
    try_hidden(home).unwrap_or_default()
}

/// The `Read(...)` permission rules that deny `paths`: each path as itself and as everything
/// under it. Claude Code writes an absolute path in a rule with two leading slashes
/// (`Read(//Users/example/.ssh/**)`). Relative paths are skipped; they would mean something else
/// (a hidden list made by [`finish`] never holds one).
pub(crate) fn read_deny_rules(paths: &[PathBuf]) -> Vec<String> {
    let mut rules = Vec::new();
    for path in paths.iter().filter(|p| p.is_absolute()) {
        let text = path.display().to_string();
        let text = text.trim_end_matches('/');
        rules.push(format!("Read(/{text})"));
        rules.push(format!("Read(/{text}/**)"));
    }
    rules
}

/// When `workdir` is a linked git worktree, the paths a worker must not write, with its shell or
/// with its file tools: the workspace's own `.git` file, everything under the
/// worktree's git folder (`<common>/worktrees/<id>`: its `commondir`, `gitdir`, `HEAD`, index and
/// the rest), and the WHOLE common git folder (not a list of names in it).
/// Git follows `.git` and `commondir` wherever they point, and the engine's own git (which is not
/// sandboxed) used to run, as the person, whatever a repository the worker pointed them at had in
/// its config. The engine makes the commits, so a worker has no use for writing any of these: `git
/// status`, `diff`, `log` and `show` read them, and still work; `git add` and `git commit` in the
/// worker's shell no longer do. Empty when `workdir` is not a linked worktree or git cannot say.
pub(crate) fn git_deny_write(workdir: &Path) -> Vec<PathBuf> {
    let output = Command::new("git")
        // A repository's `core.fsmonitor` can name a command; never run one here.
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"])
        .current_dir(workdir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => linked_walls(&String::from_utf8_lossy(&out.stdout), workdir),
        _ => Vec::new(),
    }
}

/// Reads the two lines `git rev-parse --git-dir --git-common-dir` prints. When they differ the
/// folder is a linked worktree and the paths of [`git_deny_write`] are returned: `<workdir>/.git`,
/// the worktree's git folder, and the whole common git folder (everything under it).
pub(crate) fn linked_walls(output: &str, workdir: &Path) -> Vec<PathBuf> {
    let mut lines = output.lines().map(str::trim);
    let (Some(git_dir), Some(common)) = (lines.next(), lines.next()) else { return Vec::new() };
    if git_dir.is_empty() || common.is_empty() || git_dir == common {
        return Vec::new();
    }
    // The WHOLE common folder, not a list of names in it: a worker that could write another run's
    // `worktrees/<id>/HEAD`, or the shared `index`, `info`, `logs` or `rebase-merge`, could steer another run's commit. The
    // worker's git only reads the folder, so nothing is lost but the writes `git add`, `stash` and `restore` need.
    vec![workdir.join(".git"), PathBuf::from(git_dir), PathBuf::from(common)]
}

/// The `Edit(...)` and `Write(...)` permission rules that deny `paths` to the file tools: each path as itself and as everything
/// under it, in the same form as [`read_deny_rules`] (an absolute path with a second leading slash, which is how Claude Code
/// writes one). `Edit` is the rule Claude Code applies to every tool that changes a file; `Write` is named too, so that the
/// tool is refused whichever of the two a Claude Code reads. Relative paths are skipped.
pub(crate) fn write_deny_rules(paths: &[PathBuf]) -> Vec<String> {
    let mut rules = Vec::new();
    for path in paths.iter().filter(|p| p.is_absolute()) {
        let text = path.display().to_string();
        let text = text.trim_end_matches('/');
        for tool in ["Edit", "Write"] {
            rules.push(format!("{tool}(/{text})"));
            rules.push(format!("{tool}(/{text}/**)"));
        }
    }
    rules
}

/// What to do with the first line Claude Code prints.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InitCheck {
    /// An init event from a new enough Claude Code: carry on.
    Pass,
    /// Not decided yet (a hook's progress line before init): look at the next line.
    Wait,
    /// Stop the child and fail the attempt with this explanation.
    Refuse(String),
}

/// Checks a line of Claude Code's stream for confined writers. The first event must be
/// `{"type":"system","subtype":"init","claude_code_version":"X.Y.Z",...}` with a version at or
/// above [`MIN_CLAUDE_VERSION`] (the field name was read from a live stream of 2.1.322). A
/// `system` event whose subtype starts with `hook` may come first and is waited past. Anything
/// else, including a line that is not JSON, is refused: nothing is assumed about a version that
/// was not stated.
pub(crate) fn check_init(line: &str) -> InitCheck {
    let advice = format!(
        "Upgrade Claude Code to {} or newer, or set `claude_write_sandbox` to `Off` to run writers unconfined.",
        version_text(&MIN_CLAUDE_VERSION)
    );
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return InitCheck::Refuse(format!(
            "the first output of Claude Code was not an event, so its version could not be checked, and the file-tool write wall needs {} or newer. {advice}",
            version_text(&MIN_CLAUDE_VERSION)
        ));
    };
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let subtype = value.get("subtype").and_then(|v| v.as_str()).unwrap_or("");
    if kind == "system" && subtype.starts_with("hook") {
        return InitCheck::Wait;
    }
    if kind != "system" || subtype != "init" {
        return InitCheck::Refuse(format!(
            "the first event of Claude Code was `{kind}` and not its init event, so its version could not be checked, and the file-tool write wall needs {} or newer. {advice}",
            version_text(&MIN_CLAUDE_VERSION)
        ));
    }
    match value.get("claude_code_version").and_then(|v| v.as_str()) {
        None => InitCheck::Refuse(format!(
            "Claude Code did not report its version in its init event, and the file-tool write wall needs {} or newer. {advice}",
            version_text(&MIN_CLAUDE_VERSION)
        )),
        Some(text) => match parse_version(text) {
            Some(version) if version >= MIN_CLAUDE_VERSION => InitCheck::Pass,
            Some(_) => InitCheck::Refuse(format!(
                "Claude Code {text} is older than {}: it ignores the `blockWritesOutsideWorkingDirectories` setting, so the file tools would not be confined. {advice}",
                version_text(&MIN_CLAUDE_VERSION)
            )),
            None => InitCheck::Refuse(format!(
                "Claude Code reported a version this crate cannot read (`{text}`), so the file-tool write wall cannot be trusted. {advice}"
            )),
        },
    }
}

/// `2.1.322` (or `2.1.322-beta.1`, or `2.1`) as numbers. `None` when the first two parts are not numbers.
pub(crate) fn parse_version(text: &str) -> Option<[u64; 3]> {
    let mut out = [0u64; 3];
    for (i, part) in text.trim().trim_start_matches('v').split('.').take(3).enumerate() {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        match digits.parse() {
            Ok(n) => out[i] = n,
            Err(_) if i >= 2 => {}
            Err(_) => return None,
        }
    }
    Some(out)
}

fn version_text(v: &[u64; 3]) -> String {
    format!("{}.{}.{}", v[0], v[1], v[2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn init(version: &str) -> String {
        format!(r#"{{"type":"system","subtype":"init","claude_code_version":"{version}","model":"m"}}"#)
    }

    #[test]
    fn an_init_event_at_or_above_the_minimum_passes() {
        assert_eq!(check_init(&init("2.1.314")), InitCheck::Pass);
        assert_eq!(check_init(&init("2.1.322")), InitCheck::Pass);
        assert_eq!(check_init(&init("2.2.0")), InitCheck::Pass);
        assert_eq!(check_init(&init("3.0.0")), InitCheck::Pass);
        assert_eq!(check_init(&init("2.1.400-beta.2")), InitCheck::Pass);
    }

    #[test]
    fn an_older_claude_code_is_refused_with_what_to_do() {
        for old in ["2.1.313", "2.0.999", "1.9.9", "2.1"] {
            match check_init(&init(old)) {
                InitCheck::Refuse(why) => {
                    assert!(why.contains(old) && why.contains("2.1.314"), "{why}");
                    assert!(why.contains("Upgrade Claude Code") && why.contains("`Off`"), "{why}");
                }
                other => panic!("{old}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_first_event_that_does_not_state_a_version_is_refused() {
        let no_version = r#"{"type":"system","subtype":"init","model":"m"}"#;
        assert!(matches!(check_init(no_version), InitCheck::Refuse(why) if why.contains("did not report its version")));
        let assistant = r#"{"type":"assistant","message":{"content":[]}}"#;
        assert!(matches!(check_init(assistant), InitCheck::Refuse(why) if why.contains("`assistant`") && why.contains("init event")));
        let result = r#"{"type":"result","subtype":"success"}"#;
        assert!(matches!(check_init(result), InitCheck::Refuse(_)));
        assert!(matches!(check_init("not json at all"), InitCheck::Refuse(why) if why.contains("not an event")));
        assert!(matches!(check_init(""), InitCheck::Refuse(_)));
        let garbled = init("banana");
        assert!(matches!(check_init(&garbled), InitCheck::Refuse(why) if why.contains("banana")));
        let other_system = r#"{"type":"system","subtype":"status"}"#;
        assert!(matches!(check_init(other_system), InitCheck::Refuse(_)));
    }

    #[test]
    fn a_hook_progress_line_may_come_before_init() {
        assert_eq!(check_init(r#"{"type":"system","subtype":"hook_started","hook_name":"x"}"#), InitCheck::Wait);
        assert_eq!(check_init(r#"{"type":"system","subtype":"hook_response"}"#), InitCheck::Wait);
    }

    #[test]
    fn versions_parse_with_suffixes_and_missing_parts() {
        assert_eq!(parse_version("2.1.322"), Some([2, 1, 322]));
        assert_eq!(parse_version("v2.1.322"), Some([2, 1, 322]));
        assert_eq!(parse_version(" 2.1.322-beta.1 "), Some([2, 1, 322]));
        assert_eq!(parse_version("2.1"), Some([2, 1, 0]));
        assert_eq!(parse_version("2.x.3"), None);
        assert_eq!(parse_version("x"), None);
        assert_eq!(parse_version(""), None);
        assert!(MIN_CLAUDE_VERSION < [2, 1, 322] && [2, 1, 99] < MIN_CLAUDE_VERSION);
    }

    #[test]
    fn read_rules_name_each_path_and_everything_under_it_with_two_leading_slashes() {
        let rules = read_deny_rules(&["/Users/example/.ssh".into(), "/Users/example/.npmrc/".into(), "relative/skipped".into()]);
        assert_eq!(
            rules,
            ["Read(//Users/example/.ssh)", "Read(//Users/example/.ssh/**)", "Read(//Users/example/.npmrc)", "Read(//Users/example/.npmrc/**)"]
        );
        assert!(read_deny_rules(&[]).is_empty());
    }

    #[test]
    fn default_unreadable_is_the_existing_stores_in_the_agreed_list() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        for dir in [".ssh", ".config/gh", "Library/Keychains"] {
            fs::create_dir_all(h.join(dir)).unwrap_or_else(|e| panic!("{e}"));
        }
        for file in [".npmrc", ".docker/config.json", ".cargo/credentials.toml", ".codex/auth.json"] {
            if let Some(parent) = h.join(file).parent() {
                fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{e}"));
            }
            fs::write(h.join(file), "").unwrap_or_else(|e| panic!("{e}"));
        }
        let got: Vec<String> = default_unreadable(Some(h)).iter().map(|p| p.strip_prefix(h).unwrap_or(p).display().to_string()).collect();
        assert_eq!(got, [".ssh", ".docker/config.json", ".npmrc", ".config/gh", ".codex/auth.json", ".cargo/credentials.toml", "Library/Keychains"]);
        assert!(default_unreadable(None).is_empty());
        let empty = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert!(default_unreadable(Some(empty.path())).is_empty());
    }

    #[test]
    fn the_new_paths_follow_the_old_ones_in_a_fixed_order() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        for dir in [".ssh", ".alluka/secrets", ".config/crew", ".claude/projects", ".codex/sessions", ".codex/memories"] {
            fs::create_dir_all(h.join(dir)).unwrap_or_else(|e| panic!("{e}"));
        }
        fs::write(h.join(".claude.json"), "").unwrap_or_else(|e| panic!("{e}"));
        let got: Vec<String> = default_unreadable(Some(h)).iter().map(|p| p.strip_prefix(h).unwrap_or(p).display().to_string()).collect();
        assert_eq!(got, [".ssh", ".alluka/secrets", ".config/crew", ".claude/projects", ".claude.json", ".codex/sessions", ".codex/memories"]);
    }

    #[test]
    fn everything_under_the_program_folders_is_hidden_except_the_keep_list() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        for folder in [".claude", ".codex"] {
            for keep in ["skills", "plugins", "commands", "agents", "rules", "prompts"] {
                fs::create_dir_all(h.join(folder).join(keep)).unwrap_or_else(|e| panic!("{e}"));
            }
            for file in ["CLAUDE.md", "AGENTS.md", "history.jsonl", "settings.json", "config.toml", "shell-snapshots", "a-future-file", "authors"] {
                fs::write(h.join(folder).join(file), "").unwrap_or_else(|e| panic!("{e}"));
            }
        }
        let got = try_hidden(Some(h)).unwrap_or_else(|e| panic!("{e}"));
        for folder in [".claude", ".codex"] {
            for hidden in ["history.jsonl", "settings.json", "config.toml", "shell-snapshots", "a-future-file", "authors"] {
                assert!(got.contains(&h.join(folder).join(hidden)), "{folder}/{hidden} should be hidden: {got:?}");
            }
            for open in ["skills", "plugins", "commands", "agents", "rules", "prompts", "CLAUDE.md", "AGENTS.md"] {
                assert!(!got.contains(&h.join(folder).join(open)), "{folder}/{open} is on the keep list: {got:?}");
            }
        }
    }

    #[test]
    fn the_histories_and_the_other_services_sign_ins_are_hidden_when_they_exist() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let dirs = [".zsh_sessions", ".config/op", ".config/fly", ".fly", ".vercel", ".netlify", "Library/Cookies", "Library/Application Support/Google/Chrome", "Library/Application Support/Firefox"];
        for dir in dirs {
            fs::create_dir_all(h.join(dir)).unwrap_or_else(|e| panic!("{e}"));
        }
        let files = [".zsh_history", ".bash_history", ".python_history", ".node_repl_history", ".psql_history", ".lesshst", ".viminfo", ".gitconfig-credentials", ".git-credentials"];
        for file in files {
            fs::write(h.join(file), "").unwrap_or_else(|e| panic!("{e}"));
        }
        let got = try_hidden(Some(h)).unwrap_or_else(|e| panic!("{e}"));
        for rel in dirs.iter().chain(files.iter()) {
            assert!(got.contains(&h.join(rel)), "{rel} should be hidden: {got:?}");
        }
        // Not there, not listed; and a folder that is not on the list stays open.
        fs::create_dir_all(h.join("Library/Application Support/Other")).unwrap_or_else(|e| panic!("{e}"));
        let again = try_hidden(Some(h)).unwrap_or_else(|e| panic!("{e}"));
        assert!(!again.contains(&h.join("Library/Application Support/Other")), "{again:?}");
        assert!(!again.contains(&h.join(".aws")), "{again:?}");
    }

    #[test]
    fn a_program_folder_that_cannot_be_listed_is_a_failure_and_never_an_empty_list() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let dir = h.join(".claude");
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        fs::write(dir.join("history.jsonl"), "").unwrap_or_else(|e| panic!("{e}"));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap_or_else(|e| panic!("{e}"));
        let failed = try_hidden(Some(h));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
        match failed {
            Err(fault) => assert!(fault.message.contains(".claude") && fault.message.contains("not started"), "{}", fault.message),
            // Running as a user that can list anything (root) cannot show this case.
            Ok(list) => assert!(list.contains(&dir.join("history.jsonl")), "{list:?}"),
        }
    }

    #[test]
    fn temp_folders_exist_have_no_trailing_slash_and_are_listed_once() {
        let folders = temp_folders();
        assert!(!folders.is_empty());
        for folder in &folders {
            let text = folder.display().to_string();
            assert!(folder.is_dir() && (text == "/" || !text.ends_with('/')), "{text}");
        }
        let mut sorted = folders.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), folders.len());
    }

    #[test]
    fn resolve_all_follows_symlinks_trims_slashes_and_lists_each_folder_once() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let real = root.path().join("real");
        fs::create_dir_all(&real).unwrap_or_else(|e| panic!("{e}"));
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap_or_else(|e| panic!("{e}"));
        let canonical = real.canonicalize().unwrap_or_default();
        let given = [link.clone(), real.clone(), PathBuf::from(format!("{}/", real.display())), PathBuf::from("/nonexistent/zzz/"), PathBuf::from("/nonexistent/zzz")];
        let got = resolve_all(&given);
        assert_eq!(got, [canonical, PathBuf::from("/nonexistent/zzz")]);
        assert!(resolve_all(&[]).is_empty());
    }

    #[test]
    fn linked_walls_is_empty_for_a_plain_repository_and_names_the_pointer_and_the_shared_folders_for_a_worktree() {
        let work = Path::new("/w");
        assert!(linked_walls("/r/.git\n/r/.git\n", work).is_empty());
        assert!(linked_walls("", work).is_empty());
        assert!(linked_walls("/r/.git\n", work).is_empty());
        assert_eq!(
            linked_walls("/r/.git/worktrees/w\n/r/.git\n", work),
            [
                PathBuf::from("/w/.git"),
                PathBuf::from("/r/.git/worktrees/w"),
                PathBuf::from("/r/.git"),
            ]
        );
    }

    #[test]
    fn write_deny_rules_name_edit_and_write_for_a_path_and_everything_under_it_and_skip_relative_paths() {
        let rules = write_deny_rules(&["/w/.git".into(), "/r/.git/worktrees/w/".into(), "relative/skipped".into()]);
        assert_eq!(
            rules,
            [
                "Edit(//w/.git)",
                "Edit(//w/.git/**)",
                "Write(//w/.git)",
                "Write(//w/.git/**)",
                "Edit(//r/.git/worktrees/w)",
                "Edit(//r/.git/worktrees/w/**)",
                "Write(//r/.git/worktrees/w)",
                "Write(//r/.git/worktrees/w/**)",
            ]
        );
        assert!(write_deny_rules(&[]).is_empty());
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn git_deny_write_finds_the_refs_of_a_real_linked_worktree_and_nothing_for_other_folders() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let repo = root.path().join("repo");
        let work = root.path().join("work");
        fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a"), "a").unwrap_or_else(|e| panic!("{e}"));
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        git(&repo, &["worktree", "add", "-q", &work.display().to_string(), "-b", "nk/run"]);

        let denied = git_deny_write(&work);
        let common = repo.join(".git").canonicalize().unwrap_or_default();
        assert_eq!(denied.len(), 3, "{denied:?}");
        // The workspace's own `.git` file, and the worktree's git folder: `<common>/worktrees/<id>`.
        assert_eq!(denied[0], work.join(".git"), "{denied:?}");
        assert_eq!(denied[1].parent().and_then(|p| p.canonicalize().ok()), Some(common.join("worktrees")), "{denied:?}");
        // The shared folder as a WHOLE, not a list of names in it (another run's `worktrees/<id>/HEAD`, the `index`, `info`, `logs`).
        assert_eq!(denied[2].canonicalize().ok(), Some(common.clone()), "{denied:?}");
        // The repository's own folder is not a linked worktree, and a folder that is no
        // repository at all has nothing to deny.
        assert!(git_deny_write(&repo).is_empty());
        let plain = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert!(git_deny_write(plain.path()).is_empty());
    }

    // ----------------------------------------------------------- round 4: the working folders

    fn make(h: &Path, dirs: &[&str], files: &[&str]) {
        for dir in dirs {
            fs::create_dir_all(h.join(dir)).unwrap_or_else(|e| panic!("{e}"));
        }
        for file in files {
            if let Some(parent) = h.join(file).parent() {
                fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{e}"));
            }
            fs::write(h.join(file), "").unwrap_or_else(|e| panic!("{e}"));
        }
    }

    #[test]
    fn under_alluka_everything_is_hidden_except_bin_and_engine_and_under_engine_everything_except_the_worktrees() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        make(
            h,
            &[".alluka/bin", ".alluka/engine/worktrees", ".alluka/engine/caches/cargo", ".alluka/vault", ".alluka/engine/runs", ".alluka/engine/other"],
            &[".alluka/engine/serve.json", ".alluka/tracker.db", ".alluka/a-future-file", ".alluka/engine/settings.yaml"],
        );
        let got = try_hidden(Some(h)).unwrap_or_else(|e| panic!("{e}"));
        for hidden in [".alluka/vault", ".alluka/tracker.db", ".alluka/a-future-file", ".alluka/engine/serve.json", ".alluka/engine/runs", ".alluka/engine/other", ".alluka/engine/settings.yaml"] {
            assert!(got.contains(&h.join(hidden)), "{hidden} should be hidden: {got:?}");
        }
        // nk's own tool caches are what a worker's shell writes, so they are not hidden.
        for open in [".alluka/bin", ".alluka/engine", ".alluka/engine/worktrees", ".alluka/engine/caches"] {
            assert!(!got.contains(&h.join(open)), "{open} stays readable (as a folder): {got:?}");
        }
    }

    #[test]
    fn in_the_worktrees_folder_every_entry_is_hidden_except_the_one_that_holds_the_attempts_workspace() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        make(h, &[".alluka/engine/worktrees/run_a/repo", ".alluka/engine/worktrees/run_b", ".alluka/engine/worktrees/run_c"], &[]);
        let own = h.join(".alluka/engine/worktrees/run_a/repo");
        let with_own = hidden_list(Some(h), &HiddenInputs { workdir: Some(&own), ..HiddenInputs::default() }).unwrap_or_else(|e| panic!("{e}"));
        assert!(with_own.contains(&h.join(".alluka/engine/worktrees/run_b")) && with_own.contains(&h.join(".alluka/engine/worktrees/run_c")), "{with_own:?}");
        assert!(!with_own.contains(&h.join(".alluka/engine/worktrees/run_a")), "the run's own workspace stays readable: {with_own:?}");
        let alone = try_hidden(Some(h)).unwrap_or_else(|e| panic!("{e}"));
        assert!(alone.contains(&h.join(".alluka/engine/worktrees/run_a")), "with no work directory nothing is kept: {alone:?}");
    }

    #[test]
    fn a_worktrees_folder_that_was_moved_is_listed_the_same_way_and_a_moved_runs_folder_is_hidden_whole() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let elsewhere = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let e = elsewhere.path();
        make(e, &["wt/run_a/repo", "wt/run_b", "runs/run_a"], &["runs/run_a/events.jsonl"]);
        let own = e.join("wt/run_a/repo");
        let (wt, runs) = (e.join("wt"), e.join("runs"));
        let got = hidden_list(Some(h), &HiddenInputs { runs_dir: Some(&runs), worktrees_dir: Some(&wt), workdir: Some(&own), named: &[] }).unwrap_or_else(|x| panic!("{x}"));
        assert!(got.contains(&e.join("wt/run_b")) && !got.contains(&e.join("wt/run_a")) && !got.contains(&wt), "{got:?}");
        assert!(got.contains(&runs), "{got:?}");
    }

    #[test]
    fn a_folder_under_alluka_that_cannot_be_listed_is_a_failure_and_never_a_short_list() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        make(h, &[".alluka/vault"], &[]);
        let dir = h.join(".alluka");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap_or_else(|e| panic!("{e}"));
        let failed = try_hidden(Some(h));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
        match failed {
            Err(fault) => assert!(fault.message.contains(".alluka") && fault.message.contains("not started"), "{}", fault.message),
            Ok(list) => assert!(list.contains(&dir.join("vault")), "{list:?}"),
        }
    }

    #[test]
    fn the_other_sign_in_places_of_round_four_are_hidden_when_they_exist_and_the_gitconfig_stays_open() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let dirs = [
            ".config/stripe", ".config/pip", ".config/pypoetry", "Library/Mail", "Library/Messages", "Library/Safari",
            "Library/Application Support/BraveSoftware", "Library/Application Support/Arc", "Library/Application Support/Microsoft Edge",
            "Library/Application Support/Slack", "Library/Application Support/discord", "Library/Application Support/Signal",
            "Library/Application Support/Telegram Desktop", "Library/Application Support/1Password", "Library/Application Support/Bitwarden",
        ];
        let files = [".config/git/credentials", ".sentryclirc", ".m2/settings.xml", ".gradle/gradle.properties", ".gitconfig"];
        make(h, &dirs, &files);
        let got = try_hidden(Some(h)).unwrap_or_else(|e| panic!("{e}"));
        for rel in dirs.iter().chain(files.iter().filter(|f| **f != ".gitconfig")) {
            assert!(got.contains(&h.join(rel)), "{rel} should be hidden: {got:?}");
        }
        assert!(!got.contains(&h.join(".gitconfig")), "git needs it: {got:?}");
        assert!(!got.contains(&h.join(".m2")) && !got.contains(&h.join(".gradle")), "only the files with credentials in them: {got:?}");
    }

    #[test]
    fn the_files_the_environment_names_are_hidden_when_they_exist() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let r = root.path();
        make(r, &["docker"], &["kube/a", "kube/b", "npmrc", "pip.conf"]);
        let env = |name: &str| -> Option<String> {
            let p = |rel: &str| r.join(rel).display().to_string();
            match name {
                "KUBECONFIG" => Some(format!("{}:{}:{}", p("kube/a"), p("kube/missing"), p("kube/b"))),
                "DOCKER_CONFIG" => Some(p("docker")),
                "NPM_CONFIG_USERCONFIG" => Some(p("npmrc")),
                "PIP_CONFIG_FILE" => Some(p("pip.conf")),
                _ => None,
            }
        };
        let named = named_by_env(&env);
        assert_eq!(named, [r.join("kube/a"), r.join("kube/b"), r.join("docker"), r.join("npmrc"), r.join("pip.conf")]);
        assert!(named_by_env(&|_| None).is_empty());
        assert!(named_by_env(&|_| Some("relative/path".to_string())).is_empty(), "a relative name cannot be placed");
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let got = hidden_list(Some(home.path()), &HiddenInputs { named: &named, ..HiddenInputs::default() }).unwrap_or_else(|e| panic!("{e}"));
        for path in &named {
            assert!(got.contains(path), "{path:?}: {got:?}");
        }
    }

    // ----------------------------------------------------------- round 5: whole, opened, linked

    #[test]
    fn a_hidden_path_that_is_not_whole_fails_and_is_never_skipped() {
        let fault = finish(vec![PathBuf::from("/h/.ssh"), PathBuf::from("relative/dir")], None).err();
        let fault = fault.unwrap_or_else(|| panic!("a relative path must fail"));
        assert!(fault.message.contains("relative/dir") && fault.message.contains("not started"), "{}", fault.message);
    }

    #[test]
    fn a_hidden_folder_above_the_workspace_is_opened_level_by_level_leaving_the_way_down() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let r = root.path().canonicalize().unwrap_or_default();
        make(&r, &["top/a/run_x/repo/src", "top/a/run_y", "top/b", "top/a/run_x/notes"], &["top/c.txt", "top/a/run_x/other.txt"]);
        let own = r.join("top/a/run_x/repo");
        let got = finish(vec![r.join("top")], Some(&own)).unwrap_or_else(|e| panic!("{e}"));
        for hidden in ["top/b", "top/c.txt", "top/a/run_y", "top/a/run_x/notes", "top/a/run_x/other.txt"] {
            assert!(got.contains(&r.join(hidden)), "{hidden}: {got:?}");
        }
        for open in ["top", "top/a", "top/a/run_x", "top/a/run_x/repo", "top/a/run_x/repo/src"] {
            assert!(!got.contains(&r.join(open)), "{open} is the way to the workspace: {got:?}");
        }
        // The workspace itself on the list: nothing of it is hidden.
        assert!(finish(vec![own.clone()], Some(&own)).unwrap_or_default().is_empty());
        // With no attempt, nothing is opened.
        assert_eq!(finish(vec![r.join("top")], None).unwrap_or_default(), [r.join("top")]);
    }

    #[test]
    fn a_hidden_path_is_written_as_given_and_as_the_path_it_resolves_to() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let r = root.path().canonicalize().unwrap_or_default();
        make(&r, &["real/secret"], &[]);
        std::os::unix::fs::symlink(r.join("real"), r.join("link")).unwrap_or_else(|e| panic!("{e}"));
        let got = finish(vec![r.join("link"), r.join("link")], None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(got, [r.join("link"), r.join("real")], "given, then resolved, each once");
        let plain = finish(vec![r.join("real")], None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(plain, [r.join("real")], "nothing added when it does not differ");
    }

    // ----------------------------------------------------------- round 6: resolved as far as it exists

    #[test]
    fn a_path_is_resolved_as_far_as_it_exists_and_the_missing_parts_are_put_back() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let r = root.path().canonicalize().unwrap_or_default();
        make(&r, &["data"], &[]);
        std::os::unix::fs::symlink(r.join("data"), r.join("link")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(resolve_as_far_as_it_exists(&r.join("link/new-token")), Some(r.join("data/new-token")));
        assert_eq!(resolve_as_far_as_it_exists(&r.join("link/a/b/c")), Some(r.join("data/a/b/c")), "more than the last part may be missing");
        assert_eq!(resolve_as_far_as_it_exists(&r.join("link")), Some(r.join("data")), "a path that is there is resolved whole");
        assert_eq!(resolve_as_far_as_it_exists(&r.join("nothing/here")), Some(r.join("nothing/here")));
        let got = finish(vec![r.join("link/new-token")], None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(got, [r.join("link/new-token"), r.join("data/new-token")], "both spellings, as given first");
    }
}
