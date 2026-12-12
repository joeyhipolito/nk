//! Isolated git workspaces for engine runs.
//!
//! [`GitWorkspaces`] gives every run its own git worktree on its own branch
//! (`nk/<run-id>`), records the worker's changes as commits, and removes the worktree
//! when the run is over. The repository's own working folder and checked-out branch are
//! never touched. Git is always run as a child process with an argument list, never
//! through a shell, and never with a prompt.
//!
//! Nothing here deletes or rewrites a folder it did not make: `release` and
//! `discard_changes` first check, with one ownership guard, that the folder is a linked
//! worktree this `GitWorkspaces` created for this run, and refuse otherwise.
//!
//! [`list_run_branches`] and [`delete_run_branch`] clean up the `nk/…` branches that
//! finished runs leave behind. [`GitWorkspaces::run_patch`] reads a run's whole change as
//! one unified diff, read-only, for sending it somewhere.
//!
//! A run starts from the newer of the branch here and the remote's copy of it, and its place
//! (where it started from, where its work is meant to land) is fixed when the workspace is
//! made and reported by `GitWorkspaces::place`. [`start_point`] answers the same question
//! read-only, before anything is made. The rule is written once, in `start.rs`.
#![forbid(unsafe_code)]

use nk_core::{
    Change, Fault, MissionSpec, Outcome, RunId, Workspace, WorkspacePlace, Workspaces,
};
use nk_proc::OwnSession;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

mod lock;
mod patch;
mod pointer;
mod start;

use pointer::{Pinned, Pointer};

pub use lock::{DEFAULT_LOCK_WAIT, LOCK_FILE, RepoLock, lock_path, lock_repository};
pub use patch::{DEFAULT_PATCH_CAP, RunPatch};
pub use pointer::CHANGED as POINTER_CHANGED;
pub use pointer::NO_RECORD as POINTER_NO_RECORD;
pub use pointer::is_refusal as is_pointer_refusal;
pub use start::{StartPoint, start_point};

#[cfg(test)]
mod patch_tests;
#[cfg(test)]
mod pointer_tests;
#[cfg(test)]
mod round2_tests;
#[cfg(test)]
mod repo_writer_lock_tests;
#[cfg(test)]
mod start_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod nested_repository_tests;
#[cfg(test)]
mod unrecorded_workspace_tests;

const AUTHOR_NAME: &str = "Nanika Engine";
const AUTHOR_EMAIL: &str = "engine@nanika.local";
/// The engine's scratch folder inside a workspace (for example `.nk/review.json`). It is
/// never committed and never counts as uncommitted work.
const SCRATCH_DIR: &str = ".nk";
/// How long `prepare` lets `git fetch` run before giving up on it.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Serialises everything that changes a repository's shared metadata (fetch, worktree
/// add and remove, branch delete), so runs started at the same moment cannot trip over
/// each other.
static GIT_LOCK: Mutex<()> = Mutex::new(());

/// Creates, commits in, and removes git worktrees for runs.
#[derive(Debug)]
pub struct GitWorkspaces {
    worktrees_dir: PathBuf,
    fetch_timeout: Duration,
    /// How long `prepare`, `release` and the branch cleanup wait for the repository's file lock
    /// (see `lock.rs`) before they give up.
    lock_wait: Duration,
    patch_cap: usize,
    warnings: Mutex<Vec<String>>,
    /// What `prepare` chose for each workspace it made, by the workspace's branch, so that
    /// `place` can say it.
    places: Mutex<HashMap<String, WorkspacePlace>>,
    /// What the workspace's `.git` pointer said when `prepare` made it, by the workspace's real
    /// path. Also kept in a file beside the run folders, so a run that is carried on
    /// by another start of `nk` still has it. See `pointer.rs`.
    pointers: Mutex<HashMap<PathBuf, Pointer>>,
}

/// The words to put before the subcommand of a git call that is made, outside this crate, on the workspace at `workspace`
/// (the engine asking where a resumed workspace is, the remote checks listing the files to send): `-c` settings that stop
/// git running a command the repository's config names (`core.fsmonitor`) or looking into a nested repository, and, for a
/// workspace this crate made (it has a record of its pointer), `--git-dir` and `--work-tree` naming the RECORDED folders so
/// that the `.git` file the worker can write is never read. The caller also sets the environment variable
/// [`GIT_ENV`]. Refused, with nothing run, when the workspace's pointer is not what was recorded, and when
/// the folder is named the way nk names its workspaces and nothing was recorded for it (made before the record existed): "this
/// workspace was made before nk recorded workspace pointers; start the run again". What a git folder looks like proves nothing,
/// because a worker can make it look like anything. A folder that is not named like a workspace (the person's own repository,
/// which `nk remote check` asks) gets the settings alone, as it always did.
pub fn pinned_git_args(workspace: &Path) -> Outcome<Vec<String>> {
    let mut args: Vec<String> = ["core.fsmonitor=false", "diff.ignoreSubmodules=all", "submodule.recurse=false"]
        .iter()
        .flat_map(|setting| ["-c".to_string(), (*setting).to_string()])
        .collect();
    let Ok(work) = workspace.canonicalize() else { return Ok(args) };
    let (Some(folder), Some(name)) = (work.parent(), work.file_name().and_then(OsStr::to_str)) else { return Ok(args) };
    // The record is beside the worktrees folder as it is really called (see `GitWorkspaces::remember`).
    let Some(recorded) = pointer::load(&pointer::sidecar(folder, name)) else {
        return if pointer::named_like_a_workspace(&work) { Err(pointer::no_record()) } else { Ok(args) };
    };
    let now = pointer::read(&work).map_err(|why| pointer::refused("nothing was run", &why))?;
    if let Some(why) = pointer::difference(&recorded, &now) {
        return Err(pointer::refused("nothing was run", why));
    }
    args.push(format!("--git-dir={}", recorded.git_dir.display()));
    args.push(format!("--work-tree={}", work.display()));
    Ok(args)
}

/// The environment variable every git call the engine makes sets, with this value: git never fetches a missing object by
/// itself (a partial clone's remote names a command that would run as the person).
pub const GIT_ENV: (&str, &str) = ("GIT_NO_LAZY_FETCH", "1");

