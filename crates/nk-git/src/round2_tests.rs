//! `nk-context` round 2 (items 2 to 5): the right remote fetched, a remote whose default branch
//! changed, a shallow history, and `start_point` and `prepare` agreeing on what a repository is.
//! Real repositories in temporary folders.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::*;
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
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Adds a commit that writes `file`, and returns its id.
fn commit(dir: &Path, file: &str, text: &str) -> String {
    fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

fn spec(repo: &Path, base: Option<&str>) -> MissionSpec {
    MissionSpec { title: "t".into(), repo: Some(repo.to_path_buf()), base: base.map(str::to_string), allow_unchecked: true, phases: Vec::new() }
}

fn run_id(n: u32) -> RunId {
    RunId::new(1_700_000_000_000, n)
}

/// A repository on `lead/trunk` with one commit, pushed to a bare `origin`.
struct Scene {
    tmp: TempDir,
    repo: PathBuf,
    origin: PathBuf,
    ws: GitWorkspaces,
}

fn scene() -> Scene {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "lead/trunk"]);
    commit(&repo, "a.txt", "one\n");
    let origin = tmp.path().join("origin.git");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q", "--bare", "-b", "lead/trunk"]);
    git(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "lead/trunk"]);
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    Scene { tmp, repo, origin, ws }
}

impl Scene {
    /// A second remote, `upstream`, holding the same `lead/trunk`.
    fn add_upstream(&self) -> PathBuf {
        let bare = self.tmp.path().join("upstream.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "lead/trunk"]);
        git(&self.repo, &["remote", "add", "upstream", bare.to_str().unwrap()]);
        git(&self.repo, &["push", "-q", "upstream", "lead/trunk"]);
        bare
    }

    /// A teammate's clone of `bare`, on `branch` (made from what the clone starts on if it is new).
    fn clone_of(&self, bare: &Path, name: &str, branch: &str) -> PathBuf {
        git(self.tmp.path(), &["clone", "-q", bare.to_str().unwrap(), name]);
        let dir = self.tmp.path().join(name);
        if git(&dir, &["branch", "--list", branch]).is_empty() {
            git(&dir, &["checkout", "-q", "-b", branch]);
        } else {
            git(&dir, &["checkout", "-q", branch]);
        }
        dir
    }
}

// ----------------------------------------------------------------------------- item 2

/// The scene of finding 1: `feature` exists on `origin` and on `upstream`, the branch here tracks
/// `upstream/feature`, and `upstream` moves on while `origin` does not. Returns the commit the
/// branch here is at and the commit `upstream` is at now.
fn feature_on_two_remotes(s: &Scene) -> (String, String) {
    let upstream = s.add_upstream();
    git(&s.repo, &["branch", "feature", "lead/trunk"]);
    git(&s.repo, &["push", "-q", "origin", "feature"]);
    git(&s.repo, &["push", "-q", "-u", "upstream", "feature"]);
    assert_eq!(git(&s.repo, &["config", "branch.feature.remote"]), "upstream");
    git(&s.repo, &["fetch", "-q", "--all"]);
    let old = git(&s.repo, &["rev-parse", "feature"]);
    // A teammate pushes to `upstream` (the clone's own `origin`).
    let teammate = s.clone_of(&upstream, "teammate", "feature");
    let new = commit(&teammate, "newer.txt", "only on upstream\n");
    git(&teammate, &["push", "-q", "origin", "HEAD:feature"]);
    (old, new)
}

#[test]
fn a_branch_that_tracks_a_second_remote_starts_from_that_remotes_newer_copy() {
    let s = scene();
    let (old, new) = feature_on_two_remotes(&s);
    assert_ne!(old, new);
    let w = s.ws.prepare(&run_id(1), &spec(&s.repo, Some("feature"))).unwrap();
    assert_eq!(w.base_commit, new, "the run must start from what upstream has now, not from the older copy here or on origin");
    let place = s.ws.place(&w, &spec(&s.repo, Some("feature"))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("upstream/feature"));
    assert!(s.ws.warnings().is_empty(), "{:?}", s.ws.warnings());
}

#[test]
fn a_base_written_remote_slash_branch_is_fetched_from_that_remote() {
    let s = scene();
    let (old, new) = feature_on_two_remotes(&s);
    // No branch called `feature` here: only the remote-tracking copy, which is the old one.
    git(&s.repo, &["checkout", "-q", "--detach"]);
    git(&s.repo, &["branch", "-q", "-D", "feature"]);
    assert_eq!(git(&s.repo, &["rev-parse", "upstream/feature"]), old);
    let w = s.ws.prepare(&run_id(1), &spec(&s.repo, Some("upstream/feature"))).unwrap();
    assert_eq!(w.base_commit, new, "upstream must be fetched before its branch is read");
    let place = s.ws.place(&w, &spec(&s.repo, Some("upstream/feature"))).unwrap();
    assert_eq!(place.target.as_deref(), Some("feature"));
}

#[test]
fn a_branch_that_tracks_nothing_is_compared_with_the_picked_remote_as_before() {
    let s = scene();
    let _upstream = s.add_upstream();
    let teammate = s.clone_of(&s.origin, "teammate", "lead/trunk");
    let theirs = commit(&teammate, "theirs.txt", "x\n");
    git(&teammate, &["push", "-q", "origin", "lead/trunk"]);
    let w = s.ws.prepare(&run_id(1), &spec(&s.repo, Some("lead/trunk"))).unwrap();
    assert_eq!(w.base_commit, theirs);
    assert_eq!(s.ws.place(&w, &spec(&s.repo, Some("lead/trunk"))).unwrap().base_ref.as_deref(), Some("origin/lead/trunk"));
}

// ----------------------------------------------------------------------------- item 3

#[test]
fn a_remote_whose_default_branch_changed_is_asked_again_after_a_fetch() {
    let s = scene();
    git(&s.repo, &["remote", "set-head", "origin", "lead/trunk"]);
    assert_eq!(git(&s.repo, &["symbolic-ref", "refs/remotes/origin/HEAD"]), "refs/remotes/origin/lead/trunk");
    // The remote moves its default branch to a new one.
    let teammate = s.clone_of(&s.origin, "teammate", "trunk2");
    let new_tip = commit(&teammate, "t2.txt", "new default\n");
    git(&teammate, &["push", "-q", "origin", "trunk2"]);
    git(&s.origin, &["symbolic-ref", "HEAD", "refs/heads/trunk2"]);

    let w = s.ws.prepare(&run_id(1), &spec(&s.repo, None)).unwrap();
    assert_eq!(w.base_commit, new_tip, "a run with no base starts from the remote's default as it is now");
    let place = s.ws.place(&w, &spec(&s.repo, None)).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("origin/trunk2"));
    assert_eq!(place.target.as_deref(), Some("trunk2"));
}

