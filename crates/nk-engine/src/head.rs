//! Asking a workspace which commit it is at.
//!
//! The commit of a change is made before `ChangeRecorded` is written. When that write fails, a
//! resumed run builds its head from the log and is one commit behind. [`reconcile`] reads the
//! workspace's own HEAD, and says what to do about it. Only a workspace that is a git checkout
//! (it has a `.git`) is asked; the plain folders of missions with no repository are not.

use std::path::Path;
use std::process::{Command, Stdio};


/// What the workspace's HEAD is, compared with the head the log gives.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Head {
    /// The workspace is not a checkout, git could not answer, or it says what the log says.
    AsLogged,
    /// The workspace is at this commit, which is not the log's and descends from it: a change was committed whose record never reached the log.
    Descends(String),
    /// The workspace is at this commit, which is not the log's and does not descend from it.
    Elsewhere(String),
    /// The workspace's git pointer is not what was recorded when it was made (the worker rewrote it), or nothing was recorded
    /// of it (it was made before nk recorded pointers): no git was run in it. The words are `nk-git`'s refusal.
    Refused(String),
}

/// A git command in `dir`, with the environment cleared of what could point it elsewhere, run the way `nk-git` runs its own on a
/// workspace: told by `--git-dir` and `--work-tree` where the RECORDED git folder is when the
/// workspace has a record, with `core.fsmonitor` off, and never fetching a missing object. `None` when it could not be run (and
/// when the workspace's pointer is not what was recorded: nothing is run then); `Some((success, stdout))` otherwise.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Option<(bool, String)> {
    let pinned = nk_git::pinned_git_args(dir).ok()?;
    let out = Command::new("git")
        .current_dir(dir)
        .args(pinned)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env(nk_git::GIT_ENV.0, nk_git::GIT_ENV.1)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// Compares the workspace at `dir` with `logged`, the head the log gives.
pub(crate) fn reconcile(dir: &Path, logged: &str) -> Head {
    if logged.is_empty() || !dir.join(".git").exists() {
        return Head::AsLogged;
    }
    // Before any git is run: a workspace whose pointer was rewritten, or that nk has no record of, is not asked at all.
    if let Err(refusal) = nk_git::pinned_git_args(dir) {
        return Head::Refused(refusal.message);
    }
    let Some((true, actual)) = git(dir, &["rev-parse", "HEAD"]) else { return Head::AsLogged };
    if actual.is_empty() || actual == logged {
        return Head::AsLogged;
    }
    match git(dir, &["merge-base", "--is-ancestor", logged, &actual]) {
        Some((true, _)) => Head::Descends(actual),
        Some((false, _)) => Head::Elsewhere(actual),
        None => Head::AsLogged,
    }
}