/// One `nk/<run-id>` branch in a repository, as [`list_run_branches`] reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunBranch {
    /// The full branch name, `nk/<run-id>`.
    pub branch: String,
    /// The run the branch belongs to.
    pub run: RunId,
    /// The commit the branch points at.
    pub tip: String,
    /// A worktree (this crate's or the person's own) has the branch checked out.
    pub in_use: bool,
    /// The branch's tip is already part of the repo's default branch.
    pub merged: bool,
}

impl GitWorkspaces {
    /// Workspaces are created as `<worktrees_dir>/<run-id>`. The folder is created on
    /// first use.
    pub fn new(worktrees_dir: impl Into<PathBuf>) -> Self {
        Self {
            worktrees_dir: worktrees_dir.into(),
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
            lock_wait: DEFAULT_LOCK_WAIT,
            patch_cap: DEFAULT_PATCH_CAP,
            warnings: Mutex::new(Vec::new()),
            places: Mutex::new(HashMap::new()),
            pointers: Mutex::new(HashMap::new()),
        }
    }

    /// Changes how long `prepare` waits for `git fetch` (default
    /// [`DEFAULT_FETCH_TIMEOUT`]), and for the `git remote set-head --auto` that follows a
    /// fetch that worked. A fetch that runs out of time is killed and treated like any failed
    /// fetch: a warning, and work continues from what is already local.
    pub fn with_fetch_timeout(mut self, timeout: Duration) -> Self {
        self.fetch_timeout = timeout;
        self
    }

