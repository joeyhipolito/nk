//! Sending a run's change to the Nanika server as one unified diff (`nika run patch`), and
//! recording how a run was delivered (`nika run delivered`).
//!
//! The link never calls git. Whoever builds it hands in a [`PatchSource`]: a function from
//! the run's workspace facts to the diff. The uploader asks it on the link's background
//! thread, after each `ChangeRecorded` and once more when the run finishes, and only ever
//! for the newest: a request that is still waiting when a newer one arrives is simply
//! answered once, with the newest diff. Posts and questions are never held up by a
//! pause after a failure, because the pause is a wake-up time, not a sleep.

use crate::command::Arg;
use crate::upload::{BACKOFF_DOUBLINGS, Step};
use crate::{NikaCli, Shared};
use nk_core::env::Clean;
use nk_core::{Event, EventKind, Fault, FaultKind, Outcome, RunId, Workspace};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

/// The most the Nanika server stores as one run's patch.
pub(crate) const PATCH_LIMIT: usize = 8 * 1024 * 1024;

/// What a [`PatchSource`] is asked: the facts the link learned from the run's own events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchRequest {
    /// The run whose change is wanted.
    pub run: RunId,
    /// The repository the mission named (from `RunStarted`), when it named one. The run's
    /// branch lives on there after its workspace has been removed.
    pub repo: Option<PathBuf>,
    /// The run's workspace (from `WorkspaceReady`): its folder, branch and base commit. The
    /// folder may no longer exist.
    pub workspace: Workspace,
}

/// The change of a run, as a [`PatchSource`] gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchDiff {
    /// The unified diff from the base commit to the run's branch, as git printed it. Empty
    /// when the run changed nothing, and then nothing is sent.
    pub diff: Vec<u8>,
    /// The diff was cut to fit a size cap (between files).
    pub cut: bool,
    /// How many changed files the cut left out.
    pub files_left_out: u32,
}

/// A function from a run's workspace facts to its diff. It runs on the link's background
/// thread, so it may take a moment; a panic in it is caught and counts as a failure.
pub type PatchSource = Arc<dyn Fn(&PatchRequest) -> Outcome<PatchDiff> + Send + Sync>;

/// How a run's work was delivered, as `nika run delivered` records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryHow {
    /// A patch file was written.
    Patch,
    /// The work was merged into a branch.
    Merge,
    /// A pull request was opened.
    PullRequest,
}

impl DeliveryHow {
    /// The word `nika run delivered --how` takes.
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryHow::Patch => "patch",
            DeliveryHow::Merge => "merge",
            DeliveryHow::PullRequest => "pull_request",
        }
    }
}

impl NikaCli {
    /// Tells the Nanika server how a run was delivered: `nika run delivered <run> --how …`,
    /// with the branch it went into (`target`, exact) and the pull request's address when there
    /// are some. The address is words that people read (a program printed it, and it may carry
    /// a secret in its query), so it is cleaned text: a secret value in it is masked before it is
    /// sent. An error here is the caller's to show as a warning; delivering has already
    /// happened.
    pub fn record_delivery(&self, run: &RunId, how: DeliveryHow, target: Option<&str>, address: Option<&Clean>) -> Outcome<()> {
        self.run(&delivered_args(run.as_str(), how, target, address), None).map(|_| ())
    }
}

/// `nika run patch <run>`: the diff is given on standard input.
pub(crate) fn run_patch_args(run: &str) -> Vec<Arg> {
    vec![Arg::literal("run"), Arg::literal("patch"), Arg::exact(run)]
}

/// `nika run delivered <run> --how H [--target BRANCH] [--address URL]`.
pub(crate) fn delivered_args(run: &str, how: DeliveryHow, target: Option<&str>, address: Option<&Clean>) -> Vec<Arg> {
    let mut args = vec![Arg::literal("run"), Arg::literal("delivered"), Arg::exact(run), Arg::literal("--how"), Arg::literal(how.as_str())];
    if let Some(target) = target {
        args.push(Arg::literal("--target"));
        args.push(Arg::exact(target));
    }
    if let Some(address) = address {
        args.push(Arg::literal("--address"));
        args.push(Arg::words(address));
    }
    args
}

