//! The pointer a linked worktree keeps to its git folders, and the record that proves a worker
//! did not move it.
//!
//! A linked worktree is a folder with a `.git` FILE in it that says `gitdir: <folder>`; that folder
//! (`<common>/worktrees/<id>`) holds a `commondir` file pointing to the repository's own `.git`
//! and a `gitdir` file pointing back at the workspace. A worker may write all of these (its file
//! tools write the workspace, which holds `.git`), and git follows them: pointed at a repository
//! the worker made, with `core.fsmonitor` set to a command, the engine's own `git add -A` ran that
//! command as the person. So the engine records the pointer once, when it makes the workspace,
//! and before EVERY git call on the workspace reads the three files again, with plain file reads
//! and no git, and refuses when any of them differs. The call is then made with `--git-dir` and
//! `--work-tree` named, so the `.git` file is never consulted.
//!
//! A workspace with NO record is refused: what a folder looks like is something a worker can make, so
//! the shape of a git folder proves nothing. Only a record made when nk made the workspace does.

use nk_core::{Fault, Outcome};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// The start of every refusal of a changed pointer, so a reader (the engine, a test) knows it when it sees it.
pub const CHANGED: &str = "the workspace's git pointer was changed during the attempt";

/// The refusal of a workspace nk has no record of (made before nk recorded workspace pointers). Said whole, as written here.
pub const NO_RECORD: &str = "this workspace was made before nk recorded workspace pointers; start the run again";

/// Whether `message` is one of the refusals this crate gives for a workspace whose pointer cannot be trusted: a changed pointer
/// ([`CHANGED`]) or no record of it ([`NO_RECORD`]). The engine does not retry a workspace that gets either.
pub fn is_refusal(message: &str) -> bool {
    message.starts_with(CHANGED) || message.starts_with(NO_RECORD)
}

/// What the three files of a linked worktree said when they were recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pointer {
    /// The whole text of `<workspace>/.git`.
    pub(crate) dotgit: String,
    /// The folder that file names: `<common>/worktrees/<id>`.
    pub(crate) git_dir: PathBuf,
    /// The text of `<git_dir>/commondir`.
    pub(crate) commondir_file: String,
    /// The text of `<git_dir>/gitdir`.
    pub(crate) gitdir_file: String,
    /// The repository's own git folder, with links followed.
    pub(crate) common_dir: PathBuf,
}

/// A workspace whose pointer has been checked against its record: where git is to be told the
/// work tree and the git folder are, so that nothing the worker wrote is consulted.
#[derive(Clone, Debug)]
pub(crate) struct Pinned {
    pub(crate) work: PathBuf,
    pub(crate) git_dir: PathBuf,
    pub(crate) common_dir: PathBuf,
}

/// Reads the three files of the linked worktree at `work`, with plain file reads. `Err` says in
/// words which one could not be read or is not what a linked worktree has.
pub(crate) fn read(work: &Path) -> Result<Pointer, String> {
    let dotgit_path = work.join(".git");
    let meta = fs::symlink_metadata(&dotgit_path).map_err(|e| format!(".git cannot be read ({e})"))?;
    if !meta.is_file() {
        return Err(".git is no longer a plain file".to_string());
    }
    let dotgit = fs::read_to_string(&dotgit_path).map_err(|e| format!(".git cannot be read ({e})"))?;
    let target = dotgit
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.contains('\n'))
        .ok_or_else(|| ".git does not name one git folder".to_string())?;
    let git_dir = PathBuf::from(target);
    if !git_dir.is_absolute() {
        return Err(".git names a folder that is not a whole path".to_string());
    }
    let dir_meta = fs::symlink_metadata(&git_dir).map_err(|e| format!("the git folder the worktree names cannot be read ({e})"))?;
    if !dir_meta.is_dir() {
        return Err("the git folder the worktree names is not a folder".to_string());
    }
    let commondir_file = fs::read_to_string(git_dir.join("commondir")).map_err(|e| format!("commondir cannot be read ({e})"))?;
    let gitdir_file = fs::read_to_string(git_dir.join("gitdir")).map_err(|e| format!("gitdir cannot be read ({e})"))?;
    let common_dir = git_dir
        .join(commondir_file.trim())
        .canonicalize()
        .map_err(|e| format!("the repository folder commondir names cannot be resolved ({e})"))?;
    Ok(Pointer { dotgit, git_dir, commondir_file, gitdir_file, common_dir })
}

