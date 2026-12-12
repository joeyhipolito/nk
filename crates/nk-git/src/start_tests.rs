//! Where a run starts and where its work lands, on real repositories in temporary folders.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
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

/// Adds a commit that writes `file`, and returns its id.
fn commit(dir: &Path, file: &str, text: &str) -> String {
    fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

fn spec(repo: &Path, base: Option<&str>) -> MissionSpec {
    MissionSpec {
        title: "t".into(),
        repo: Some(repo.to_path_buf()),
        base: base.map(str::to_string),
        allow_unchecked: true,
        phases: Vec::new(),
    }
}

fn run_id(n: u32) -> RunId {
    RunId::new(1_700_000_000_000, n)
}

/// A repo on `lead/trunk` with one commit, pushed to a bare `origin`, and a second clone of
/// that remote (`other`) that stands for a teammate.
struct Scene {
    _tmp: TempDir,
    repo: PathBuf,
    other: PathBuf,
    ws: GitWorkspaces,
}

fn scene() -> Scene {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "lead/trunk"]);
    commit(&repo, "a.txt", "one\n");
    let bare = tmp.path().join("remote.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "lead/trunk"]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "lead/trunk"]);
    git(tmp.path(), &["clone", "-q", bare.to_str().unwrap(), "other"]);
    let other = tmp.path().join("other");
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    Scene {
        _tmp: tmp,
        repo,
        other,
        ws,
    }
}

impl Scene {
    /// A teammate pushes a commit.
    fn push_from_other(&self, file: &str) -> String {
        let id = commit(&self.other, file, "from the remote\n");
        git(&self.other, &["push", "-q", "origin", "lead/trunk"]);
        id
    }
}

#[test]
fn the_branch_here_is_the_start_when_it_is_ahead_of_the_remote() {
    let s = scene();
    let ahead = commit(&s.repo, "local.txt", "not pushed\n");
    let w = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("lead/trunk")))
        .unwrap();
    assert_eq!(w.base_commit, ahead);
    let place = s.ws.place(&w, &spec(&s.repo, Some("lead/trunk"))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("lead/trunk"));
    assert!(s.ws.warnings().is_empty(), "{:?}", s.ws.warnings());
}

#[test]
fn the_remotes_copy_is_the_start_when_the_branch_here_is_behind() {
    let s = scene();
    let remote_tip = s.push_from_other("theirs.txt");
    let w = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("lead/trunk")))
        .unwrap();
    assert_eq!(w.base_commit, remote_tip);
    assert!(w.path.join("theirs.txt").exists());
    let place = s.ws.place(&w, &spec(&s.repo, Some("lead/trunk"))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("origin/lead/trunk"));
    // The branch here was not moved.
    assert_ne!(git(&s.repo, &["rev-parse", "lead/trunk"]), remote_tip);
    assert!(s.ws.warnings().is_empty());
}

#[test]
fn the_branch_here_is_the_start_when_both_are_at_the_same_commit() {
    let s = scene();
    let here = git(&s.repo, &["rev-parse", "lead/trunk"]);
    let w = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("lead/trunk")))
        .unwrap();
    assert_eq!(w.base_commit, here);
    let place = s.ws.place(&w, &spec(&s.repo, Some("lead/trunk"))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("lead/trunk"));
}

#[test]
fn branches_that_went_separate_ways_start_from_the_one_here_and_say_so_with_both_counts() {
    let s = scene();
    commit(&s.repo, "here1.txt", "1\n");
    let here = commit(&s.repo, "here2.txt", "2\n");
    s.push_from_other("there1.txt");
    s.push_from_other("there2.txt");
    s.push_from_other("there3.txt");

    let w = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("lead/trunk")))
        .unwrap();

    assert_eq!(w.base_commit, here);
    let warnings = s.ws.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].ends_with(
            "lead/trunk here and on origin have gone separate ways: 2 commits only here, 3 only there. Starting from the one here."
        ),
        "{warnings:?}"
    );
    let place = s.ws.place(&w, &spec(&s.repo, Some("lead/trunk"))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("lead/trunk"));
}

#[test]
fn one_commit_only_here_is_said_in_the_singular() {
    let s = scene();
    commit(&s.repo, "here.txt", "1\n");
    s.push_from_other("there.txt");
    git(&s.repo, &["fetch", "-q", "origin"]);
    let point = start_point(&s.repo, Some("lead/trunk")).unwrap();
    assert_eq!(
        point.warning.as_deref(),
        Some(
            "lead/trunk here and on origin have gone separate ways: 1 commit only here, 1 only there. Starting from the one here."
        )
    );
}

#[test]
fn a_branch_that_exists_only_on_the_remote_starts_from_the_remotes_copy() {
    let s = scene();
    git(&s.other, &["checkout", "-q", "-b", "feature"]);
    let theirs = commit(&s.other, "feature.txt", "f\n");
    git(&s.other, &["push", "-q", "origin", "feature"]);

    let w = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("feature")))
        .unwrap();

    assert_eq!(w.base_commit, theirs);
    let place = s.ws.place(&w, &spec(&s.repo, Some("feature"))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("origin/feature"));
    assert_eq!(place.target.as_deref(), Some("feature"));
    assert_eq!(place.target_commit, None, "there is no branch here to have a commit");
}