/// What goes on standard input: the diff, and for a cut diff a first line that says so
/// (`git apply` and `patch` both skip text before the first file).
pub(crate) fn body_for(patch: &PatchDiff) -> Vec<u8> {
    if !patch.cut {
        return patch.diff.clone();
    }
    let files = match patch.files_left_out {
        1 => "1 more file".to_string(),
        n => format!("{n} more files"),
    };
    let mut body = format!("# This patch was cut to fit Nanika's size limit: {files} of the run's change are not in it. The run's branch has the whole change.\n").into_bytes();
    body.extend_from_slice(&patch.diff);
    body
}

/// What is known about one run's patch, and whether a newer one is wanted.
#[derive(Default)]
pub(crate) struct PatchState {
    repo: Option<PathBuf>,
    workspace: Option<Workspace>,
    /// A patch newer than the last one sent is wanted. One flag, not a queue: the diff is
    /// worked out when it is sent, so a waiting request is always replaced by the newest.
    wanted: bool,
    /// Patches are not sent for this run (the program has no such command).
    off: bool,
    failures: u32,
    retry_at: Option<Instant>,
    /// The last reason a patch could not be sent, for the warning at the end.
    last_failure: Option<String>,
    /// A patch that could never be made (not a fault worth retrying) was already reported.
    unusable_said: bool,
}

impl PatchState {
    /// Learns from one event of the run.
    pub(crate) fn observe(&mut self, event: &Event) {
        match &event.kind {
            EventKind::RunStarted { repo, .. } => self.repo.clone_from(repo),
            EventKind::WorkspaceReady { path, branch, base_commit } => {
                self.workspace = (!branch.is_empty()).then(|| Workspace { path: path.clone(), branch: branch.clone(), base_commit: base_commit.clone() });
            }
            EventKind::ChangeRecorded { .. } | EventKind::RunFinished { .. } => self.wanted = true,
            _ => {}
        }
    }

    /// A patch is waiting to be sent.
    pub(crate) fn pending(&self) -> bool {
        self.wanted && !self.off && self.workspace.is_some()
    }

    /// When a failed patch should be tried again.
    pub(crate) fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    /// Works out the newest patch and sends it, if one is wanted. With `force`, a pause
    /// that has not ended is ignored.
    pub(crate) fn advance(&mut self, shared: &Shared, run: &RunId, force: bool) -> Step {
        let (Some(source), Some(workspace)) = (shared.patch_source.clone(), self.workspace.clone()) else {
            return Step::Done;
        };
        if !self.pending() {
            return Step::Done;
        }
        if !force && self.retry_at.is_some_and(|at| Instant::now() < at) {
            return Step::Retry;
        }
        self.retry_at = None;
        // From here on the request is being answered; a newer event sets it again.
        self.wanted = false;
        let request = PatchRequest { run: run.clone(), repo: self.repo.clone(), workspace };
        let patch = match catch_unwind(AssertUnwindSafe(|| source(&request))) {
            Ok(Ok(patch)) => patch,
            Ok(Err(fault)) => return self.source_failed(shared, run, fault),
            Err(_) => return self.retry(shared, Fault::internal("the patch source panicked")),
        };
        if patch.diff.is_empty() && !patch.cut {
            self.failures = 0;
            return Step::Done;
        }
        let body = body_for(&patch);
        if body.len() > PATCH_LIMIT {
            shared.warn(format!("the patch of {run} is {} bytes, over the Nanika server's limit of {PATCH_LIMIT}, so it was not sent", body.len()));
            return Step::Done;
        }
        match shared.call(&run_patch_args(run.as_str()), Some(body)) {
            Ok(_) => {
                self.failures = 0;
                self.last_failure = None;
                Step::Done
            }
            Err(fault) => self.nika_failed(shared, fault),
        }
    }

    /// The source could not give a diff. A request that can never work (bad facts) is said
    /// once and dropped; anything else is an outage to wait out.
    fn source_failed(&mut self, shared: &Shared, run: &RunId, fault: Fault) -> Step {
        if fault.kind == FaultKind::Invalid || fault.kind == FaultKind::Cancelled {
            if !self.unusable_said {
                self.unusable_said = true;
                shared.warn(format!("the change of {run} is not sent to Nanika: {}", fault.message));
            }
            return Step::Done;
        }
        self.retry(shared, fault)
    }