    /// Changes how long `prepare` and `release` wait for the repository's lock, which another
    /// `nk` process may hold (default [`DEFAULT_LOCK_WAIT`], 60 s). When it passes, the fault
    /// names the holder's process id.
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    /// Problems that did not stop a run from starting, such as a failed fetch, oldest
    /// first. Each starts with the run id. The caller turns these into `Note` events.
    pub fn warnings(&self) -> Vec<String> {
        self.warnings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// A summary (`git diff --stat`) of everything committed in the workspace since its
    /// base commit. Empty for a workspace with no repository. Work that has not been
    /// recorded yet is not included.
    pub fn diff_since_base(&self, workspace: &Workspace) -> Outcome<String> {
        if workspace.branch.is_empty() {
            return Ok(String::new());
        }
        require_dir(&workspace.path)?;
        let pin = self.pin(workspace, "nothing was read")?;
        Git::pinned(&pin)
            .args(["diff", "--stat", "--no-color", "--no-ext-diff"])
            .arg(&workspace.base_commit)
            .args(["HEAD", "--"])
            .checked()
    }


    /// Keeps `pointer` as what the workspace at `work` (already real) is to look like from now on,
    /// in memory and, for a workspace this crate's folder holds, in a file beside the run folders.
    fn remember(&self, work: &Path, pointer: &Pointer) -> Outcome<()> {
        self.pointers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(work.to_path_buf(), pointer.clone());
        let ours = self.worktrees_dir.canonicalize().ok();
        match (work.parent(), work.file_name().and_then(OsStr::to_str)) {
            // Beside the folder as it is really called: a worktrees folder that is a link is found the same way by a caller that
            // is only handed a workspace's path (`pinned_git_args`), which can only see where the link leads.
            (Some(parent), Some(name)) if ours.as_deref() == Some(parent) => pointer::save(&pointer::sidecar(parent, name), pointer),
            _ => Ok(()),
        }
    }

    /// The file a record of the workspace `name` is read from: beside the worktrees folder as it is really called, else (a
    /// record an earlier nk wrote beside the folder as it was configured, which differs only when that folder is a link) there.
    fn record_file(&self, ours: &Path, name: &str) -> PathBuf {
        let real = pointer::sidecar(ours, name);
        if real.exists() { real } else { pointer::sidecar(&self.worktrees_dir, name) }
    }

    /// What was recorded for the workspace at `work` (already real): in memory, else in the file
    /// beside the run folders.
    fn recorded(&self, work: &Path) -> Option<Pointer> {
        if let Some(found) = self.pointers.lock().unwrap_or_else(PoisonError::into_inner).get(work) {
            return Some(found.clone());
        }
        let ours = self.worktrees_dir.canonicalize().ok()?;
        let name = work.file_name().and_then(OsStr::to_str)?;
        if work.parent() != Some(ours.as_path()) {
            return None;
        }
        let found = pointer::load(&self.record_file(&ours, name))?;
        self.pointers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(work.to_path_buf(), found.clone());
        Some(found)
    }

    /// The check that stands before EVERY git call the engine makes on a workspace:
    /// the workspace's `.git` file, its git folder's `commondir` and its `gitdir` are read as plain
    /// files and must be what they were when the workspace was made. A worker that rewrote one
    /// (to have git follow a repository of its own, whose config runs a command) gets a refusal
    /// and nothing is run. What comes back tells git, by `--git-dir` and `--work-tree`, where
    /// everything is, so the `.git` file is not consulted at all. `doing` finishes the refusal's
    /// sentence ("nothing was recorded").
    ///
    /// A workspace nobody recorded (made before this check existed, and carried on now) is REFUSED, with the words "this workspace
    /// was made before nk recorded workspace pointers; start the run again": what its git folder looks like
    /// proves nothing, because a worker can make a git folder look like anything.
    fn pin(&self, workspace: &Workspace, doing: &str) -> Outcome<Pinned> {
        let work = canonical(&workspace.path)?;
        // No record: refused before anything of the workspace is read, so that what it holds cannot change the answer.
        let Some(known) = self.recorded(&work) else { return Err(pointer::no_record()) };
        let now = pointer::read(&work).map_err(|why| pointer::refused(doing, &why))?;
        // The folders git is told about are the RECORDED ones, never what the files say now.
        if let Some(why) = pointer::difference(&known, &now) {
            return Err(pointer::refused(doing, why));
        }
        // The workspace's own HEAD must still be the run's branch: `record` commits onto whatever it names.
        pointer::head_names(&known.git_dir, &workspace.branch).map_err(|why| pointer::refused(doing, &why))?;
        Ok(Pinned { work, git_dir: known.git_dir, common_dir: known.common_dir })
    }

    /// The commit the workspace is at, asked through [`GitWorkspaces::pin`]: refused, with nothing run, when the pointer is not
    /// what was recorded.
    pub fn head(&self, workspace: &Workspace) -> Outcome<String> {
        if workspace.branch.is_empty() {
            return Err(Fault::invalid("a workspace with no repository has no HEAD"));
        }
        let pin = self.pin(workspace, "nothing was read")?;
        Ok(Git::pinned(&pin).args(["rev-parse", "HEAD"]).checked()?.trim().to_string())
    }

    fn warn(&self, run: &RunId, message: impl std::fmt::Display) {
        let mut warnings = self.warnings.lock().unwrap_or_else(PoisonError::into_inner);
        warnings.push(format!("{run}: {message}"));
    }

    /// Where the run's workspace goes. Creates the parent folder; refuses a taken path.
    fn workspace_path(&self, run: &RunId) -> Outcome<PathBuf> {
        std::fs::create_dir_all(&self.worktrees_dir).map_err(|e| {
            Fault::io(format!(
                "cannot create {}: {e}",
                self.worktrees_dir.display()
            ))
        })?;
        let base = canonical(&self.worktrees_dir)?;
        let path = base.join(run.as_str());
        if path.exists() {
            return Err(Fault::invalid(format!(
                "workspace {} already exists",
                path.display()
            )));
        }
        Ok(path)
    }

    fn prepare_git(
        &self,
        run: &RunId,
        repo: &Path,
        base: Option<&str>,
        path: &Path,
    ) -> Outcome<Workspace> {
        require_repo_root(repo)?;
        refuse_reftable(repo)?;

        // Every remote the choice reads from is fetched first: the one the base branch tracks,
        // or the one a `remote/branch` base names, or else `origin` (see `start::remotes_for`).
        // After a fetch that worked the remote is asked again which branch is its default, so a
        // remote that changed its default is not read from its old one; that question runs under
        // the same time limit as the fetch.
        //
        // All of this talks to the network and can take a minute, so it is done BEFORE the file lock
        // is taken: the lock is for what is written into the repository
        // beside other `nk` processes, and a second `prepare` must not fault at its own 60 seconds
        // because the first one's fetch was slow. Git keeps the refs of two fetches apart by itself
        // (a lost race is a failed fetch, which is a warning here and never a failure).
        let picked = pick_remote(repo)?;
        let remotes = start::remotes_for(repo, base, picked.as_deref())?;
        for name in &remotes.fetch {
            let out = Git::new(repo)
                .args(["fetch", "--quiet"])
                .arg(name)
                .run_within(self.fetch_timeout)?;
            if out.timed_out {
                self.warn(
                    run,
                    format!(
                        "fetch from {name} timed out after {}s, using what is already here",
                        self.fetch_timeout.as_secs_f64()
                    ),
                );
            } else if !out.ok {
                self.warn(
                    run,
                    format!(
                        "fetch from {name} failed, using what is already here: {}",
                        out.stderr.trim()
                    ),
                );
            } else {
                start::refresh_default(repo, name, self.fetch_timeout)?;
            }
        }



        // From here on the repository is changed (a branch, a worktree) or read as it is about to be changed: one `nk` at a
        // time. Nothing under this lock talks to the network.
        let _repo_lock = lock_repository(repo, self.lock_wait)?;

        // The newer of the branch here and the remote's copy of it (see `start.rs`).
        let choice = start::choose(repo, remotes.compare.as_deref(), base)?;
        for note in choice.notes.iter().chain(choice.divergence.iter()) {
            self.warn(run, note);
        }
        let (target, target_commit) = start::target_of(repo, remotes.compare.as_deref(), base)?;
        let commit = choice.commit;

        let branch = format!("nk/{run}");
        let taken = Git::new(repo)
            .args(["show-ref", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .run()?;
        if taken.ok {
            return Err(Fault::invalid(format!(
                "branch {branch} already exists in {}",
                repo.display()
            )));
        }
        Git::new(repo)
            .args(["worktree", "add", "--quiet", "--no-track", "-b"])
            .arg(&branch)
            .arg(path)
            .arg(&commit)
            .checked()?;
        // What the workspace's git pointer says now is what it must say until it is released.
        let work = canonical(path)?;
        let pointer = pointer::read(&work).map_err(|why| Fault::internal(format!("cannot record the new workspace's git pointer: {why}")))?;
        self.remember(&work, &pointer)?;
        self.places
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                branch.clone(),
                WorkspacePlace {
                    base_ref: choice.base_ref,
                    target,
                    target_commit,
                },
            );
        Ok(Workspace {
            path: path.to_path_buf(),
            branch,
            base_commit: commit,
        })
    }

    /// The one ownership check that stands between this crate and a destructive git command. It
    /// passes only when all three hold, and otherwise returns `Fault::invalid` naming the
    /// one that failed, having changed nothing:
    ///
    /// 1. the folder's real parent is this `GitWorkspaces`' worktrees folder;
    /// 2. the folder is the root of a linked worktree, not a repository's main working
    ///    folder (its git dir differs from the repository's common git dir);
    /// 3. the branch checked out there is `workspace.branch`, and that is
    ///    `nk/<the folder's name>`.
    ///
    /// Used by `release` (git workspaces) and by `discard_changes`.
    fn check_owned(&self, workspace: &Workspace) -> Outcome<Pinned> {
        let shown = workspace.path.display();
        let real = workspace
            .path
            .canonicalize()
            .map_err(|e| Fault::invalid(format!("workspace {shown} cannot be resolved: {e}")))?;
        let ours = self.worktrees_dir.canonicalize().map_err(|e| {
            Fault::invalid(format!(
                "worktrees folder {} cannot be resolved: {e}",
                self.worktrees_dir.display()
            ))
        })?;
        let name = real.file_name().and_then(OsStr::to_str).unwrap_or_default();
        if name.is_empty() || real.parent() != Some(ours.as_path()) {
            return Err(Fault::invalid(format!(
                "workspace {shown} is not directly inside the worktrees folder {}; not touching it",
                ours.display()
            )));
        }


        // A folder nobody made a record for, with no `.git` file, is no linked worktree of anybody's: said in
        // the guard's own words, before any pointer is read.
        if self.recorded(&real).is_none() {
            match std::fs::symlink_metadata(real.join(".git")) {
                Err(_) => return Err(Fault::invalid(format!("workspace {shown} is not a git worktree; not touching it"))),
                Ok(meta) if meta.is_dir() => {
                    return Err(Fault::invalid(format!(
                        "workspace {shown} is a repository's main working folder, not a linked worktree; not touching it"
                    )));
                }
                Ok(_) => {}
            }
        }
        // The branch is named for the folder: a plain comparison of words, made before any git is asked (and so before a
        // workspace with no record is refused for having none, which would hide this).
        if workspace.branch != format!("nk/{name}") {
            return Err(Fault::invalid(format!(
                "branch {:?} is not nk/{name}, the branch for folder {name}; not touching {shown}",
                workspace.branch
            )));
        }
        // The pointer first (see `pin`): none of the git calls below follows a changed one.
        let pin = self.pin(workspace, "nothing was changed")?;
        let ids = Git::pinned(&pin)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
                "--show-toplevel",
            ])
            .run()?;
        let lines: Vec<&str> = ids.stdout.lines().collect();
        let &[git_dir, common_dir, top] = lines.as_slice() else {
            return Err(Fault::invalid(format!(
                "workspace {shown} is not a git worktree; not touching it"
            )));
        };
        if !ids.ok {
            return Err(Fault::invalid(format!(
                "workspace {shown} is not a git worktree; not touching it"
            )));
        }
        let canon = |text: &str| Path::new(text).canonicalize().ok();
        match (canon(git_dir), canon(common_dir)) {
            (Some(dir), Some(common)) if dir != common => {}
            _ => {
                return Err(Fault::invalid(format!(
                    "workspace {shown} is a repository's main working folder, not a linked worktree; not touching it"
                )));
            }
        }
        if canon(top).as_deref() != Some(real.as_path()) {
            return Err(Fault::invalid(format!(
                "workspace {shown} is not the root of its worktree; not touching it"
            )));
        }

        let head = Git::pinned(&pin)
            .args(["symbolic-ref", "--quiet", "HEAD"])
            .run()?;
        let checked_out = head
            .stdout
            .trim()
            .strip_prefix("refs/heads/")
            .unwrap_or_default();
        if checked_out.is_empty() || checked_out != workspace.branch {
            return Err(Fault::invalid(format!(
                "workspace {shown} has {} checked out, not the run's branch {:?}; not touching it",
                if checked_out.is_empty() {
                    "no branch"
                } else {
                    checked_out
                },
                workspace.branch
            )));
        }
        Ok(pin)
    }