#[test]
fn a_branch_that_exists_only_here_starts_from_it() {
    let s = scene();
    git(&s.repo, &["checkout", "-q", "-b", "scratch"]);
    let mine = commit(&s.repo, "scratch.txt", "s\n");
    git(&s.repo, &["checkout", "-q", "lead/trunk"]);
    let w = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("scratch")))
        .unwrap();
    assert_eq!(w.base_commit, mine);
    let place = s.ws.place(&w, &spec(&s.repo, Some("scratch"))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("scratch"));
    assert_eq!(place.target.as_deref(), Some("scratch"));
    assert_eq!(place.target_commit.as_deref(), Some(mine.as_str()));
}

#[test]
fn with_no_base_the_remotes_default_branch_is_chosen_by_the_same_rule() {
    let s = scene();
    // The commit that is only here.
    let ahead = commit(&s.repo, "local.txt", "x\n");
    let spec_none = spec(&s.repo, None);
    let w1 = s.ws.prepare(&run_id(1), &spec_none).unwrap();
    assert_eq!(w1.base_commit, ahead);
    assert_eq!(
        s.ws.place(&w1, &spec_none).unwrap().base_ref.as_deref(),
        Some("lead/trunk")
    );
    // Push it, then the teammate pushes more: the branch here is behind.
    git(&s.repo, &["push", "-q", "origin", "lead/trunk"]);
    git(&s.other, &["pull", "-q", "origin", "lead/trunk"]);
    let theirs = s.push_from_other("theirs.txt");
    let w2 = s.ws.prepare(&run_id(2), &spec_none).unwrap();
    assert_eq!(w2.base_commit, theirs);
    let place = s.ws.place(&w2, &spec_none).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("origin/lead/trunk"));
    assert_eq!(place.target.as_deref(), Some("lead/trunk"));
    assert_eq!(
        place.target_commit.as_deref(),
        Some(ahead.as_str()),
        "the target's commit is the branch here, which is behind"
    );
}

#[test]
fn a_repository_with_no_remote_starts_from_head_and_lands_on_the_branch_it_is_on() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let head = commit(&repo, "a.txt", "one\n");
    git(&repo, &["checkout", "-q", "-b", "work"]);
    let work = commit(&repo, "b.txt", "two\n");
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));

    let w = ws.prepare(&run_id(1), &spec(&repo, None)).unwrap();

    assert_eq!(w.base_commit, work);
    assert_ne!(work, head);
    let place = ws.place(&w, &spec(&repo, None)).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("work"));
    assert_eq!(place.target.as_deref(), Some("work"));
    assert_eq!(place.target_commit.as_deref(), Some(work.as_str()));
}

#[test]
fn a_detached_head_with_no_remote_names_no_base_and_no_target() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let head = commit(&repo, "a.txt", "one\n");
    git(&repo, &["checkout", "-q", "--detach"]);
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let w = ws.prepare(&run_id(1), &spec(&repo, None)).unwrap();
    assert_eq!(w.base_commit, head);
    assert_eq!(
        ws.place(&w, &spec(&repo, None)).unwrap(),
        WorkspacePlace::default()
    );
}

#[test]
fn a_tag_or_a_commit_id_is_taken_as_it_is_and_the_target_is_the_default_branch() {
    let s = scene();
    let tagged = git(&s.repo, &["rev-parse", "HEAD"]);
    git(&s.repo, &["tag", "v1"]);
    let later = commit(&s.repo, "later.txt", "later\n");
    git(&s.repo, &["push", "-q", "origin", "lead/trunk"]);

    let from_tag = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("v1")))
        .unwrap();
    let from_id = s
        .ws
        .prepare(&run_id(2), &spec(&s.repo, Some(&tagged)))
        .unwrap();

    assert_eq!(from_tag.base_commit, tagged);
    assert_eq!(from_id.base_commit, tagged);
    let place = s.ws.place(&from_tag, &spec(&s.repo, Some("v1"))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("v1"));
    assert_eq!(place.target.as_deref(), Some("lead/trunk"));
    assert_eq!(place.target_commit.as_deref(), Some(later.as_str()));
    let place = s.ws.place(&from_id, &spec(&s.repo, Some(&tagged))).unwrap();
    assert_eq!(place.base_ref.as_deref(), Some(tagged.as_str()));
}

#[test]
fn a_remote_tracking_name_as_base_is_taken_as_it_is_and_lands_on_the_branch_it_names() {
    let s = scene();
    let w = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("origin/lead/trunk")))
        .unwrap();
    assert_eq!(
        w.base_commit,
        git(&s.repo, &["rev-parse", "refs/remotes/origin/lead/trunk"])
    );
    let place = s
        .ws
        .place(&w, &spec(&s.repo, Some("origin/lead/trunk")))
        .unwrap();
    assert_eq!(place.base_ref.as_deref(), Some("origin/lead/trunk"));
    assert_eq!(place.target.as_deref(), Some("lead/trunk"));
}