#[test]
fn a_default_that_did_not_change_is_still_the_default() {
    let s = scene();
    git(&s.repo, &["remote", "set-head", "origin", "lead/trunk"]);
    let w = s.ws.prepare(&run_id(1), &spec(&s.repo, None)).unwrap();
    let place = s.ws.place(&w, &spec(&s.repo, None)).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("lead/trunk"));
    assert_eq!(place.target.as_deref(), Some("lead/trunk"));
}

// ----------------------------------------------------------------------------- item 4

/// A shallow repository in which the branch here is at the second commit of the remote's history and
/// the remote's copy is at the third. Each is a shallow root, so the history between them cannot be
/// seen, and a count of commits would call them separate ways although the one here is just behind.
fn shallow_scene(s: &Scene) -> (PathBuf, String, String) {
    git(&s.origin, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let teammate = s.clone_of(&s.origin, "teammate", "lead/trunk");
    let second = commit(&teammate, "two.txt", "2\n");
    let third = commit(&teammate, "three.txt", "3\n");
    git(&teammate, &["push", "-q", "origin", "lead/trunk"]);
    let shallow = s.tmp.path().join("shallow");
    fs::create_dir_all(&shallow).unwrap();
    git(&shallow, &["init", "-q", "-b", "scratch"]);
    git(&shallow, &["remote", "add", "origin", s.origin.to_str().unwrap()]);
    git(&shallow, &["fetch", "-q", "--depth", "1", "origin", &format!("+{second}:refs/heads/lead/trunk")]);
    git(&shallow, &["fetch", "-q", "--depth", "1", "origin", "+refs/heads/lead/trunk:refs/remotes/origin/lead/trunk"]);
    assert_eq!(git(&shallow, &["rev-parse", "--is-shallow-repository"]), "true");
    assert_eq!(git(&shallow, &["rev-parse", "lead/trunk"]), second);
    assert_eq!(git(&shallow, &["rev-parse", "origin/lead/trunk"]), third);
    (shallow, second, third)
}

#[test]
fn a_shallow_history_is_not_guessed_the_one_here_is_taken_and_the_warning_says_why() {
    let s = scene();
    let (shallow, second, _third) = shallow_scene(&s);
    let point = start_point(&shallow, Some("lead/trunk")).unwrap();
    assert_eq!(point.commit, second, "the one here");
    assert_eq!(point.base_ref.as_deref(), Some("lead/trunk"));
    let warning = point.warning.expect("a warning");
    assert!(warning.contains("history is too short to compare"), "{warning}");
    assert!(!warning.contains("separate ways"), "it is not known that they went separate ways: {warning}");
    assert!(warning.contains("lead/trunk") && warning.contains("origin"), "{warning}");
}

#[test]
fn prepare_in_a_shallow_repository_starts_from_the_one_here_and_warns() {
    let s = scene();
    let (shallow, second, _third) = shallow_scene(&s);
    let w = s.ws.prepare(&run_id(1), &spec(&shallow, Some("lead/trunk"))).unwrap();
    assert_eq!(w.base_commit, second);
    let warnings = s.ws.warnings();
    assert!(warnings.iter().any(|m| m.contains("history is too short to compare")), "{warnings:?}");
}

#[test]
fn a_full_history_that_really_diverged_is_still_called_separate_ways() {
    let s = scene();
    let teammate = s.clone_of(&s.origin, "teammate", "lead/trunk");
    commit(&teammate, "there.txt", "t\n");
    git(&teammate, &["push", "-q", "origin", "lead/trunk"]);
    commit(&s.repo, "here.txt", "h\n");
    git(&s.repo, &["fetch", "-q", "origin"]);
    let warning = start_point(&s.repo, Some("lead/trunk")).unwrap().warning.expect("a warning");
    assert!(warning.contains("separate ways") && !warning.contains("too short"), "{warning}");
}

// ----------------------------------------------------------------------------- item 5

#[test]
fn start_point_and_prepare_refuse_a_folder_that_is_not_the_top_of_its_work_tree_in_the_same_words() {
    let s = scene();
    let inside = s.repo.join("sub");
    fs::create_dir_all(&inside).unwrap();
    let from_start = start_point(&inside, None).unwrap_err();
    let from_prepare = s.ws.prepare(&run_id(1), &spec(&inside, None)).unwrap_err();
    assert_eq!(from_start.kind, nk_core::FaultKind::Invalid);
    assert_eq!(from_start.message, from_prepare.message);
    assert!(from_start.message.contains("is inside the repository at") && from_start.message.contains("point repo at its root"), "{}", from_start.message);
    // The top of the work tree is fine for both.
    assert!(start_point(&s.repo, None).is_ok());
}