    /// A repo-less workspace is a plain folder. Git cannot say whether anything in it
    /// matters, so any file other than the scratch folder counts as unrecorded work.
    fn release_folder(&self, workspace: &Workspace, discard: bool) -> Outcome<()> {
        if !workspace.path.exists() {
            return Ok(());
        }
        let parent = workspace.path.parent().and_then(|p| p.canonicalize().ok());
        let ours = self.worktrees_dir.canonicalize().ok();
        if parent.is_none() || parent != ours {
            return Err(Fault::invalid(format!(
                "{} is not a workspace made by this GitWorkspaces; not removing it",
                workspace.path.display()
            )));
        }
        let entries = std::fs::read_dir(&workspace.path)
            .map_err(|e| Fault::io(format!("cannot read {}: {e}", workspace.path.display())))?;
        let mut has_work = false;
        for entry in entries {
            let entry = entry
                .map_err(|e| Fault::io(format!("cannot read {}: {e}", workspace.path.display())))?;
            if entry.file_name() != OsStr::new(SCRATCH_DIR) {
                has_work = true;
            }
        }
        if has_work && !discard {
            return Err(Fault::invalid(format!(
                "workspace {} has files and no git to record them; release with discard to remove",
                workspace.path.display()
            )));
        }
        std::fs::remove_dir_all(&workspace.path)
            .map_err(|e| Fault::io(format!("cannot remove {}: {e}", workspace.path.display())))
    }
}

impl Workspaces for GitWorkspaces {
    /// Creates `<worktrees_dir>/<run-id>` on a new branch `nk/<run-id>`. See the crate
    /// docs and `DESIGN.md` for how the base is chosen.
    fn prepare(&self, run: &RunId, spec: &MissionSpec) -> Outcome<Workspace> {
        check_run_id(run)?;
        let _guard = GIT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let path = self.workspace_path(run)?;
        match &spec.repo {
            Some(repo) => self.prepare_git(run, repo, spec.base.as_deref(), &path),
            None => {
                std::fs::create_dir(&path)
                    .map_err(|e| Fault::io(format!("cannot create {}: {e}", path.display())))?;
                Ok(Workspace {
                    path,
                    branch: String::new(),
                    base_commit: String::new(),
                })
            }
        }
    }

    /// Commits everything changed in the workspace except the `.nk` scratch folder.
    fn record(&self, workspace: &Workspace, message: &str) -> Outcome<Option<Change>> {
        if workspace.branch.is_empty() {
            return Ok(None);
        }
        require_dir(&workspace.path)?;
        // The pointer is checked before git is run at all, and git is told where everything is
        // (see `pin`): a worker that pointed `.git` at a repository of its own gets a refusal
        // here, with nothing run and nothing committed anywhere.
        let pin = self.pin(workspace, "nothing was recorded")?;
        // `git add` does not obey `diff.ignoreSubmodules`: for every gitlink already in the index it would start a git inside
        // the nested repository (to learn whether it is "dirty"), and that reads the nested repository's config. So the
        // gitlinks the index has are left out of the add: nk never records a change to one.
        let mut add = Git::pinned(&pin).args(["add", "-A", "--", ".", EXCLUDE_SCRATCH]);
        for path in index_gitlinks(&pin)? {
            add = add.arg(format!(":(exclude,literal){path}"));
        }
        add.checked()?;
        // A nested repository is something the worker made: its config can name commands (clean filters), and git would
        // start a git inside it on every later `status`. nk never commits one that the base commit did not have.
        if let Some(first) = new_gitlinks(&pin, &workspace.base_commit)?.first() {
            // Take back what `add` staged, so that nothing of it stays in the index.
            let _ = Git::pinned(&pin).args(["reset", "--quiet"]).run();
            return Err(Fault::invalid(format!(
                "the work added a nested git repository at {first}; nk does not commit those: remove `{first}/.git` (the files are kept) or move the repository out of the workspace"
            )));
        }
        let staged = Git::pinned(&pin)
            .args(["diff", "--cached", "--quiet"])
            .run()?;
        match staged.code {
            Some(0) => return Ok(None),
            Some(1) => {}
            _ => {
                return Err(Fault::io(format!(
                    "git diff --cached failed: {}",
                    staged.stderr.trim()
                )));
            }
        }
        Git::pinned(&pin)
            .args([
                "commit",
                "--quiet",
                "--no-verify",
                "--allow-empty-message",
                "-m",
            ])
            .arg(message)
            .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
            .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
            .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
            .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
            .checked()?;
        let shown = Git::pinned(&pin)
            .args(["show", "--numstat", "--format=%H", "HEAD"])
            .checked()?;
        let mut lines = shown.lines();
        let commit = lines.next().unwrap_or_default().trim().to_string();
        if commit.is_empty() {
            return Err(Fault::internal("git show printed no commit id"));
        }
        let (files_changed, insertions, deletions) = parse_numstat(lines);
        Ok(Some(Change {
            commit,
            files_changed,
            insertions,
            deletions,
        }))
    }