#[test]
fn the_target_commit_is_the_branch_as_it_stood_when_the_run_started() {
    let s = scene();
    let at_start = git(&s.repo, &["rev-parse", "lead/trunk"]);
    let sp = spec(&s.repo, Some("lead/trunk"));
    let w = s.ws.prepare(&run_id(1), &sp).unwrap();
    // The branch moves on after the workspace was made.
    commit(&s.repo, "later.txt", "later\n");
    let place = s.ws.place(&w, &sp).unwrap();
    assert_eq!(place.target.as_deref(), Some("lead/trunk"));
    assert_eq!(place.target_commit.as_deref(), Some(at_start.as_str()));
}

#[test]
fn a_workspace_with_no_repository_and_one_this_value_did_not_make_know_no_place() {
    let s = scene();
    let none = MissionSpec {
        title: "t".into(),
        repo: None,
        base: None,
        allow_unchecked: true,
        phases: Vec::new(),
    };
    let folder = s.ws.prepare(&run_id(1), &none).unwrap();
    assert_eq!(s.ws.place(&folder, &none).unwrap(), WorkspacePlace::default());

    let stranger = Workspace {
        path: PathBuf::from("/nowhere"),
        branch: "nk/someone-else".into(),
        base_commit: "abc".into(),
    };
    assert_eq!(
        s.ws.place(&stranger, &spec(&s.repo, None)).unwrap(),
        WorkspacePlace::default()
    );
}

// ------------------------------------------------------------------- start_point

/// Every ref, the worktrees and the status: what `start_point` must leave alone.
fn fingerprint(repo: &Path) -> (String, String, String) {
    (
        git(repo, &["for-each-ref"]),
        git(repo, &["worktree", "list", "--porcelain"]),
        git(repo, &["status", "--porcelain"]),
    )
}

#[test]
fn start_point_reports_what_prepare_would_choose_and_creates_nothing() {
    let s = scene();
    let ahead = commit(&s.repo, "local.txt", "x\n");
    let before = fingerprint(&s.repo);

    let point = start_point(&s.repo, Some("lead/trunk")).unwrap();

    assert_eq!(
        point,
        StartPoint {
            commit: ahead.clone(),
            base_ref: Some("lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some(ahead.clone()),
            warning: None,
        }
    );
    assert_eq!(fingerprint(&s.repo), before, "nothing was created or changed");
    assert!(
        !s.ws.warnings().iter().any(|_| true),
        "no workspace was made, so no folder for it exists"
    );
    // And a real prepare agrees.
    let w = s
        .ws
        .prepare(&run_id(1), &spec(&s.repo, Some("lead/trunk")))
        .unwrap();
    assert_eq!(w.base_commit, point.commit);
}

#[test]
fn start_point_does_not_fetch_so_it_knows_only_what_this_computer_knows() {
    let s = scene();
    let here = git(&s.repo, &["rev-parse", "lead/trunk"]);
    s.push_from_other("theirs.txt");
    let known_before = git(&s.repo, &["rev-parse", "refs/remotes/origin/lead/trunk"]);

    let point = start_point(&s.repo, None).unwrap();

    assert_eq!(point.commit, here, "the push on the remote is not known yet");
    assert_eq!(
        git(&s.repo, &["rev-parse", "refs/remotes/origin/lead/trunk"]),
        known_before,
        "the remote-tracking branch was not moved"
    );
}

#[test]
fn start_point_sees_the_remotes_copy_once_this_computer_has_fetched_it() {
    let s = scene();
    let theirs = s.push_from_other("theirs.txt");
    git(&s.repo, &["fetch", "-q", "origin"]);
    let point = start_point(&s.repo, None).unwrap();
    assert_eq!(point.commit, theirs);
    assert_eq!(point.base_ref.as_deref(), Some("origin/lead/trunk"));
    assert_eq!(point.warning, None);
}

#[test]
fn start_point_carries_the_warning_for_branches_that_went_separate_ways() {
    let s = scene();
    commit(&s.repo, "here.txt", "1\n");
    s.push_from_other("there.txt");
    git(&s.repo, &["fetch", "-q", "origin"]);
    let point = start_point(&s.repo, None).unwrap();
    let warning = point.warning.unwrap();
    assert!(warning.contains("1 commit only here, 1 only there"), "{warning}");
    assert_eq!(point.base_ref.as_deref(), Some("lead/trunk"));
}

#[test]
fn start_point_refuses_what_prepare_refuses() {
    let s = scene();
    assert_eq!(
        start_point(&s.repo, Some("nope")).unwrap_err().kind,
        nk_core::FaultKind::Invalid
    );
    assert_eq!(
        start_point(&s.repo, Some("--all")).unwrap_err().kind,
        nk_core::FaultKind::Invalid
    );
    let tmp = TempDir::new().unwrap();
    assert_eq!(
        start_point(tmp.path(), None).unwrap_err().kind,
        nk_core::FaultKind::Invalid
    );
}
