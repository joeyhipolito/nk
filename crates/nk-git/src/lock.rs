//! One repository, one writer at a time, across processes.
//!
//! The lock inside the process (`GIT_LOCK`) keeps threads apart. Two `nk` programs on one Mac
//! share nothing in memory, so what they change in one repository (a fetch, a worktree, a branch,
//! a ref moved by a delivery) is kept apart by a file lock: `nk.lock` in the repository's common
//! git folder (the main `.git`, also for a linked worktree), taken with `flock` through
//! [`nk_proc::HeldLock`]. The system drops it the moment its holder dies, however it dies, so a
//! killed `nk` never leaves the repository locked.

use crate::Git;
use nk_core::{Fault, Outcome};
use nk_proc::HeldLock;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a taker waits for the repository's lock before it gives up with a fault.
pub const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(60);

/// The name of the lock file in the repository's common git folder.
pub const LOCK_FILE: &str = "nk.lock";

/// The repository's lock, held for as long as this value lives.
#[derive(Debug)]
pub struct RepoLock {
    _held: HeldLock,
    path: PathBuf,
}

impl RepoLock {
    /// The lock file this value holds.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Where the lock file of the repository that holds `dir` is: `nk.lock` in its common git folder.
/// `dir` is the repository's folder or any linked worktree of it.
pub fn lock_path(dir: &Path) -> Outcome<PathBuf> {
    let common = Git::new(dir).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]).checked()?;
    let common = common.trim();
    if common.is_empty() {
        return Err(Fault::io(format!("git gave no common git folder for {}", dir.display())));
    }
    Ok(Path::new(common).join(LOCK_FILE))
}

/// Takes the lock of the repository that holds `dir`, waiting at most `wait` for another holder.
/// When the time passes it is a fault that names the holder's process id (as that holder wrote
/// it), never a hang.
pub fn lock_repository(dir: &Path, wait: Duration) -> Outcome<RepoLock> {
    let path = lock_path(dir)?;
    take(dir, path, wait)
}

/// [`lock_repository`] for a workspace whose repository folder is already known (the pointer was
/// checked, so `common` is the real one): no git is run in the workspace to ask.
pub(crate) fn lock_in_common_dir(common: &Path, shown: &Path, wait: Duration) -> Outcome<RepoLock> {
    take(shown, common.join(LOCK_FILE), wait)
}

fn take(dir: &Path, path: PathBuf, wait: Duration) -> Outcome<RepoLock> {
    match HeldLock::take_waiting(&path, wait) {
        Ok(Ok(held)) => Ok(RepoLock { _held: held, path }),
        Ok(Err(holder)) => {
            let who = holder.map_or_else(|| "another nk".to_string(), |pid| format!("process {pid}"));
            Err(Fault::io(format!(
                "the repository {} is being changed by {who} (it holds {}); waited {:.0}s and gave up",
                dir.display(),
                path.display(),
                wait.as_secs_f64()
            )))
        }
        Err(error) => Err(Fault::io(format!("cannot take the repository lock {}: {error}", path.display()))),
    }
}