    /// Removes the worktree through git (or the empty folder of a repo-less workspace).
    /// The branch stays. A git workspace must pass the ownership guard first.
    fn release(&self, workspace: &Workspace, discard: bool) -> Outcome<()> {
        let _guard = GIT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        if workspace.branch.is_empty() {
            return self.release_folder(workspace, discard);
        }
        if !workspace.path.exists() {
            return Ok(());
        }
        let pin = self.check_owned(workspace)?;
        // The repository's lock, for the whole of the removal (the workspace's own git folder is
        // in the repository's, so removing it changes what other processes read).
        let _repo_lock = lock::lock_in_common_dir(&pin.common_dir, &workspace.path, self.lock_wait)?;
        if !discard {
            let dirty = uncommitted_files(&pin)?;
            if !dirty.is_empty() {
                return Err(Fault::invalid(format!(
                    "workspace {} has {} uncommitted change(s), e.g. {}",
                    workspace.path.display(),
                    dirty.len(),
                    dirty[0]
                )));
            }
        }
        let common = pin.common_dir.clone();
        // Run from the main working folder when there is one; a bare repository has none.
        let home = match (common.file_name(), common.parent()) {
            (Some(name), Some(parent)) if name == ".git" => parent.to_path_buf(),
            _ => common,
        };
        // Cleanliness was checked above (ignoring the scratch folder), so force is safe.
        Git::new(&home)
            .args(["worktree", "remove", "--force"])
            .arg(&workspace.path)
            .checked()?;
        // The record of its pointer goes with it.
        let key = pin.work.clone();
        self.pointers.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
        if let Some(name) = key.file_name().and_then(OsStr::to_str) {
            if let Some(folder) = key.parent() {
                let _ = std::fs::remove_file(pointer::sidecar(folder, name));
            }
            let _ = std::fs::remove_file(pointer::sidecar(&self.worktrees_dir, name));
        }
        Ok(())
    }

    /// Puts tracked files back to the last commit and removes untracked files and
    /// folders, keeping `.nk/` and everything the repo ignores. Acts only on a worktree
    /// this `GitWorkspaces` made for the run (see `check_owned`); a repo-less folder
    /// workspace is left untouched and reports `false`. Git does all the deleting.
    fn discard_changes(&self, workspace: &Workspace) -> Outcome<bool> {
        if workspace.branch.is_empty() {
            return Ok(false);
        }
        let pin = self.check_owned(workspace)?;
        if uncommitted_files(&pin)?.is_empty() {
            return Ok(false);
        }
        // Restore tracked files in the index and the folder. Restoring from a commit is
        // not an overlay, so a file that was added (even only staged) goes away too.
        Git::pinned(&pin)
            .args([
                "restore",
                "--source=HEAD",
                "--staged",
                "--worktree",
                "--",
                ".",
                EXCLUDE_SCRATCH,
            ])
            .checked()?;
        // Untracked files and folders. No `-x`, so ignored files (build caches) stay; the
        // second `-f` lets git remove a folder that holds a repository of its own.
        Git::pinned(&pin)
            .args([
                "clean",
                "--quiet",
                "-f",
                "-f",
                "-d",
                "--",
                ".",
                EXCLUDE_SCRATCH,
            ])
            .checked()?;
        let left = uncommitted_files(&pin)?;
        if let Some(first) = left.first() {
            return Err(Fault::internal(format!(
                "workspace {} still has {} uncommitted change(s) after discarding, e.g. {first}",
                workspace.path.display(),
                left.len()
            )));
        }
        Ok(true)
    }

    /// True when a tracked file of the workspace differs from the last commit or is staged.
    /// Only reads. A repo-less folder workspace has nothing tracked and answers `false`.
    fn tracked_changed(&self, workspace: &Workspace) -> Outcome<bool> {
        if workspace.branch.is_empty() {
            return Ok(false);
        }
        let pin = self.pin(workspace, "nothing was read")?;
        Ok(!tracked_changes(&pin)?.is_empty())
    }

    /// What `prepare` chose for this workspace: the name the start commit was taken from
    /// (`lead/trunk` for the branch here, `origin/lead/trunk` for the remote's copy), the
    /// branch the work is meant to land in, and that branch's commit here when the
    /// workspace was made. A workspace this value did not prepare, and a repo-less one,
    /// know nothing.
    fn place(&self, workspace: &Workspace, _spec: &MissionSpec) -> Outcome<WorkspacePlace> {
        if workspace.branch.is_empty() {
            return Ok(WorkspacePlace::default());
        }
        let places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(places.get(&workspace.branch).cloned().unwrap_or_default())
    }
}

// ----------------------------------------------------------------- run branches

/// Every branch named `nk/…` in `repo`, sorted by name: its run, tip, whether a worktree
/// still has it checked out, and whether it is merged into the repo's default branch.
///
/// The default branch is the remote's default (as last fetched) and the local branch of
/// the same name; with no remote, the branch checked out in `repo`. Nothing is fetched.
pub fn list_run_branches(repo: &Path) -> Outcome<Vec<RunBranch>> {
    ensure_repo(repo)?;
    run_branches(repo)
}

