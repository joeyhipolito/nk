//! A run's whole change as one unified diff, for sending it somewhere (the Nanika server).
//!
//! Read-only: nothing here changes a repository, a worktree or a branch. The diff is asked
//! of the run's workspace while it still exists and otherwise of the repository, because
//! the run's branch outlives its workspace.

use super::{Git, GitWorkspaces, Pinned, drain, kill_group};
use nk_core::{Fault, FaultKind, Outcome, Workspace};
use std::io::Read;
use nk_proc::OwnSession;
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The default size cap of a patch. The Nanika server stores at most 8 MiB per run; the small
/// margin leaves room for the one line a sender may put in front of a cut patch.
pub const DEFAULT_PATCH_CAP: usize = 8 * 1024 * 1024 - 4096;

/// What a header line of a file in a git diff starts with.
const FILE_HEADER: &[u8] = b"diff --git ";

/// The change a run made: everything from its base commit to its branch, as one unified
/// diff that `git apply` accepts (binary files included).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPatch {
    /// The diff, exactly as git printed it, or its first files when it was cut. Empty when
    /// the run changed nothing.
    pub diff: Vec<u8>,
    /// The diff was longer than the cap and was cut. It is cut between files, so what is
    /// here is whole files only.
    pub cut: bool,
    /// How many changed files are not in `diff` because of the cut. Zero when not cut.
    pub files_left_out: u32,
}

impl GitWorkspaces {
    /// Changes the size cap of [`GitWorkspaces::run_patch`] (default [`DEFAULT_PATCH_CAP`]).
    pub fn with_patch_cap(mut self, bytes: usize) -> Self {
        self.patch_cap = bytes;
        self
    }

    /// The whole change of a run as one unified diff: `git diff --binary <base commit>..<the
    /// run's branch>`.
    ///
    /// It is asked of the workspace while that folder exists. After the workspace has been
    /// released it is asked of `repo`, where the branch lives on. A workspace with no branch
    /// (a mission with no repository) and a run with no commits both give an empty diff.
    ///
    /// Read-only, and limited in time (the same limit as the fetch in `prepare`). When the
    /// diff is longer than the cap it is cut at a file boundary, and the result says how
    /// many files were left out. Memory use is bounded by the cap, not by the diff.
    pub fn run_patch(&self, workspace: &Workspace, repo: Option<&Path>) -> Outcome<RunPatch> {
        if workspace.branch.is_empty() {
            return Ok(RunPatch {
                diff: Vec::new(),
                cut: false,
                files_left_out: 0,
            });
        }
        if workspace.path.is_dir() {
            // Asked through the checked pointer. A workspace whose pointer was
            // changed is not asked at all; the repository, when it is named, still has the branch.
            let asked = self.pin(workspace, "nothing was read").and_then(|pin| self.patch_in(&pin.work, workspace, Some(&pin)));
            match asked {
                Ok(patch) => return Ok(patch),
                // The folder can be removed between the check and the command; the
                // repository still has the branch.
                Err(fault) if (workspace.path.is_dir() && !super::is_pointer_refusal(&fault.message)) || repo.is_none() => return Err(fault),
                Err(_) => {}
            }
        }
        match repo {
            Some(repo) => {
                super::ensure_repo(repo)?;
                self.patch_in(repo, workspace, None)
            }
            None => Err(Fault::invalid(format!(
                "workspace {} is gone and the run has no repository to ask instead",
                workspace.path.display()
            ))),
        }
    }

    fn patch_in(&self, dir: &Path, workspace: &Workspace, pin: Option<&Pinned>) -> Outcome<RunPatch> {
        if workspace.base_commit.is_empty() || workspace.base_commit.starts_with('-') {
            return Err(Fault::invalid(format!(
                "base commit {:?} is not a commit",
                workspace.base_commit
            )));
        }
        let range = format!("{}..refs/heads/{}", workspace.base_commit, workspace.branch);
        let files = changed_files(dir, pin, &range, self.fetch_timeout)?;
        let (text, over) = diff_capped(dir, pin, &range, self.patch_cap, self.fetch_timeout)?;
        if !over {
            return Ok(RunPatch {
                diff: text,
                cut: false,
                files_left_out: 0,
            });
        }
        let keep = last_file_boundary(&text);
        let kept = text[..keep].to_vec();
        let included = count_files(&kept);
        Ok(RunPatch {
            diff: kept,
            cut: true,
            files_left_out: files.saturating_sub(included).max(1),
        })
    }
}

/// Git for `dir`: through the checked pointer when it is a workspace's, as it is otherwise.
fn git_in(dir: &Path, pin: Option<&Pinned>) -> Git {
    match pin {
        Some(pin) => Git::pinned(pin),
        None => Git::new(dir),
    }
}

