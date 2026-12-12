//! In nk-remote: a workspace nk has no record of (made before nk recorded workspace
//! pointers) is neither listed for sending nor asked about by any git, whatever its `.git` says; the person's own repository,
//! which is not a workspace, is sent as it always was.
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

fn make_repo(parent: &Path) -> std::path::PathBuf {
    let repo = parent.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    repo
}

/// A repository the worker made: a clean filter and a partial-clone remote that both run `touch <marker>`. Config last.
fn plant(dir: &Path, marker: &Path) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("evil.txt"), "x\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "planted"]);
    std::fs::create_dir_all(dir.join(".git").join("info")).unwrap();
    std::fs::write(dir.join(".git").join("info").join("attributes"), "* filter=x\n").unwrap();
    git(dir, &["config", "filter.x.clean", &format!("touch {}; cat", marker.display())]);
    git(dir, &["config", "core.repositoryformatversion", "1"]);
    git(dir, &["config", "extensions.partialClone", "origin"]);
    git(dir, &["config", "remote.origin.promisor", "true"]);
    git(dir, &["config", "remote.origin.url", &format!("ext::sh -c 'touch {}' %G", marker.display())]);
    git(dir, &["config", "protocol.ext.allow", "always"]);
    dir.join(".git")
}

#[test]
fn a_workspace_with_no_record_is_neither_listed_nor_asked_about_whatever_its_git_file_says() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = make_repo(tmp.path());
    let workspaces = GitWorkspaces::new(tmp.path().join("worktrees"));
    let spec = MissionSpec { title: "t".into(), repo: Some(repo.clone()), base: None, allow_unchecked: true, phases: Vec::new() };
    let workspace = workspaces.prepare(&RunId::new(1_700_000_000_000, 1), &spec).unwrap();
    let ws = &workspace.path;
    let cancel = CancelToken::new();

    // As it was made, it is listed and looked at as before.
    assert_eq!(pack(ws, Path::new("git"), &tmp.path().join("ok.tar"), &cancel).unwrap().files, 1);
    assert!(look_for_unsent("cat a.txt", ws, Path::new("git"), &cancel).unwrap().is_none());

    // Made before nk recorded workspace pointers: the record is not there. Its `.git` is untouched, and still the real one.
    let record = ws.parent().unwrap().with_file_name("worktrees.pointers").join(ws.file_name().unwrap());
    std::fs::remove_file(&record).unwrap();
    let said = "this workspace was made before nk recorded workspace pointers; start the run again";
    let fault = pack(ws, Path::new("git"), &tmp.path().join("old.tar"), &cancel).unwrap_err();
    assert!(fault.message.contains(said), "{fault}");
    let fault = look_for_unsent("cat a.txt", ws, Path::new("git"), &cancel).unwrap_err();
    assert!(fault.message.contains(said), "{fault}");

    // And the same with `.git` pointed at a repository of the worker's own.
    let marker = tmp.path().join("MARK-planted");
    let planted = plant(&tmp.path().join("planted"), &marker);
    std::fs::write(ws.join(".git"), format!("gitdir: {}\n", planted.display())).unwrap();
    std::fs::write(ws.join("untracked.txt"), "u\n").unwrap();
    let fault = pack(ws, Path::new("git"), &tmp.path().join("bad.tar"), &cancel).unwrap_err();
    assert!(fault.message.contains(said), "{fault}");
    let fault = look_for_unsent("cat a.txt", ws, Path::new("git"), &cancel).unwrap_err();
    assert!(fault.message.contains(said), "{fault}");
    assert!(!marker.exists(), "a git of this crate's ran the planted repository's command");
}

/// `nk remote check` is run on the person's own repository, which is not a workspace and has no record: it is listed and looked at
/// as it always was.
#[test]
fn the_persons_own_repository_is_listed_and_looked_at_as_it_always_was() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = make_repo(tmp.path());
    let cancel = CancelToken::new();
    assert_eq!(pack(&repo, Path::new("git"), &tmp.path().join("own.tar"), &cancel).unwrap().files, 1);
    assert!(look_for_unsent("cat a.txt", &repo, Path::new("git"), &cancel).unwrap().is_none());
}
