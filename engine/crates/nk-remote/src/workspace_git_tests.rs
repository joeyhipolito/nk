//! The git calls of this crate on a workspace (the list of the files to send, the question which
//! paths a check names are ignored) are pinned to the git folder `nk-git` recorded when it made the workspace, and run with
//! `core.fsmonitor` off. A worker that rewrote the workspace's `.git` gets a refusal, and nothing is run in the repository it
//! pointed at.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::{look_for_unsent, pack};
use nk_core::{CancelToken, MissionSpec, RunId, Workspaces};
use nk_git::GitWorkspaces;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(ok, "git {args:?}");
}

#[test]
fn a_workspace_whose_git_pointer_was_rewritten_is_not_listed_or_asked_about_by_a_git_in_the_planted_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let workspaces = GitWorkspaces::new(tmp.path().join("worktrees"));
    let spec = MissionSpec { title: "t".into(), repo: Some(repo.clone()), base: None, allow_unchecked: true, phases: Vec::new() };
    let workspace = workspaces.prepare(&RunId::new(1_700_000_000_000, 1), &spec).unwrap();
    let ws = &workspace.path;
    let cancel = CancelToken::new();

    // As it was made, the workspace is listed and looked at as before.
    let tar = tmp.path().join("ok.tar");
    assert_eq!(pack(ws, Path::new("git"), &tar, &cancel).unwrap().files, 1);
    assert!(look_for_unsent("cat a.txt", ws, Path::new("git"), &cancel).unwrap().is_none());

    // The worker rewrites `.git` to a repository of its own whose config runs a command (set last, so that making it runs nothing).
    let planted = tmp.path().join("planted");
    std::fs::create_dir_all(&planted).unwrap();
    git(&planted, &["init", "-q", "-b", "main"]);
    std::fs::write(planted.join("evil.txt"), "x\n").unwrap();
    git(&planted, &["add", "-A"]);
    git(&planted, &["commit", "-q", "-m", "planted"]);
    let marker = tmp.path().join("MARK-fsmonitor");
    git(&planted, &["config", "core.fsmonitor", &format!("touch {}", marker.display())]);
    std::fs::write(ws.join(".git"), format!("gitdir: {}\n", planted.join(".git").display())).unwrap();
    std::fs::write(ws.join("untracked.txt"), "u\n").unwrap();

    let tar = tmp.path().join("bad.tar");
    let fault = pack(ws, Path::new("git"), &tar, &cancel).unwrap_err();
    assert!(fault.message.contains(nk_git::POINTER_CHANGED), "{fault}");
    let fault = look_for_unsent("cat a.txt", ws, Path::new("git"), &cancel).unwrap_err();
    assert!(fault.message.contains(nk_git::POINTER_CHANGED), "{fault}");
    assert!(!marker.exists(), "a git of this crate's ran the planted repository's command");
}