/// The arguments every diff of a run uses, so the file count and the diff agree. `extra`
/// goes right after `diff`.
fn diff_args(extra: &[&str], range: &str) -> Vec<String> {
    let mut args = vec!["diff".to_string()];
    args.extend(extra.iter().map(|s| (*s).to_string()));
    for fixed in [
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ] {
        args.push(fixed.to_string());
    }
    args.push(range.to_string());
    args.push("--".to_string());
    args
}

/// How many files the diff of `range` changes (names only, so it is cheap).
fn changed_files(dir: &Path, pin: Option<&Pinned>, range: &str, limit: Duration) -> Outcome<u32> {
    let out = git_in(dir, pin)
        .args(diff_args(&["--name-only", "-z"], range))
        .run_within(limit)?;
    if out.timed_out {
        return Err(Fault::new(
            FaultKind::Timeout,
            format!("git diff --name-only timed out after {}s", limit.as_secs()),
        ));
    }
    if !out.ok {
        return Err(Fault::io(format!(
            "git diff --name-only failed: {}",
            out.stderr.trim()
        )));
    }
    Ok(out
        .stdout
        .split('\0')
        .filter(|name| !name.is_empty())
        .count() as u32)
}

/// Runs `git diff --binary <range>` and keeps at most `cap` bytes plus one, so the caller
/// can tell whether there was more. Past that git is stopped. The second value is true when
/// the diff is longer than `cap`.
fn diff_capped(dir: &Path, pin: Option<&Pinned>, range: &str, cap: usize, limit: Duration) -> Outcome<(Vec<u8>, bool)> {
    let mut git = git_in(dir, pin).args(diff_args(&["--binary"], range));
    git.cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .own_session();
    let mut child = git
        .cmd
        .spawn()
        .map_err(|e| Fault::io(format!("cannot run git: {e}")))?;
    let leader = child.id();
    let stderr = child.stderr.take().map(drain);
    let Some(mut stdout) = child.stdout.take() else {
        kill_group(leader);
        let _ = child.wait();
        return Err(Fault::internal("git diff has no standard output"));
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        while kept.len() <= cap {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => kept.extend_from_slice(&buf[..n.min(cap + 1 - kept.len())]),
            }
        }
        // Dropping the pipe here ends git's output if it had more to say.
        drop(stdout);
        let _ = tx.send(kept);
    });
    let started = Instant::now();
    let mut timed_out = false;
    let kept = loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(kept) => break kept,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if started.elapsed() >= limit {
                    timed_out = true;
                    kill_group(leader);
                    let _ = child.kill();
                    break rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break Vec::new(),
        }
    };
    let over = kept.len() > cap;
    if over {
        // More was coming; stop git rather than let it write to a closed pipe.
        kill_group(leader);
        let _ = child.kill();
    }
    let status = child.wait().ok();
    if timed_out {
        return Err(Fault::new(
            FaultKind::Timeout,
            format!("git diff timed out after {}s", limit.as_secs()),
        ));
    }
    if !over && !status.is_some_and(|s| s.success()) {
        let text = stderr
            .and_then(|rx| rx.recv_timeout(Duration::from_secs(2)).ok())
            .unwrap_or_default();
        return Err(Fault::io(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&text).trim()
        )));
    }
    Ok((kept, over))
}

/// Where each file of a diff starts: offsets of `diff --git ` at the start of a line.
fn file_starts(diff: &[u8]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at < diff.len() {
        if diff[at..].starts_with(FILE_HEADER) {
            starts.push(at);
        }
        match diff[at..].iter().position(|b| *b == b'\n') {
            Some(newline) => at += newline + 1,
            None => break,
        }
    }
    starts
}

/// The start of the last file in `diff`: everything before it is whole files. The last file
/// itself may have been cut short, so it is dropped. Zero when only one file was seen.
fn last_file_boundary(diff: &[u8]) -> usize {
    file_starts(diff).last().copied().unwrap_or(0)
}

fn count_files(diff: &[u8]) -> u32 {
    file_starts(diff).len() as u32
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn a_file_starts_only_where_a_line_begins_with_the_header() {
        let first = "diff --git a/x b/x\n";
        let inside = "+diff --git not a header\n diff --git neither\n";
        let diff = format!("{first}{inside}diff --git a/y b/y\n");
        assert_eq!(
            file_starts(diff.as_bytes()),
            vec![0, first.len() + inside.len()]
        );
        assert_eq!(count_files(diff.as_bytes()), 2);
    }

    #[test]
    fn the_boundary_is_the_last_header_and_zero_for_one_file() {
        let first = "diff --git a/x b/x\n+1\n";
        let two = format!("{first}diff --git a/y b/y\n+2");
        assert_eq!(last_file_boundary(two.as_bytes()), first.len());
        assert_eq!(last_file_boundary(b"diff --git a/x b/x\n+1"), 0);
        assert_eq!(last_file_boundary(b""), 0);
    }
}
