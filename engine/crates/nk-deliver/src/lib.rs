//! Delivery: taking an accepted run's work the last step, because a person asked.
//!
//! A run leaves its work on a branch `nk/<run>` in the person's repository. This crate
//! reads the run's log, works out what that branch holds and whether it would merge now
//! ([`plan`]), says command by command what a delivery would do ([`Delivery::dry_run`]),
//! and does it ([`Delivery::apply`]) in one of three ways: write a patch file, merge into
//! the base branch, or push the branch and open a pull request.
//!
//! Nothing here runs on its own. `plan` only reads. A delivery changes the repository only
//! in the ways its mode says, never touches a working folder that has uncommitted changes,
//! never forces, and never pushes to the base branch. Nothing lands on a branch that the run
//! did not write down when it started or that the caller did not name.
#![forbid(unsafe_code)]
// Tests may unwrap.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod apply;
mod cmd;
mod lines;
mod message;
mod open;
mod plan;
mod steps;
#[cfg(test)]
mod tests;

pub use message::{Message, build_message};
pub use plan::plan;
pub use steps::{DryRun, Step};

use nk_core::{RunId, RunOutcome};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

/// The file written in a run's folder after it is delivered.
pub const DELIVERY_FILE: &str = "delivery.json";

/// How the work is delivered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Mode {
    /// Write the run's changes to a file (a folder gets a named file inside it). An
    /// existing file is never overwritten.
    Patch { out: PathBuf },
    /// Bring the work into the base branch as one commit or a merge commit.
    Merge {
        style: MergeStyle,
        /// The branch to merge into. `None` takes the branch the run wrote down when it started;
        /// a run that wrote none down (an old log, or a place lost in a restart) is refused until
        /// a branch is named.
        target: Option<String>,
    },
    /// Push the branch under a readable name and open a pull request with `gh`.
    PullRequest {
        /// The branch the pull request is against. `None` works it out as for `Merge`.
        target: Option<String>,
        /// The remote to push to. `None` means `origin`, or the only remote there is.
        remote: Option<String>,
    },
}

/// How a merge records the work in the base branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStyle {
    /// One new commit holding all the run's changes.
    Squash,
    /// A merge commit that keeps the run's own commits in history.
    MergeCommit,
}

/// How to run, and whether to go past the two refusals the caller may override.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The `git` program. Default: found on `PATH`.
    pub git: PathBuf,
    /// The `gh` program. Default: found on `PATH`.
    pub gh: PathBuf,
    /// The longest any one `git` or `gh` call may take. Default: two minutes.
    pub timeout: Duration,
    /// Extra environment for every child, on top of the parent's.
    pub env: Vec<(String, String)>,
    /// Deliver a run that failed, was cancelled or never finished.
    pub allow_unaccepted: bool,
    /// Deliver a run that already has a `delivery.json`; the old record is kept beside it.
    pub allow_repeat: bool,
    /// The longest a delivery waits for the repository's file lock (`nk.lock` in its common git
    /// folder) while another `nk` process changes the same repository. Default: one minute. When
    /// it passes the delivery is a fault that names the holder's process id and changes nothing.
    pub lock_wait: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            git: PathBuf::from("git"),
            gh: PathBuf::from("gh"),
            timeout: Duration::from_secs(120),
            env: Vec::new(),
            allow_unaccepted: false,
            allow_repeat: false,
            lock_wait: nk_git::DEFAULT_LOCK_WAIT,
        }
    }
}

/// Files, lines added and lines removed. Binary files count as changed files only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Stat {
    pub files: u32,
    pub insertions: u32,
    pub deletions: u32,
}

/// One file of the whole change, as `git diff --numstat` reports it. A rename is two files here
/// (the old path with its lines removed, the new one with its lines added).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileStat {
    /// The path as git has it, relative to the repository.
    pub path: String,
    pub insertions: u32,
    pub deletions: u32,
    /// Git gave no line counts for the file (`-`): it is not text.
    pub not_text: bool,
}

/// The lines one file of a small change added and removed (see [`Delivery::changed_lines`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileLines {
    /// The path as git has it, relative to the repository.
    pub path: String,
    /// Each line with its sign: `+` and the line added, or `-` and the line removed.
    pub lines: Vec<String>,
}