/// Deletes the branch `nk/<run>` from `repo`. Returns `Ok(true)` when it was deleted and
/// `Ok(false)` when there is no such branch. Refuses with `Fault::invalid`:
///
/// - always, when a worktree still has the branch checked out;
/// - unless `force`, when the branch holds commits that are neither merged into the
///   default branch nor reachable from any other branch, tag or remote ref.
///
/// Only branches named `nk/<plain run id>` can be touched.
pub fn delete_run_branch(repo: &Path, run: &RunId, force: bool) -> Outcome<bool> {
    delete_run_branch_waiting(repo, run, force, DEFAULT_LOCK_WAIT)
}

/// [`delete_run_branch`] with the time it waits for the repository's file lock given (the
/// public one waits [`DEFAULT_LOCK_WAIT`]); the tests shorten it.
fn delete_run_branch_waiting(repo: &Path, run: &RunId, force: bool, wait: Duration) -> Outcome<bool> {
    check_run_id(run)?;
    let _guard = GIT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    ensure_repo(repo)?;
    let _repo_lock = lock_repository(repo, wait)?;
    let name = format!("nk/{run}");
    let Some(found) = run_branches(repo)?.into_iter().find(|b| b.branch == name) else {
        return Ok(false);
    };
    if found.in_use {
        return Err(Fault::invalid(format!(
            "branch {name} is checked out in a worktree; remove the worktree first"
        )));
    }
    if !force && !found.merged && !has_no_commits_of_its_own(repo, &name)? {
        return Err(Fault::invalid(format!(
            "branch {name} has commits that are not merged anywhere; delete it with force to lose them"
        )));
    }
    Git::new(repo).args(["branch", "-D"]).arg(&name).checked()?;
    Ok(true)
}

fn ensure_repo(repo: &Path) -> Outcome<()> {
    if !repo.is_dir() {
        return Err(Fault::invalid(format!(
            "repo {} is not a folder",
            repo.display()
        )));
    }
    let probe = Git::new(repo).args(["rev-parse", "--git-dir"]).run()?;
    if probe.ok {
        Ok(())
    } else {
        Err(Fault::invalid(format!(
            "{} is not a git repository",
            repo.display()
        )))
    }
}

/// Checks that `repo` is a folder, is in a git repository, and is the top of that repository's
/// work tree. `prepare` and `start_point` both call it, so they refuse a folder in the same
/// words: a subfolder of a repository is refused with where the repository's root is.
fn require_repo_root(repo: &Path) -> Outcome<()> {
    if !repo.is_dir() {
        return Err(Fault::invalid(format!(
            "repo {} is not a folder",
            repo.display()
        )));
    }
    let top = Git::new(repo)
        .args(["rev-parse", "--show-toplevel"])
        .run()?;
    if !top.ok {
        return Err(Fault::invalid(format!(
            "{} is not a git repository",
            repo.display()
        )));
    }
    let top = canonical(Path::new(top.stdout.trim()))?;
    if top != canonical(repo)? {
        return Err(Fault::invalid(format!(
            "{} is inside the repository at {}; point repo at its root",
            repo.display(),
            top.display()
        )));
    }
    Ok(())
}

/// Refuses a repository that keeps its branches in the reftable format (git 2.45 and later, opt-in), with nothing made. Its `HEAD` file always says `ref: refs/heads/.invalid`, so the check that a workspace's own `HEAD`
/// still names the run's branch (`pointer::head_names`, a plain file read, because git must not be asked through a pointer
/// that is not yet trusted) would refuse every `record`. Said at `prepare`, where it can be fixed, and not on the first change.
/// Read from the repository's own git folder as plain files: a `reftable` folder, or a `HEAD` that says `.invalid`.
fn refuse_reftable(repo: &Path) -> Outcome<()> {
    let found = Git::new(repo).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]).run()?;
    let common = PathBuf::from(found.stdout.trim());
    if !found.ok || !common.is_absolute() {
        return Ok(());
    }
    let head_says_so = std::fs::read_to_string(common.join("HEAD")).is_ok_and(|text| text.trim().ends_with("refs/heads/.invalid"));
    if common.join("reftable").is_dir() || head_says_so {
        return Err(Fault::invalid(format!(
            "{} keeps its branches in the reftable format, which nk cannot check a workspace's HEAD against; nothing was made. Use a repository with the files format",
            repo.display()
        )));
    }
    Ok(())
}

fn run_branches(repo: &Path) -> Outcome<Vec<RunBranch>> {
    let listed = Git::new(repo)
        .args([
            "for-each-ref",
            "--sort=refname",
            "--format=%(refname)%09%(objectname)",
            "refs/heads/nk/",
        ])
        .checked()?;
    let in_use = branches_in_use(repo)?;
    let defaults = default_branch_tips(repo)?;
    let mut branches = Vec::new();
    for line in listed.lines() {
        let Some((full, tip)) = line.split_once('\t') else {
            continue;
        };
        let Some(branch) = full.strip_prefix("refs/heads/") else {
            continue;
        };
        let Some(run) = branch.strip_prefix("nk/").filter(|r| !r.is_empty()) else {
            continue;
        };
        let mut merged = false;
        for default in &defaults {
            let probe = Git::new(repo)
                .args(["merge-base", "--is-ancestor"])
                .arg(tip)
                .arg(default)
                .run()?;
            match probe.code {
                Some(0) => {
                    merged = true;
                    break;
                }
                Some(1) => {}
                _ => {
                    return Err(Fault::io(format!(
                        "git merge-base failed: {}",
                        probe.stderr.trim()
                    )));
                }
            }
        }
        branches.push(RunBranch {
            branch: branch.to_string(),
            run: RunId::from(run),
            tip: tip.to_string(),
            in_use: in_use.iter().any(|b| b == branch),
            merged,
        });
    }
    Ok(branches)
}

/// Branch names (without `refs/heads/`) that any worktree of the repo has checked out.
fn branches_in_use(repo: &Path) -> Outcome<Vec<String>> {
    let listed = Git::new(repo)
        .args(["worktree", "list", "--porcelain"])
        .checked()?;
    Ok(listed
        .lines()
        .filter_map(|l| l.strip_prefix("branch refs/heads/"))
        .map(str::to_string)
        .collect())
}

