//! `run_patch` against real git in throwaway repositories.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::FaultKind;
use std::fs;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git starts");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn spec(repo: &Path) -> MissionSpec {
    MissionSpec {
        title: "t".into(),
        repo: Some(repo.to_path_buf()),
        base: None,
        allow_unchecked: true,
        phases: Vec::new(),
    }
}

/// A repo with `a.txt` and `b.txt`, and a prepared workspace for a run in it.
fn setup(cap: Option<usize>) -> (TempDir, PathBuf, GitWorkspaces, Workspace) {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
    fs::write(repo.join("b.txt"), "bee\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let mut workspaces = GitWorkspaces::new(tmp.path().join("wt"));
    if let Some(cap) = cap {
        workspaces = workspaces.with_patch_cap(cap);
    }
    let workspace = workspaces
        .prepare(&RunId::new(1_700_000_000_000, 1), &spec(&repo))
        .unwrap();
    (tmp, repo, workspaces, workspace)
}

fn write(workspace: &Workspace, name: &str, bytes: &[u8]) {
    fs::write(workspace.path.join(name), bytes).unwrap();
}

fn commit(workspaces: &GitWorkspaces, workspace: &Workspace, message: &str) {
    assert!(
        workspaces.record(workspace, message).unwrap().is_some(),
        "{message} recorded nothing"
    );
}

/// What git itself says the run changed, for comparing with `run_patch`.
fn expected_diff(repo: &Path, workspace: &Workspace) -> Vec<u8> {
    let out = Command::new("git")
        .current_dir(repo)
        .args([
            "diff",
            "--binary",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ])
        .arg(format!(
            "{}..refs/heads/{}",
            workspace.base_commit, workspace.branch
        ))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success());
    out.stdout
}

/// Applies `diff` in a fresh clone of `repo` at its first commit and returns the clone.
fn apply_in_clone(tmp: &TempDir, repo: &Path, diff: &[u8]) -> PathBuf {
    let clone = tmp.path().join("clone");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            repo.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    let file = tmp.path().join("run.patch");
    fs::write(&file, diff).unwrap();
    git(&clone, &["apply", "--index", file.to_str().unwrap()]);
    clone
}

#[test]
fn the_diff_of_one_commit_is_what_git_says_and_the_run_is_left_as_it_was() {
    let (tmp, repo, workspaces, workspace) = setup(None);
    write(&workspace, "a.txt", b"one\nTWO\nthree\n");
    write(&workspace, "new.txt", b"hello\n");
    commit(&workspaces, &workspace, "work");
    let tip = git(&repo, &["rev-parse", &workspace.branch]);

    let patch = workspaces.run_patch(&workspace, Some(&repo)).unwrap();
    assert!(!patch.cut);
    assert_eq!(patch.files_left_out, 0);
    assert_eq!(patch.diff, expected_diff(&repo, &workspace));
    let text = String::from_utf8_lossy(&patch.diff).to_string();
    assert!(
        text.contains("diff --git a/a.txt b/a.txt") && text.contains("+TWO"),
        "{text}"
    );
    assert!(text.contains("diff --git a/new.txt b/new.txt"), "{text}");

    // Read-only: the branch, the worktree and the repo's own folder are as they were.
    assert_eq!(git(&repo, &["rev-parse", &workspace.branch]), tip);
    assert_eq!(git(&workspace.path, &["status", "--porcelain"]), "");
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    let clone = apply_in_clone(&tmp, &repo, &patch.diff);
    assert_eq!(
        fs::read_to_string(clone.join("new.txt")).unwrap(),
        "hello\n"
    );
}

#[test]
fn several_commits_are_one_diff_from_the_base_to_the_branch() {
    let (tmp, repo, workspaces, workspace) = setup(None);
    write(&workspace, "a.txt", b"one\ntwo\nthree\n");
    commit(&workspaces, &workspace, "first change");
    fs::remove_file(workspace.path.join("b.txt")).unwrap();
    write(&workspace, "c.txt", b"see\n");
    commit(&workspaces, &workspace, "second change");
    write(&workspace, "a.txt", b"one\ntwo\nthree\nfour\n");
    commit(&workspaces, &workspace, "third change");

    let patch = workspaces.run_patch(&workspace, None).unwrap();
    assert_eq!(patch.diff, expected_diff(&repo, &workspace));
    let text = String::from_utf8_lossy(&patch.diff).to_string();
    assert_eq!(
        text.matches("diff --git ").count(),
        3,
        "a.txt once, b.txt deleted, c.txt added: {text}"
    );
    assert!(
        text.contains("deleted file mode") && text.contains("new file mode"),
        "{text}"
    );
    let clone = apply_in_clone(&tmp, &repo, &patch.diff);
    assert_eq!(
        fs::read_to_string(clone.join("a.txt")).unwrap(),
        "one\ntwo\nthree\nfour\n"
    );
    assert!(!clone.join("b.txt").exists());
    assert!(clone.join("c.txt").exists());
}

#[test]
fn a_binary_file_travels_as_a_binary_patch_and_applies_byte_for_byte() {
    let (tmp, repo, workspaces, workspace) = setup(None);
    let bytes: Vec<u8> = (0..=255u8).cycle().take(3000).collect();
    write(&workspace, "blob.bin", &bytes);
    commit(&workspaces, &workspace, "binary");

    let patch = workspaces.run_patch(&workspace, None).unwrap();
    let text = String::from_utf8_lossy(&patch.diff).to_string();
    assert!(text.contains("GIT binary patch"), "{text}");
    let clone = apply_in_clone(&tmp, &repo, &patch.diff);
    assert_eq!(fs::read(clone.join("blob.bin")).unwrap(), bytes);
}