/// The first line of difference between what was recorded and what is there, in words, or `None`
/// when they agree.
pub(crate) fn difference(recorded: &Pointer, now: &Pointer) -> Option<&'static str> {
    if recorded.dotgit != now.dotgit {
        Some(".git was rewritten")
    } else if recorded.commondir_file != now.commondir_file {
        Some("commondir was rewritten")
    } else if recorded.gitdir_file != now.gitdir_file {
        Some("gitdir was rewritten")
    } else if recorded.common_dir != now.common_dir || recorded.git_dir != now.git_dir {
        Some("the folders it names are not the recorded ones")
    } else {
        None
    }
}

/// Whether the folder at `work` is named the way nk names the workspaces it makes: `run_<12 hex digits>-<8 hex digits>`, a run's
/// id (`nk_core::RunId::new`). It is how a caller that is only handed a folder (the engine resuming a run, the remote checks
/// sending a workspace) tells a workspace of nk's, which must have a record, from the person's own repository, which has none and
/// is asked as it always was. A worker cannot change the name: it writes inside the folder, not beside it.
pub(crate) fn named_like_a_workspace(work: &Path) -> bool {
    let Some(name) = work.file_name().and_then(|n| n.to_str()) else { return false };
    let Some((first, second)) = name.strip_prefix("run_").and_then(|rest| rest.split_once('-')) else { return false };
    let hex = |part: &str, len: usize| part.len() == len && part.chars().all(|c| c.is_ascii_hexdigit());
    hex(first, 12) && hex(second, 8)
}

/// Whether the workspace's own `HEAD` (`<git_dir>/HEAD`, a plain file read) still says it is on `branch`. Another run's worker
/// that could write this one's `HEAD` would make the engine's commit move a branch that is not the run's (review W4).
/// Not a reftable repository (refused at `prepare`: its `HEAD` file always says `ref: refs/heads/.invalid`).
pub(crate) fn head_names(git_dir: &Path, branch: &str) -> Result<(), String> {
    let text = fs::read_to_string(git_dir.join("HEAD")).map_err(|e| format!("HEAD cannot be read ({e})"))?;
    if text.trim() == format!("ref: refs/heads/{branch}") {
        Ok(())
    } else {
        Err("HEAD no longer names the run's branch (it has something else checked out)".to_string())
    }
}

/// The refusal for a workspace whose pointer is not what was recorded. `doing` finishes the
/// sentence ("nothing was recorded").
pub(crate) fn refused(doing: &str, why: &str) -> Fault {
    Fault::invalid(format!("{CHANGED}; {doing} ({why})"))
}

/// The refusal for a workspace nk has no record of.
pub(crate) fn no_record() -> Fault {
    Fault::invalid(NO_RECORD)
}

/// Where the record of the workspace `name` is kept: a file in a folder BESIDE the worktrees folder
/// (`worktrees.pointers`, not inside it, where only run folders are), which no worker can reach: a
/// worker writes its workspace and the temp folders, and the hidden list names every entry of
/// `~/.alluka/engine` that is not kept readable.
pub(crate) fn sidecar(worktrees_dir: &Path, name: &str) -> PathBuf {
    let own = worktrees_dir.file_name().and_then(|n| n.to_str()).unwrap_or("worktrees");
    worktrees_dir.with_file_name(format!("{own}.pointers")).join(name)
}

/// Writes the record, replacing an older one.
pub(crate) fn save(path: &Path, pointer: &Pointer) -> Outcome<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| Fault::io(format!("cannot create {}: {e}", parent.display())))?;
    }
    let text = serde_json::to_string(pointer).map_err(|e| Fault::internal(format!("cannot write the pointer record: {e}")))?;
    fs::write(path, text).map_err(|e| Fault::io(format!("cannot write {}: {e}", path.display())))
}

/// Reads a record written by [`save`]; `None` when there is none or it cannot be read.
pub(crate) fn load(path: &Path) -> Option<Pointer> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}