/// One commit the run added.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommitInfo {
    pub id: String,
    pub subject: String,
    pub stat: Stat,
}

/// Whether the work would merge into the target as it stands now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum MergeCheck {
    /// It would merge, giving this tree.
    Clean { tree: String },
    /// It would conflict in these files.
    Conflicts { files: Vec<String> },
    /// Merging would change nothing: the target already has this work.
    AlreadyIn,
    /// Git could not tell (for example, unrelated histories).
    Unknown { reason: String },
}

/// Where the target branch is checked out, if anywhere.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Checkout {
    NotCheckedOut,
    /// Checked out in `path` with no uncommitted changes to tracked files.
    Clean { path: PathBuf },
    /// Checked out in `path` with changes (or a merge, rebase or cherry-pick in progress).
    Dirty { path: PathBuf, why: String },
}

/// Whether the target has gained commits since the run started: yes, no, or not something that
/// can be told from what the run wrote down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Moved {
    /// The target is not where the run started or where it wrote the target down.
    Yes,
    /// It is where it was.
    No,
    /// Nothing the run wrote down can be compared with: a pull request is against the remote's
    /// copy of the branch, and the run wrote down only the copy it had here.
    CannotTell,
}

impl Moved {
    /// Whether the target is known to have moved.
    pub fn is_yes(self) -> bool {
        self == Moved::Yes
    }
}

/// The branch the work is going into, and how it stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Target {
    /// The branch's name, as the pull request or merge calls it.
    pub branch: String,
    /// The ref compared against: the local branch, or for a pull request the remote's copy.
    pub reference: String,
    pub tip: String,
    /// Whether the target has commits the run did not start from: yes, no, or cannot tell.
    pub moved: Moved,
    /// How many commits the target gained since the run's base commit.
    pub commits_since_base: u32,
    pub merge: MergeCheck,
    pub checkout: Checkout,
}

/// The findings a review of a fix left open on an accepted run, by where they are, and its follow-up mission when one was
/// written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OpenFindings {
    /// Findings in the run's own work.
    pub in_work: usize,
    /// Findings in code the run did not change.
    pub elsewhere: usize,
    /// The follow-up mission, `followup.md` in the run's folder, when it is there.
    pub follow_up: Option<PathBuf>,
}

/// What a delivery found out about a run. Make one with [`plan`].
#[derive(Clone, Debug, Serialize)]
pub struct Delivery {
    pub run: RunId,
    pub title: String,
    /// `None` if the log has no `RunFinished`.
    pub outcome: Option<RunOutcome>,
    pub run_dir: PathBuf,
    pub repo: PathBuf,
    /// The run's branch, `nk/<run>`.
    pub branch: String,
    pub branch_tip: String,
    pub base_commit: String,
    /// The commits the run added, oldest first.
    pub commits: Vec<CommitInfo>,
    /// The whole change from the base commit to the branch.
    pub totals: Stat,
    /// The same change file by file, in the order git lists them (by path).
    pub files: Vec<FileStat>,
    /// `None` for a patch when no target branch could be found.
    pub target: Option<Target>,
    /// The remote a pull request goes through; for other modes, the repository's default
    /// remote if it has one.
    pub remote: Option<String>,
    /// The commit message, and pull request title and body, built from the log.
    pub message: Message,
    /// Things worth a look that do not stop the delivery.
    pub warnings: Vec<String>,
    /// The open findings a review left on this accepted run, and its follow-up mission. `None` when it has none, and then
    /// nothing about the plan differs from what it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_findings: Option<OpenFindings>,
    pub mode: Mode,
    #[serde(skip)]
    pub(crate) settings: Settings,
}

/// What a delivery did. Also the content of `delivery.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivered {
    pub run: RunId,
    /// `patch`, `squash`, `merge_commit` or `pull_request`.
    pub mode: String,
    pub at_ms: u64,
    pub branch: String,
    /// The branch that was merged into or that the pull request is against.
    pub target: Option<String>,
    /// The new commit on the target, for a merge.
    pub commit: Option<String>,
    /// The pull request's address.
    pub pull_request: Option<String>,
    /// The branch pushed for the pull request, and the remote it went to.
    pub pushed_as: Option<String>,
    pub remote: Option<String>,
    /// The patch file written.
    pub patch: Option<PathBuf>,
}
