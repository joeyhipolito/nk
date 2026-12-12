//! `nk-context` round 3, items 6 and 11, on real repositories in temporary folders: a remote
//! whose name has a slash lands the work in the branch after its whole name, and the question
//! "which branch is your default" is asked under a time limit.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;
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
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository on `main` with one commit.
fn repo_with_a_commit(tmp: &TempDir) -> PathBuf {
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    repo
}

#[test]
fn a_remote_whose_name_has_a_slash_lands_the_work_in_the_branch_after_its_whole_name() {
    let tmp = TempDir::new().unwrap();
    let repo = repo_with_a_commit(&tmp);
    let bare = tmp.path().join("remote.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    git(&repo, &["remote", "add", "corp/upstream", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "corp/upstream", "main:feature"]);
    git(&repo, &["fetch", "-q", "corp/upstream"]);
    // The other reading of the name (`upstream`'s `feature`) must not be where the work lands,
    // even when a branch of that name exists here.
    git(&repo, &["branch", "upstream/feature"]);

    let point = start_point(&repo, Some("corp/upstream/feature")).unwrap();

    assert_eq!(point.target.as_deref(), Some("feature"), "not `upstream/feature`: {point:?}");
    assert_eq!(point.base_ref.as_deref(), Some("corp/upstream/feature"));
}

#[test]
fn a_remote_with_no_slash_still_lands_the_work_in_the_branch_after_its_name() {
    let tmp = TempDir::new().unwrap();
    let repo = repo_with_a_commit(&tmp);
    let bare = tmp.path().join("remote.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "main:lead/trunk"]);
    git(&repo, &["fetch", "-q", "origin"]);

    let point = start_point(&repo, Some("origin/lead/trunk")).unwrap();

    assert_eq!(point.target.as_deref(), Some("lead/trunk"), "{point:?}");
}

#[test]
fn asking_a_remote_for_its_default_gives_up_at_the_limit() {
    let tmp = TempDir::new().unwrap();
    let repo = repo_with_a_commit(&tmp);
    // A remote that never answers: ssh is a command that sleeps (the `#` keeps the arguments git
    // adds from reaching it).
    git(&repo, &["remote", "add", "origin", "ssh://example.invalid/never.git"]);
    git(&repo, &["config", "core.sshCommand", "sleep 30 #"]);

    let started = Instant::now();
    let result = refresh_default(&repo, "origin", Duration::from_millis(300));

    assert!(result.is_ok(), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(10), "it waited {:?} for a remote that never answers", started.elapsed());
}