#[test]
fn a_diff_over_the_cap_is_cut_between_files_and_says_how_many_were_left_out() {
    let (_tmp, repo, workspaces, workspace) = setup(Some(6_000));
    for name in ["f1.txt", "f2.txt", "f3.txt"] {
        write(
            &workspace,
            name,
            format!("{}\n", "x".repeat(4_000)).as_bytes(),
        );
    }
    commit(&workspaces, &workspace, "three big files");

    let patch = workspaces.run_patch(&workspace, None).unwrap();
    assert!(patch.cut);
    assert_eq!(patch.files_left_out, 2);
    let full = expected_diff(&repo, &workspace);
    assert!(full.len() > 6_000);
    assert!(patch.diff.len() <= 6_000, "{}", patch.diff.len());
    assert!(
        full.starts_with(&patch.diff),
        "what is kept is the start of the full diff"
    );
    let text = String::from_utf8_lossy(&patch.diff).to_string();
    assert_eq!(
        text.matches("diff --git ").count(),
        1,
        "whole files only: {text}"
    );
    assert!(
        text.contains("f1.txt") && !text.contains("f2.txt"),
        "{}",
        &text[..120]
    );
}

#[test]
fn a_diff_that_just_fits_is_not_cut() {
    let (_tmp, repo, workspaces, workspace) = setup(None);
    write(&workspace, "f1.txt", b"hello\n");
    commit(&workspaces, &workspace, "small");
    let size = expected_diff(&repo, &workspace).len();

    let exact = GitWorkspaces::new(workspace.path.parent().unwrap()).with_patch_cap(size);
    let patch = exact.run_patch(&workspace, None).unwrap();
    assert!(!patch.cut, "a diff of exactly the cap fits");
    assert_eq!(patch.diff.len(), size);

    let one_short = GitWorkspaces::new(workspace.path.parent().unwrap()).with_patch_cap(size - 1);
    let patch = one_short.run_patch(&workspace, None).unwrap();
    assert!(
        patch.cut && patch.diff.is_empty(),
        "one byte over cuts the only file away"
    );
    assert_eq!(patch.files_left_out, 1);
}

#[test]
fn a_first_file_bigger_than_the_cap_leaves_nothing_and_counts_every_file() {
    let (_tmp, _repo, workspaces, workspace) = setup(Some(1_000));
    write(
        &workspace,
        "huge.txt",
        format!("{}\n", "y".repeat(5_000)).as_bytes(),
    );
    write(&workspace, "other.txt", b"small\n");
    commit(&workspaces, &workspace, "big first");

    let patch = workspaces.run_patch(&workspace, None).unwrap();
    assert!(patch.cut);
    assert!(patch.diff.is_empty());
    assert_eq!(patch.files_left_out, 2);
}

#[test]
fn after_the_workspace_is_gone_the_branch_in_the_repository_gives_the_same_diff() {
    let (_tmp, repo, workspaces, workspace) = setup(None);
    write(&workspace, "a.txt", b"changed\n");
    commit(&workspaces, &workspace, "work");
    let before = workspaces.run_patch(&workspace, Some(&repo)).unwrap();

    workspaces.release(&workspace, false).unwrap();
    assert!(!workspace.path.exists());
    let after = workspaces.run_patch(&workspace, Some(&repo)).unwrap();
    assert_eq!(after, before);
    assert!(!after.diff.is_empty());

    let fault = workspaces.run_patch(&workspace, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid, "{fault}");
}

#[test]
fn a_run_with_no_commits_gives_an_empty_diff() {
    let (_tmp, repo, workspaces, workspace) = setup(None);
    let patch = workspaces.run_patch(&workspace, Some(&repo)).unwrap();
    assert_eq!(
        patch,
        RunPatch {
            diff: Vec::new(),
            cut: false,
            files_left_out: 0
        }
    );
    // Uncommitted work is not part of the change: only commits count.
    write(&workspace, "a.txt", b"not recorded\n");
    assert!(
        workspaces
            .run_patch(&workspace, Some(&repo))
            .unwrap()
            .diff
            .is_empty()
    );
}

#[test]
fn a_workspace_with_no_repository_gives_an_empty_diff_and_asks_git_nothing() {
    let tmp = TempDir::new().unwrap();
    let workspaces = GitWorkspaces::new(tmp.path().join("wt"));
    let spec = MissionSpec {
        title: "t".into(),
        repo: None,
        base: None,
        allow_unchecked: true,
        phases: Vec::new(),
    };
    let workspace = workspaces
        .prepare(&RunId::new(1_700_000_000_000, 2), &spec)
        .unwrap();
    let patch = workspaces.run_patch(&workspace, None).unwrap();
    assert!(patch.diff.is_empty() && !patch.cut);
}

#[test]
fn a_diff_asks_for_a_commit_never_an_option() {
    let (_tmp, repo, workspaces, mut workspace) = setup(None);
    workspace.base_commit = "--output=/tmp/should-not-exist".into();
    let fault = workspaces.run_patch(&workspace, Some(&repo)).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid, "{fault}");
}