/// The commits that count as "the default branch": the remote's default and the local
/// branch of that name, or, with no remote default known, the current `HEAD`.
fn default_branch_tips(repo: &Path) -> Outcome<Vec<String>> {
    let mut tips = Vec::new();
    if let Some(remote) = pick_remote(repo)? {
        if let Some(commit) = remote_default_commit(repo, &remote)? {
            tips.push(commit);
        }
        let prefix = format!("refs/remotes/{remote}/");
        if let Some(target) = symbolic_target(repo, &format!("{prefix}HEAD"))?
            && let Some(short) = target.strip_prefix(&prefix)
            && let Some(commit) = rev_commit(repo, &format!("refs/heads/{short}"))?
        {
            tips.push(commit);
        }
    }
    if tips.is_empty()
        && let Some(commit) = rev_commit(repo, "HEAD")?
    {
        tips.push(commit);
    }
    Ok(tips)
}

/// True when every commit on the branch can also be reached from some other branch, tag
/// or remote ref, so deleting the branch loses nothing.
fn has_no_commits_of_its_own(repo: &Path, branch: &str) -> Outcome<bool> {
    let counted = Git::new(repo)
        .args(["rev-list", "--count"])
        .arg(format!("refs/heads/{branch}"))
        .args(["--not"])
        .arg(format!("--exclude=refs/heads/{branch}"))
        .arg("--all")
        .checked()?;
    Ok(counted.trim() == "0")
}

// ----------------------------------------------------------------- git helpers

/// Pathspec that leaves the scratch folder out of `add` and `status`.
const EXCLUDE_SCRATCH: &str = ":(exclude).nk";