    /// `nika run patch` failed. A program without the command switches patches off; anything
    /// else is an outage.
    fn nika_failed(&mut self, shared: &Shared, fault: Fault) -> Step {
        let text = fault.message.to_lowercase();
        if text.contains("unknown command \"run\"") || text.contains("unknown run command") {
            self.switch_off(shared, "this `nika` program has no `run patch` command (it is too old)".to_string());
            return Step::Done;
        }
        if text.starts_with("cannot start") {
            self.switch_off(shared, fault.message);
            return Step::Done;
        }
        self.retry(shared, fault)
    }

    /// Wants the patch again after a pause that doubles with each failure in a row (the
    /// same back-off as the event upload).
    fn retry(&mut self, shared: &Shared, fault: Fault) -> Step {
        self.wanted = true;
        self.failures += 1;
        let doublings = (self.failures - 1).min(BACKOFF_DOUBLINGS);
        self.retry_at = Some(Instant::now() + shared.upload_pause.saturating_mul(1 << doublings));
        shared.remember(&fault);
        self.last_failure = Some(shared.launcher.redact(&fault.message).into_string());
        Step::Retry
    }

    fn switch_off(&mut self, shared: &Shared, why: String) {
        self.off = true;
        self.wanted = false;
        shared.warn(format!("the run's change is not uploaded to Nanika: {why}"));
    }

    /// The warning for a patch that could not be sent in the end, with the command that
    /// finishes the job by hand when the facts for it are known.
    pub(crate) fn unsent_warning(&self, run: &RunId) -> String {
        let why = self.last_failure.clone().unwrap_or_else(|| "no reason was given".to_string());
        let by_hand = match (&self.repo, &self.workspace) {
            (Some(repo), Some(workspace)) => format!(
                " To send it later, run `git -C {} diff --binary {}..{} | nika run patch {run}`.",
                repo.display(),
                workspace.base_commit,
                workspace.branch
            ),
            _ => String::new(),
        };
        format!("the change of {run} was not uploaded to Nanika as a patch: Nanika could not be reached ({why}). The run's branch has it.{by_hand}")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use nk_core::env::clean;

    #[test]
    fn the_nika_commands_name_the_run_and_every_fact_given() {
        assert_eq!(run_patch_args("run_1"), ["run", "patch", "run_1"]);
        assert_eq!(delivered_args("run_1", DeliveryHow::Patch, None, None), ["run", "delivered", "run_1", "--how", "patch"]);
        assert_eq!(
            delivered_args("run_1", DeliveryHow::Merge, Some("main"), None),
            ["run", "delivered", "run_1", "--how", "merge", "--target", "main"]
        );
        assert_eq!(
            delivered_args("run_1", DeliveryHow::PullRequest, Some("main"), Some(&clean("https://x/pr/1"))),
            ["run", "delivered", "run_1", "--how", "pull_request", "--target", "main", "--address", "https://x/pr/1"]
        );
    }

    #[test]
    fn the_address_of_a_delivery_is_words_and_a_secret_in_its_query_is_masked() {
        let args = delivered_args("run_1", DeliveryHow::PullRequest, Some("main"), Some(&clean("https://forge.example/pr/7?token=abc&page=2")));
        let address = args.last().expect("an address");
        assert!(address.is_words());
        assert_eq!(*address, "https://forge.example/pr/7?token=[redacted]&page=2");
        assert!(args.iter().filter(|arg| arg.is_words()).count() == 1, "only the address is words: the branch is exact");
    }

    #[test]
    fn an_uncut_diff_is_sent_as_it_is_and_a_cut_one_starts_with_a_line_saying_so() {
        let whole = PatchDiff { diff: b"diff --git a/x b/x\n".to_vec(), cut: false, files_left_out: 0 };
        assert_eq!(body_for(&whole), whole.diff);
        let cut = PatchDiff { diff: b"diff --git a/x b/x\n".to_vec(), cut: true, files_left_out: 3 };
        let body = String::from_utf8_lossy(&body_for(&cut)).to_string();
        let (first, rest) = body.split_once('\n').unwrap_or(("", ""));
        assert!(first.starts_with("# This patch was cut") && first.contains("3 more files"), "{first}");
        assert_eq!(rest, "diff --git a/x b/x\n");
        let one = PatchDiff { diff: Vec::new(), cut: true, files_left_out: 1 };
        assert!(String::from_utf8_lossy(&body_for(&one)).contains("1 more file of"));
    }
}