/// The result of one git command.
struct Output {
    ok: bool,
    code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

/// One git invocation under construction. Arguments only, never a shell.
struct Git {
    cmd: Command,
    label: String,
}

impl Git {
    fn new(dir: &Path) -> Self {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir)
            // Repository hooks are the repository's code, not ours: do not run them.
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.quotepath=false",
                "-c",
                "commit.gpgsign=false",
                // A repository's `core.fsmonitor` can be a command, and git runs it as the person
                // on `add`, `status` and the like: never here.
                "-c",
                "core.fsmonitor=false",
                // A nested repository is code the worker wrote: git must never start a git of its own inside it to ask
                // whether it is "modified" (that reads the nested repository's config, whose filters run commands).
                "-c",
                "diff.ignoreSubmodules=all",
                "-c",
                "submodule.recurse=false",
            ])
            .env("GIT_TERMINAL_PROMPT", "0")
            // A repository that is a partial clone must not make git fetch a missing object from the remote it names:
            // that runs the remote's transport command.
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("LC_ALL", "C")
            .stdin(Stdio::null());
        // Variables that would point git somewhere other than `dir`.
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_NAMESPACE",
            "GIT_PREFIX",
        ] {
            cmd.env_remove(name);
        }
        Self {
            cmd,
            label: String::new(),
        }
    }

    /// Git for a workspace whose pointer was checked (see `GitWorkspaces::pin`): run in the
    /// workspace, told by `--git-dir` and `--work-tree` where its git folder and its files are, so
    /// that the workspace's own `.git` file, which a worker can write, is never read.
    fn pinned(pin: &Pinned) -> Self {
        let mut git = Self::new(&pin.work);
        git.cmd
            .arg(format!("--git-dir={}", pin.git_dir.display()))
            .arg(format!("--work-tree={}", pin.work.display()));
        git
    }

    fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        let arg = arg.as_ref();
        if self.label.split(' ').count() < 3 {
            if !self.label.is_empty() {
                self.label.push(' ');
            }
            self.label.push_str(&arg.to_string_lossy());
        }
        self.cmd.arg(arg);
        self
    }

    fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self = self.arg(arg);
        }
        self
    }

    fn env(mut self, key: &str, value: &str) -> Self {
        self.cmd.env(key, value);
        self
    }

    /// Runs the command. Only a failure to start git is an error here.
    fn run(mut self) -> Outcome<Output> {
        let out = self
            .cmd
            .output()
            .map_err(|e| Fault::io(format!("cannot run git: {e}")))?;
        Ok(Output {
            ok: out.status.success(),
            code: out.status.code(),
            timed_out: false,
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// Like [`Git::run`], but gives up after `limit`: git and everything it started (ssh,
    /// a remote helper) are killed as a group and the output says `timed_out`.
    fn run_within(mut self, limit: Duration) -> Outcome<Output> {
        self.cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .own_session();
        let mut child = self
            .cmd
            .spawn()
            .map_err(|e| Fault::io(format!("cannot run git: {e}")))?;
        let leader = child.id();
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        let started = Instant::now();
        let (status, timed_out) = loop {
            match child.try_wait() {
                Ok(Some(status)) => break (Some(status), false),
                Ok(None) => {}
                Err(e) => {
                    kill_group(leader);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Fault::io(format!("cannot wait for git: {e}")));
                }
            }
            if started.elapsed() >= limit {
                kill_group(leader);
                let _ = child.kill();
                break (child.wait().ok(), true);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // A stream is only cut short if something outlived git and kept the pipe open.
        let collect = |rx: Option<mpsc::Receiver<Vec<u8>>>| {
            rx.and_then(|rx| rx.recv_timeout(Duration::from_secs(2)).ok())
                .unwrap_or_default()
        };
        Ok(Output {
            ok: !timed_out && status.is_some_and(|s| s.success()),
            code: status.and_then(|s| s.code()),
            timed_out,
            stdout: String::from_utf8_lossy(&collect(stdout)).into_owned(),
            stderr: String::from_utf8_lossy(&collect(stderr)).into_owned(),
        })
    }

    /// Runs the command and returns its stdout; a non-zero exit is an `Io` fault.
    fn checked(self) -> Outcome<String> {
        let label = self.label.clone();
        let out = self.run()?;
        if out.ok {
            Ok(out.stdout)
        } else {
            Err(Fault::io(format!(
                "git {label} failed: {}",
                out.stderr.trim()
            )))
        }
    }
}

/// Reads a pipe to its end on its own thread and sends what it read.
fn drain(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    rx
}

/// Sends SIGKILL to every process in the group led by `leader`. Safe Rust cannot call
/// `killpg`, so this runs the system `kill` program on the negative group id. Failure is
/// ignored: the group may already be gone.
fn kill_group(leader: u32) {
    let target = format!("-{leader}");
    for program in ["/bin/kill", "/usr/bin/kill"] {
        let sent = Command::new(program)
            .args(["-KILL", "--", &target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if sent.is_ok() {
            return;
        }
    }
}

fn require_dir(path: &Path) -> Outcome<()> {
    if path.is_dir() {
        Ok(())
    } else {
        Err(Fault::invalid(format!(
            "workspace {} does not exist",
            path.display()
        )))
    }
}

fn canonical(path: &Path) -> Outcome<PathBuf> {
    path.canonicalize()
        .map_err(|e| Fault::io(format!("cannot resolve {}: {e}", path.display())))
}

/// The commit a revision names, or `None` when it names nothing.
fn rev_commit(repo: &Path, rev: &str) -> Outcome<Option<String>> {
    let out = Git::new(repo)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{rev}^{{commit}}"))
        .run()?;
    let id = out.stdout.trim();
    Ok(if out.ok && !id.is_empty() {
        Some(id.to_string())
    } else {
        None
    })
}

/// `origin` when the repo has it, otherwise its first remote, otherwise none.
fn pick_remote(repo: &Path) -> Outcome<Option<String>> {
    let listed = Git::new(repo).arg("remote").checked()?;
    let names: Vec<&str> = listed
        .lines()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    Ok(names
        .iter()
        .find(|n| **n == "origin")
        .or_else(|| names.first())
        .map(|n| n.to_string()))
}

/// The commit at the tip of the remote's default branch, as far as this repo knows it.
fn remote_default_commit(repo: &Path, remote: &str) -> Outcome<Option<String>> {
    match start::remote_default_branch(repo, remote)? {
        Some(name) => rev_commit(repo, &format!("refs/remotes/{remote}/{name}")),
        None => Ok(None),
    }
}

fn symbolic_target(repo: &Path, name: &str) -> Outcome<Option<String>> {
    let out = Git::new(repo)
        .args(["symbolic-ref", "--quiet"])
        .arg(name)
        .run()?;
    let target = out.stdout.trim();
    Ok(if out.ok && !target.is_empty() {
        Some(target.to_string())
    } else {
        None
    })
}

/// Tracked paths that differ from the last commit or are staged, not counting the scratch
/// folder. Files git does not track are left out.
fn tracked_changes(pin: &Pinned) -> Outcome<Vec<String>> {
    let out = Git::pinned(pin)
        .args([
            "status",
            "--porcelain=v1",
            "--untracked-files=no",
            // Never look inside a nested repository (review B1, round 2).
            "--ignore-submodules=all",
            "--",
            ".",
            EXCLUDE_SCRATCH,
        ])
        .checked()?;
    Ok(out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect())
}

/// The paths the index holds as a gitlink (a nested repository, mode 160000). Read from the index alone.
fn index_gitlinks(pin: &Pinned) -> Outcome<Vec<String>> {
    let listed = Git::pinned(pin).args(["ls-files", "--stage", "-z"]).checked()?;
    // `<mode> <id> <stage>\t<path>`
    Ok(listed
        .split('\0')
        .filter_map(|entry| entry.split_once('\t').filter(|(meta, _)| meta.starts_with("160000 ")).map(|(_, path)| path.to_string()))
        .collect())
}

/// The paths the index holds as a gitlink (a nested repository, mode 160000) that the commit `base` does not hold as one
/// (`HEAD` when `base` is empty). Read from the index and the commit alone: git is never sent into a nested repository.
fn new_gitlinks(pin: &Pinned, base: &str) -> Outcome<Vec<String>> {
    let against = if base.is_empty() { "HEAD" } else { base };
    let raw = Git::pinned(pin)
        .args(["diff", "--cached", "--raw", "-z", "--no-renames", "--no-ext-diff", "--ignore-submodules=none"])
        .arg(against)
        .arg("--")
        .checked()?;
    let mut found = Vec::new();
    let mut parts = raw.split('\0');
    while let (Some(meta), Some(path)) = (parts.next(), parts.next()) {
        // `:<old mode> <new mode> <old id> <new id> <status>`
        let mut words = meta.trim_start_matches(':').split_whitespace();
        if let (Some(old), Some(new)) = (words.next(), words.next())
            && new == "160000"
            && old != "160000"
        {
            found.push(path.to_string());
        }
    }
    Ok(found)
}

/// Paths with uncommitted changes (including new files), not counting the scratch folder
/// and not counting files git ignores.
fn uncommitted_files(pin: &Pinned) -> Outcome<Vec<String>> {
    let out = Git::pinned(pin)
        .args([
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=all",
            "--",
            ".",
            EXCLUDE_SCRATCH,
        ])
        .checked()?;
    Ok(out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect())
}

/// Totals from `git show --numstat` lines: files, insertions, deletions. A binary file
/// (shown as `-`) counts as a changed file with no line counts.
fn parse_numstat<'a>(lines: impl Iterator<Item = &'a str>) -> (u32, u32, u32) {
    let (mut files, mut added, mut removed) = (0u32, 0u32, 0u32);
    for line in lines {
        let mut parts = line.splitn(3, '\t');
        let (Some(ins), Some(del), Some(_path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        files += 1;
        added = added.saturating_add(ins.parse().unwrap_or(0));
        removed = removed.saturating_add(del.parse().unwrap_or(0));
    }
    (files, added, removed)
}

/// A run id becomes a folder name and a branch name, so keep it to plain characters.
fn check_run_id(run: &RunId) -> Outcome<()> {
    let id = run.as_str();
    let plain = id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    let bad = id.is_empty()
        || id.len() > 100
        || !plain
        || id.starts_with(['.', '-'])
        || id.ends_with(['.'])
        || id.contains("..")
        || id.ends_with(".lock");
    if bad {
        Err(Fault::invalid(format!(
            "run id {id:?} cannot name a workspace"
        )))
    } else {
        Ok(())
    }
}
