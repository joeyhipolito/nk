//! Tests build throwaway repositories in temporary folders and run real git there.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::FaultKind;
use std::fs;
use std::sync::Arc;
use tempfile::TempDir;

// ------------------------------------------------------------------- test helpers

/// Runs git in `dir` with a fixed identity and no user or system config. Panics on failure.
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

fn write(dir: &Path, name: &str, text: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// A repo on branch `main` with one commit holding `a.txt` ("one\ntwo\n") and `b.txt`.
fn make_repo(parent: &Path, name: &str) -> PathBuf {
    let repo = parent.join(name);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    write(&repo, "a.txt", "one\ntwo\n");
    write(&repo, "b.txt", "bee\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    repo
}

/// A bare remote with `repo`'s main pushed to it, registered as `origin`.
fn add_remote(parent: &Path, repo: &Path) -> PathBuf {
    let bare = parent.join("remote.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    git(repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(repo, &["push", "-q", "origin", "main"]);
    bare
}

fn spec(repo: Option<&Path>, base: Option<&str>) -> MissionSpec {
    MissionSpec {
        title: "t".into(),
        repo: repo.map(Path::to_path_buf),
        base: base.map(str::to_string),
        allow_unchecked: true,
        phases: Vec::new(),
    }
}

fn run_id(n: u32) -> RunId {
    RunId::new(1_700_000_000_000, n)
}

fn fixture() -> (TempDir, PathBuf, GitWorkspaces) {
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path(), "repo");
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    (tmp, repo, ws)
}

// ------------------------------------------------------------------------ prepare

#[test]
fn prepare_without_a_remote_branches_from_the_current_commit_and_leaves_the_repo_alone() {
    let (_tmp, repo, ws) = fixture();
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();

    assert_eq!(w.branch, format!("nk/{}", run_id(1)));
    assert_eq!(w.base_commit, head);
    assert_eq!(
        w.path.file_name().unwrap().to_str().unwrap(),
        run_id(1).as_str()
    );
    assert_eq!(
        fs::read_to_string(w.path.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(
        git(&w.path, &["rev-parse", "--abbrev-ref", "HEAD"]),
        w.branch
    );
    // The repo's own folder: same branch, still clean, no stray files.
    assert_eq!(git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    assert!(ws.warnings().is_empty());
}

#[test]
fn prepare_ignores_the_checked_out_branch_when_a_base_is_named() {
    let (_tmp, repo, ws) = fixture();
    let first = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    write(&repo, "feature.txt", "f\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "feature work"]);
    let feature = git(&repo, &["rev-parse", "HEAD"]);

    let from_main = ws
        .prepare(&run_id(1), &spec(Some(&repo), Some("main")))
        .unwrap();
    let from_feature = ws
        .prepare(&run_id(2), &spec(Some(&repo), Some("feature")))
        .unwrap();
    let from_sha = ws
        .prepare(&run_id(3), &spec(Some(&repo), Some(&first)))
        .unwrap();

    assert_eq!(from_main.base_commit, first);
    assert!(!from_main.path.join("feature.txt").exists());
    assert_eq!(from_feature.base_commit, feature);
    assert!(from_feature.path.join("feature.txt").exists());
    assert_eq!(from_sha.base_commit, first);
    // The repo is still on `feature`.
    assert_eq!(
        git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "feature"
    );
}

#[test]
fn prepare_rejects_a_base_that_does_not_exist_or_looks_like_an_option() {
    let (_tmp, repo, ws) = fixture();
    let missing = ws
        .prepare(&run_id(1), &spec(Some(&repo), Some("nope")))
        .unwrap_err();
    assert_eq!(missing.kind, FaultKind::Invalid, "{missing}");
    let option = ws
        .prepare(&run_id(2), &spec(Some(&repo), Some("--all")))
        .unwrap_err();
    assert_eq!(option.kind, FaultKind::Invalid, "{option}");
}

#[test]
fn prepare_fetches_and_starts_from_the_remote_default_branch_not_a_stale_local_one() {
    let (tmp, repo, ws) = fixture();
    let bare = add_remote(tmp.path(), &repo);
    // Someone else pushes a newer commit to the remote; the local main stays behind.
    let other = tmp.path().join("other");
    git(
        tmp.path(),
        &["clone", "-q", bare.to_str().unwrap(), "other"],
    );
    write(&other, "new.txt", "from remote\n");
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-q", "-m", "remote work"]);
    git(&other, &["push", "-q", "origin", "main"]);
    let remote_tip = git(&other, &["rev-parse", "HEAD"]);
    assert_ne!(git(&repo, &["rev-parse", "HEAD"]), remote_tip);

    let default = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    let named = ws
        .prepare(&run_id(2), &spec(Some(&repo), Some("main")))
        .unwrap();

    assert_eq!(default.base_commit, remote_tip);
    assert_eq!(named.base_commit, remote_tip);
    assert_eq!(
        fs::read_to_string(default.path.join("new.txt")).unwrap(),
        "from remote\n"
    );
    assert!(ws.warnings().is_empty(), "{:?}", ws.warnings());
    // The local main branch was not moved.
    assert_ne!(git(&repo, &["rev-parse", "main"]), remote_tip);
}

#[test]
fn prepare_carries_on_with_a_warning_when_the_fetch_fails() {
    let (tmp, repo, ws) = fixture();
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let gone = tmp.path().join("no-such-remote.git");
    git(&repo, &["remote", "add", "origin", gone.to_str().unwrap()]);

    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();

    assert_eq!(w.base_commit, head, "falls back to the current branch");
    let warnings = ws.warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("fetch from origin failed")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().all(|w| w.starts_with(run_id(1).as_str())),
        "{warnings:?}"
    );
}

#[test]
fn prepare_uses_stale_remote_refs_when_offline() {
    let (tmp, repo, ws) = fixture();
    let bare = add_remote(tmp.path(), &repo);
    git(&repo, &["fetch", "-q", "origin"]);
    let known = git(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    // The remote goes away after the repo had already seen it.
    fs::rename(&bare, tmp.path().join("moved.git")).unwrap();

    let w = ws
        .prepare(&run_id(1), &spec(Some(&repo), Some("main")))
        .unwrap();

    assert_eq!(w.base_commit, known);
    assert_eq!(ws.warnings().len(), 1, "{:?}", ws.warnings());
}

#[test]
fn prepare_refuses_a_path_that_is_not_a_repository() {
    let (tmp, _repo, ws) = fixture();
    let plain = tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    let err = ws
        .prepare(&run_id(1), &spec(Some(&plain), None))
        .unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid);
    assert!(err.message.contains("not a git repository"), "{err}");

    let missing = ws
        .prepare(&run_id(2), &spec(Some(&tmp.path().join("nope")), None))
        .unwrap_err();
    assert_eq!(missing.kind, FaultKind::Invalid, "{missing}");
}

#[test]
fn prepare_refuses_a_folder_inside_a_repository() {
    let (_tmp, repo, ws) = fixture();
    write(&repo, "sub/file.txt", "x\n");
    let err = ws
        .prepare(&run_id(1), &spec(Some(&repo.join("sub")), None))
        .unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid);
    assert!(
        err.message.contains("repository root") || err.message.contains("root"),
        "{err}"
    );
}

#[test]
fn prepare_refuses_a_repository_with_no_commits() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("empty");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let err = ws
        .prepare(&run_id(1), &spec(Some(&repo), None))
        .unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid, "{err}");
}

#[test]
fn prepare_refuses_a_reused_run_id_and_an_unsafe_one() {
    let (_tmp, repo, ws) = fixture();
    ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    let again = ws
        .prepare(&run_id(1), &spec(Some(&repo), None))
        .unwrap_err();
    assert_eq!(again.kind, FaultKind::Invalid, "{again}");

    for bad in [
        "",
        "../escape",
        "a/b",
        ".hidden",
        "-x",
        "x..y",
        "x.lock",
        "has space",
    ] {
        let err = ws
            .prepare(&RunId::from(bad), &spec(Some(&repo), None))
            .unwrap_err();
        assert_eq!(err.kind, FaultKind::Invalid, "{bad:?}: {err}");
    }
}

#[test]
fn two_runs_prepared_at_once_in_one_repo_both_succeed() {
    let (_tmp, repo, ws) = fixture();
    let ws = Arc::new(ws);
    let handles: Vec<_> = (0..6)
        .map(|n| {
            let ws = Arc::clone(&ws);
            let repo = repo.clone();
            std::thread::spawn(move || ws.prepare(&run_id(n), &spec(Some(&repo), None)))
        })
        .collect();
    let made: Vec<Workspace> = handles
        .into_iter()
        .map(|h| h.join().unwrap().unwrap())
        .collect();

    let mut paths: Vec<_> = made.iter().map(|w| w.path.clone()).collect();
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), 6);
    for w in &made {
        assert!(w.path.join("a.txt").exists());
    }
    // Work in one does not show up in another.
    write(&made[0].path, "only-here.txt", "x\n");
    assert!(!made[1].path.join("only-here.txt").exists());
}

#[test]
fn a_mission_with_no_repo_gets_an_empty_folder_and_nothing_to_record() {
    let tmp = TempDir::new().unwrap();
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let w = ws.prepare(&run_id(1), &spec(None, None)).unwrap();

    assert!(w.path.is_dir());
    assert_eq!(fs::read_dir(&w.path).unwrap().count(), 0);
    assert_eq!(w.branch, "");
    assert_eq!(w.base_commit, "");
    write(&w.path, "out.txt", "x\n");
    assert_eq!(ws.record(&w, "msg").unwrap(), None);
    assert_eq!(ws.diff_since_base(&w).unwrap(), "");
}

// ------------------------------------------------------------------------- record

#[test]
fn record_commits_new_changed_and_deleted_files_with_the_fixed_author() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "new.txt", "x\ny\nz\n"); // +3
    write(&w.path, "a.txt", "one\nTWO\nthree\n"); // two -> TWO, + three: +2 -1
    fs::remove_file(w.path.join("b.txt")).unwrap(); // -1

    let change = ws.record(&w, "do the work").unwrap().expect("a change");

    assert_eq!(change.files_changed, 3);
    assert_eq!(change.insertions, 5);
    assert_eq!(change.deletions, 2);
    assert_eq!(change.commit, git(&w.path, &["rev-parse", "HEAD"]));
    assert_eq!(git(&w.path, &["log", "-1", "--format=%s"]), "do the work");
    assert_eq!(
        git(&w.path, &["log", "-1", "--format=%an <%ae>|%cn <%ce>"]),
        format!("{AUTHOR_NAME} <{AUTHOR_EMAIL}>|{AUTHOR_NAME} <{AUTHOR_EMAIL}>")
    );
    assert_eq!(git(&w.path, &["rev-parse", "HEAD~1"]), w.base_commit);
    assert_eq!(git(&w.path, &["status", "--porcelain"]), "");
    // The repo's own branch did not move.
    assert_eq!(git(&repo, &["log", "-1", "--format=%s", "main"]), "first");
}

#[test]
fn record_returns_none_when_nothing_changed_and_again_after_a_commit() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    assert_eq!(ws.record(&w, "empty").unwrap(), None);
    write(&w.path, "x.txt", "x\n");
    assert!(ws.record(&w, "one").unwrap().is_some());
    assert_eq!(ws.record(&w, "again").unwrap(), None);
    assert_eq!(
        git(
            &w.path,
            &["rev-list", "--count", &format!("{}..HEAD", w.base_commit)]
        ),
        "1"
    );
}

#[test]
fn record_counts_a_binary_file_as_changed_with_no_line_counts() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    fs::write(w.path.join("blob.bin"), [0u8, 159, 146, 150, 0, 1, 2]).unwrap();
    let change = ws.record(&w, "bin").unwrap().expect("a change");
    assert_eq!(
        (change.files_changed, change.insertions, change.deletions),
        (1, 0, 0)
    );
}

#[test]
fn record_leaves_ignored_files_out() {
    let (_tmp, repo, ws) = fixture();
    write(&repo, ".gitignore", "target/\n*.log\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "ignore rules"]);
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "target/debug/out", "build\n");
    write(&w.path, "run.log", "log\n");
    write(&w.path, "kept.txt", "kept\n");

    let change = ws.record(&w, "m").unwrap().expect("a change");

    assert_eq!(change.files_changed, 1);
    let tracked = git(&w.path, &["ls-files"]);
    assert!(tracked.contains("kept.txt"), "{tracked}");
    assert!(!tracked.contains("target"), "{tracked}");
    assert!(!tracked.contains("run.log"), "{tracked}");
}

#[test]
fn record_does_not_commit_the_engine_scratch_folder() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, ".nk/review.json", "{\"blockers\":[]}");
    assert_eq!(ws.record(&w, "m").unwrap(), None);
    write(&w.path, "real.txt", "x\n");
    let change = ws.record(&w, "m").unwrap().expect("a change");
    assert_eq!(change.files_changed, 1);
    assert!(!git(&w.path, &["ls-files"]).contains(".nk"));
}

#[test]
fn record_commits_a_message_that_looks_like_an_option() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "x.txt", "x\n");
    ws.record(&w, "--amend -a").unwrap().expect("a change");
    assert_eq!(git(&w.path, &["log", "-1", "--format=%s"]), "--amend -a");
}

#[test]
fn record_on_a_missing_workspace_is_invalid() {
    let (_tmp, repo, ws) = fixture();
    let mut w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    w.path = w.path.join("gone");
    assert_eq!(ws.record(&w, "m").unwrap_err().kind, FaultKind::Invalid);
}

// ------------------------------------------------------------------------ release

#[test]
fn release_refuses_uncommitted_work_unless_told_to_discard() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "dirty.txt", "x\n");

    let err = ws.release(&w, false).unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid, "{err}");
    assert!(w.path.exists(), "a refused release leaves the folder");

    // A changed tracked file counts too.
    ws.record(&w, "save").unwrap();
    write(&w.path, "a.txt", "changed\n");
    assert_eq!(ws.release(&w, false).unwrap_err().kind, FaultKind::Invalid);

    ws.release(&w, true).unwrap();
    assert!(!w.path.exists());
    assert!(!git(&repo, &["worktree", "list"]).contains(w.path.to_str().unwrap()));
}

#[test]
fn release_removes_a_clean_workspace_and_keeps_the_branch_and_its_commits() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "x.txt", "x\n");
    let change = ws.record(&w, "keep me").unwrap().expect("a change");
    // Ignored files and the scratch folder do not block a release.
    write(&repo, ".gitignore", "");
    write(&w.path, ".nk/review.json", "{}");

    ws.release(&w, false).unwrap();

    assert!(!w.path.exists());
    assert_eq!(git(&repo, &["rev-parse", &w.branch]), change.commit);
    assert_eq!(git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
}

#[test]
fn release_leaves_ignored_files_no_reason_to_refuse() {
    let (_tmp, repo, ws) = fixture();
    write(&repo, ".gitignore", "target/\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "ignore"]);
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "target/out", "build\n");
    ws.release(&w, false).unwrap();
    assert!(!w.path.exists());
}

#[test]
fn release_twice_is_harmless() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    ws.release(&w, false).unwrap();
    ws.release(&w, false).unwrap();
}

#[test]
fn release_will_not_remove_the_repos_own_working_folder() {
    let (_tmp, repo, ws) = fixture();
    let fake = Workspace {
        path: repo.clone(),
        branch: "main".into(),
        base_commit: String::new(),
    };
    assert!(ws.release(&fake, true).is_err());
    assert!(repo.join("a.txt").exists());
}

#[test]
fn a_released_run_id_can_not_collide_with_its_kept_branch() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    ws.release(&w, false).unwrap();
    let err = ws
        .prepare(&run_id(1), &spec(Some(&repo), None))
        .unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid, "{err}");
    assert!(err.message.contains("already exists"), "{err}");
}

#[test]
fn release_of_a_folder_workspace_removes_it_only_when_nothing_would_be_lost() {
    let tmp = TempDir::new().unwrap();
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));

    let empty = ws.prepare(&run_id(1), &spec(None, None)).unwrap();
    write(&empty.path, ".nk/review.json", "{}");
    ws.release(&empty, false).unwrap();
    assert!(!empty.path.exists());

    let full = ws.prepare(&run_id(2), &spec(None, None)).unwrap();
    write(&full.path, "out.txt", "x\n");
    assert_eq!(
        ws.release(&full, false).unwrap_err().kind,
        FaultKind::Invalid
    );
    assert!(full.path.join("out.txt").exists());
    ws.release(&full, true).unwrap();
    assert!(!full.path.exists());
}

#[test]
fn release_of_a_folder_workspace_refuses_a_path_it_did_not_make() {
    let tmp = TempDir::new().unwrap();
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let elsewhere = tmp.path().join("precious");
    fs::create_dir_all(&elsewhere).unwrap();
    let fake = Workspace {
        path: elsewhere.clone(),
        branch: String::new(),
        base_commit: String::new(),
    };
    assert_eq!(
        ws.release(&fake, true).unwrap_err().kind,
        FaultKind::Invalid
    );
    assert!(elsewhere.exists());
}

// ------------------------------------------------------------------ diff_since_base

#[test]
fn diff_since_base_summarises_recorded_work() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    assert_eq!(ws.diff_since_base(&w).unwrap().trim(), "");
    write(&w.path, "new.txt", "x\ny\n");
    write(&w.path, "a.txt", "one\n");
    ws.record(&w, "m").unwrap();
    let stat = ws.diff_since_base(&w).unwrap();
    assert!(stat.contains("new.txt"), "{stat}");
    assert!(stat.contains("a.txt"), "{stat}");
    assert!(stat.contains("2 files changed"), "{stat}");
}

// ---------------------------------------------------------------- pure functions

#[test]
fn numstat_totals_count_files_lines_and_binary_files() {
    let text = "3\t1\tsrc/a.rs\n-\t-\timg.png\n10\t0\tsrc/with\ttab.rs\n\n";
    assert_eq!(parse_numstat(text.lines()), (3, 13, 1));
    assert_eq!(parse_numstat("".lines()), (0, 0, 0));
}

#[test]
fn run_ids_that_are_plain_are_accepted() {
    assert!(check_run_id(&run_id(7)).is_ok());
    assert!(check_run_id(&RunId::from("eval-case_1.trial2")).is_ok());
}

// -------------------------------------------------------------- round 2: helpers

/// Every file under `dir` except git's own bookkeeping, as (relative path, bytes), sorted.
/// Used to prove a refused call left a folder exactly as it was.
fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            let kind = entry.file_type().unwrap();
            if kind.is_symlink() {
                out.push((
                    rel,
                    fs::read_link(&path)
                        .unwrap()
                        .display()
                        .to_string()
                        .into_bytes(),
                ));
            } else if kind.is_dir() {
                out.push((format!("{rel}/"), Vec::new()));
                walk(root, &path, out);
            } else {
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// A prepared workspace in a repo whose `.gitignore` covers `target/`.
fn owned_workspace() -> (TempDir, PathBuf, GitWorkspaces, Workspace) {
    let (tmp, repo, ws) = fixture();
    write(&repo, ".gitignore", "target/\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "ignore rules"]);
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    (tmp, repo, ws, w)
}

/// Both destructive calls must refuse with `Invalid` mentioning `why`, and leave `path`
/// and its git status exactly as they were.
fn assert_refused_and_untouched(ws: &GitWorkspaces, w: &Workspace, why: &str) {
    let before = snapshot(&w.path);
    let status = git(&w.path, &["status", "--porcelain"]);
    let discard = ws.discard_changes(w).unwrap_err();
    assert_eq!(discard.kind, FaultKind::Invalid, "{discard}");
    assert!(discard.message.contains(why), "{discard}");
    let release = ws.release(w, true).unwrap_err();
    assert_eq!(release.kind, FaultKind::Invalid, "{release}");
    assert!(release.message.contains(why), "{release}");
    assert_eq!(snapshot(&w.path), before);
    assert_eq!(git(&w.path, &["status", "--porcelain"]), status);
}

// ------------------------------------------------------------- tracked_changed

#[test]
fn a_clean_workspace_has_no_tracked_change() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    assert!(!ws.tracked_changed(&w).unwrap());
}

#[test]
fn an_edited_a_deleted_and_a_staged_tracked_file_each_count() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    write(&w.path, "a.txt", "changed\n");
    assert!(ws.tracked_changed(&w).unwrap(), "an edited tracked file");
    assert!(ws.discard_changes(&w).unwrap());
    assert!(!ws.tracked_changed(&w).unwrap(), "after it is put back");

    fs::remove_file(w.path.join("b.txt")).unwrap();
    assert!(ws.tracked_changed(&w).unwrap(), "a deleted tracked file");
    assert!(ws.discard_changes(&w).unwrap());

    write(&w.path, "added.txt", "staged new\n");
    git(&w.path, &["add", "added.txt"]);
    assert!(
        ws.tracked_changed(&w).unwrap(),
        "a staged new file is in the index, so it counts"
    );
}

#[test]
fn new_files_ignored_files_and_the_scratch_folder_are_not_tracked_changes() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    write(&w.path, "new.txt", "left by a test run\n");
    write(&w.path, "dir/deep/file.txt", "y\n");
    write(&w.path, "target/debug/cache", "build cache\n");
    write(&w.path, ".nk/review.json", "{}");
    let before = snapshot(&w.path);
    assert!(!ws.tracked_changed(&w).unwrap());
    // Asking changes nothing.
    assert_eq!(snapshot(&w.path), before);
}

#[test]
fn a_tracked_file_put_back_by_hand_is_not_a_tracked_change() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    let original = fs::read_to_string(w.path.join("a.txt")).unwrap();
    write(&w.path, "a.txt", "tried something\n");
    assert!(ws.tracked_changed(&w).unwrap());
    write(&w.path, "a.txt", &original);
    assert!(!ws.tracked_changed(&w).unwrap());
}

#[test]
fn a_repo_less_workspace_has_no_tracked_change() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let folder = tmp.path().join("plain");
    fs::create_dir_all(&folder).unwrap();
    write(&folder, "note.txt", "x\n");
    let w = Workspace {
        path: folder,
        branch: String::new(),
        base_commit: String::new(),
    };
    assert!(!ws.tracked_changed(&w).unwrap());
}

// ------------------------------------------------------------- discard_changes

#[test]
fn discard_puts_a_changed_tracked_file_back() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    write(&w.path, "a.txt", "changed\n");
    assert!(ws.discard_changes(&w).unwrap());
    assert_eq!(
        fs::read_to_string(w.path.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(git(&w.path, &["status", "--porcelain"]), "");
}

#[test]
fn discard_removes_new_files_folders_and_nested_repositories() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    write(&w.path, "new.txt", "x\n");
    write(&w.path, "dir/deep/file.txt", "y\n");
    write(&w.path, "nested/inside.txt", "z\n");
    git(&w.path.join("nested"), &["init", "-q"]);
    assert!(ws.discard_changes(&w).unwrap());
    assert!(!w.path.join("new.txt").exists());
    assert!(!w.path.join("dir").exists());
    assert!(!w.path.join("nested").exists());
    assert!(w.path.join("a.txt").exists());
}

#[test]
fn discard_brings_back_a_deleted_tracked_file() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    fs::remove_file(w.path.join("b.txt")).unwrap();
    assert!(ws.discard_changes(&w).unwrap());
    assert_eq!(fs::read_to_string(w.path.join("b.txt")).unwrap(), "bee\n");
}

#[test]
fn discard_undoes_staged_changes_including_a_staged_new_file() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    write(&w.path, "a.txt", "staged edit\n");
    write(&w.path, "added.txt", "staged new\n");
    git(&w.path, &["add", "a.txt", "added.txt"]);
    assert!(ws.discard_changes(&w).unwrap());
    assert_eq!(
        fs::read_to_string(w.path.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert!(!w.path.join("added.txt").exists());
    assert_eq!(git(&w.path, &["status", "--porcelain"]), "");
    assert_eq!(git(&w.path, &["diff", "--cached", "--name-only"]), "");
}

#[test]
fn discard_keeps_ignored_files_and_the_scratch_folder() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    write(&w.path, "target/debug/cache", "build cache\n");
    write(&w.path, ".nk/review.json", "{}");
    write(&w.path, "a.txt", "changed\n");
    write(&w.path, "new.txt", "x\n");
    assert!(ws.discard_changes(&w).unwrap());
    assert_eq!(
        fs::read_to_string(w.path.join("target/debug/cache")).unwrap(),
        "build cache\n"
    );
    assert_eq!(
        fs::read_to_string(w.path.join(".nk/review.json")).unwrap(),
        "{}"
    );
    assert!(!w.path.join("new.txt").exists());
}

#[test]
fn discard_with_nothing_uncommitted_returns_false_and_changes_nothing() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    assert!(!ws.discard_changes(&w).unwrap());
    // Ignored files and the scratch folder do not count as something to discard.
    write(&w.path, "target/x", "x\n");
    write(&w.path, ".nk/review.json", "{}");
    let before = snapshot(&w.path);
    assert!(!ws.discard_changes(&w).unwrap());
    assert_eq!(snapshot(&w.path), before);
}

#[test]
fn discard_keeps_committed_work() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    write(&w.path, "done.txt", "committed\n");
    let change = ws.record(&w, "work").unwrap().expect("a change");
    write(&w.path, "left-behind.txt", "x\n");
    assert!(ws.discard_changes(&w).unwrap());
    assert!(w.path.join("done.txt").exists());
    assert!(!w.path.join("left-behind.txt").exists());
    assert_eq!(git(&w.path, &["rev-parse", "HEAD"]), change.commit);
}

#[test]
fn discard_on_a_repo_less_workspace_returns_false_and_touches_nothing() {
    let tmp = TempDir::new().unwrap();
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let w = ws.prepare(&run_id(1), &spec(None, None)).unwrap();
    write(&w.path, "out.txt", "keep me\n");
    let before = snapshot(&w.path);
    assert!(!ws.discard_changes(&w).unwrap());
    assert_eq!(snapshot(&w.path), before);
}

// ------------------------------------------------------------ the ownership guard

#[test]
fn guard_refuses_the_repos_own_working_folder_even_when_it_sits_in_the_worktrees_folder() {
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path(), "repo");
    // Make the repo's parent the worktrees folder, so only the linked-worktree check can stop it.
    let ws = GitWorkspaces::new(tmp.path());
    write(&repo, "a.txt", "precious edit\n");
    write(&repo, "untracked.txt", "precious\n");
    let w = Workspace {
        path: repo.clone(),
        branch: "main".into(),
        base_commit: String::new(),
    };
    assert_refused_and_untouched(&ws, &w, "main working folder");
}

#[test]
fn guard_refuses_a_linked_worktree_outside_the_worktrees_folder() {
    let (tmp, repo, ws) = fixture();
    let outside = tmp.path().join("outside");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "nk/outside",
            outside.to_str().unwrap(),
        ],
    );
    write(&outside, "a.txt", "my own edit\n");
    write(&outside, "mine.txt", "mine\n");
    let w = Workspace {
        path: outside.clone(),
        branch: "nk/outside".into(),
        base_commit: String::new(),
    };
    assert_refused_and_untouched(&ws, &w, "worktrees folder");
    assert!(git(&repo, &["worktree", "list"]).contains("outside"));
}

#[test]
fn guard_refuses_a_symlink_that_points_at_a_worktree_elsewhere() {
    let (tmp, repo, ws) = fixture();
    let outside = tmp.path().join("outside");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "nk/link",
            outside.to_str().unwrap(),
        ],
    );
    write(&outside, "mine.txt", "mine\n");
    fs::create_dir_all(tmp.path().join("worktrees")).unwrap();
    let link = tmp.path().join("worktrees").join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let w = Workspace {
        path: link,
        branch: "nk/link".into(),
        base_commit: String::new(),
    };
    assert_refused_and_untouched(&ws, &w, "worktrees folder");
}

#[test]
fn guard_refuses_a_workspace_whose_branch_was_switched() {
    let (_tmp, _repo, ws, w) = owned_workspace();
    git(&w.path, &["checkout", "-q", "-b", "other"]);
    write(&w.path, "a.txt", "edit on another branch\n");
    write(&w.path, "extra.txt", "x\n");
    assert_refused_and_untouched(&ws, &w, "checked out");
}

#[test]
fn guard_refuses_a_branch_that_is_not_nk_slash_the_folder_name() {
    let (tmp, repo, ws) = fixture();
    fs::create_dir_all(tmp.path().join("worktrees")).unwrap();
    let manual = tmp.path().join("worktrees").join("manual");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            manual.to_str().unwrap(),
        ],
    );
    write(&manual, "a.txt", "edit\n");
    let w = Workspace {
        path: manual,
        branch: "feature".into(),
        base_commit: String::new(),
    };
    assert_refused_and_untouched(&ws, &w, "not nk/manual");
}

#[test]
fn guard_refuses_a_plain_folder_in_the_worktrees_folder() {
    let tmp = TempDir::new().unwrap();
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let plain = tmp.path().join("worktrees").join("plain");
    write(&plain, "keep.txt", "keep\n");
    let w = Workspace {
        path: plain.clone(),
        branch: "nk/plain".into(),
        base_commit: String::new(),
    };
    let before = snapshot(&plain);
    for err in [
        ws.discard_changes(&w).unwrap_err(),
        ws.release(&w, true).unwrap_err(),
    ] {
        assert_eq!(err.kind, FaultKind::Invalid, "{err}");
        assert!(err.message.contains("not a git worktree"), "{err}");
    }
    assert_eq!(snapshot(&plain), before);
}

#[test]
fn guard_lets_a_real_workspace_through_for_release_after_discard() {
    let (_tmp, repo, ws, w) = owned_workspace();
    write(&w.path, "new.txt", "x\n");
    assert!(ws.discard_changes(&w).unwrap());
    ws.release(&w, false).unwrap();
    assert!(!w.path.exists());
    assert!(!git(&repo, &["worktree", "list"]).contains(w.path.to_str().unwrap()));
}

// ------------------------------------------------------------------ fetch timeout

#[test]
fn a_fetch_that_never_answers_is_killed_and_becomes_a_warning() {
    let (tmp, repo, _ws) = fixture();
    let bare = add_remote(tmp.path(), &repo);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    // A remote whose upload-pack program hangs, as a dead connection would.
    let slow = tmp.path().join("slow-upload-pack.sh");
    fs::write(&slow, "#!/bin/sh\nsleep 25\n").unwrap();
    git(&tmp.path().join("."), &["--version"]);
    let chmod = Command::new("chmod")
        .arg("755")
        .arg(&slow)
        .status()
        .unwrap();
    assert!(chmod.success());
    git(
        &repo,
        &["config", "remote.origin.uploadpack", slow.to_str().unwrap()],
    );
    assert!(bare.exists());

    let ws = GitWorkspaces::new(tmp.path().join("worktrees2"))
        .with_fetch_timeout(Duration::from_millis(700));
    let started = Instant::now();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(w.base_commit, head);
    let warnings = ws.warnings();
    assert!(
        warnings
            .iter()
            .any(|m| m.contains("fetch from origin timed out")),
        "{warnings:?}"
    );
}

#[test]
fn the_default_fetch_timeout_is_sixty_seconds() {
    assert_eq!(DEFAULT_FETCH_TIMEOUT, Duration::from_secs(60));
    let ws = GitWorkspaces::new("/nowhere");
    assert_eq!(ws.fetch_timeout, Duration::from_secs(60));
}

// -------------------------------------------------------------------- run branches

#[test]
fn list_run_branches_reports_use_and_merge_state() {
    let (_tmp, repo, ws) = fixture();
    // r1: has work, released. r2: no work, released. r3: has work, still in use.
    let r1 = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&r1.path, "one.txt", "1\n");
    let c1 = ws.record(&r1, "one").unwrap().expect("a change");
    ws.release(&r1, false).unwrap();
    let r2 = ws.prepare(&run_id(2), &spec(Some(&repo), None)).unwrap();
    ws.release(&r2, false).unwrap();
    let r3 = ws.prepare(&run_id(3), &spec(Some(&repo), None)).unwrap();
    write(&r3.path, "three.txt", "3\n");
    ws.record(&r3, "three").unwrap();
    git(&repo, &["branch", "not-ours"]);

    let listed = list_run_branches(&repo).unwrap();

    let names: Vec<&str> = listed.iter().map(|b| b.branch.as_str()).collect();
    assert_eq!(
        names,
        [r1.branch.as_str(), r2.branch.as_str(), r3.branch.as_str()]
    );
    assert_eq!(listed[0].run, run_id(1));
    assert_eq!(listed[0].tip, c1.commit);
    assert!(!listed[0].in_use && !listed[0].merged);
    assert!(!listed[1].in_use && listed[1].merged, "{:?}", listed[1]);
    assert!(listed[2].in_use && !listed[2].merged);
}

#[test]
fn a_branch_merged_into_the_default_branch_shows_as_merged() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "one.txt", "1\n");
    ws.record(&w, "one").unwrap();
    ws.release(&w, false).unwrap();
    assert!(!list_run_branches(&repo).unwrap()[0].merged);
    git(&repo, &["merge", "-q", "--no-edit", "--no-ff", &w.branch]);
    assert!(list_run_branches(&repo).unwrap()[0].merged);
}

#[test]
fn merged_means_merged_into_the_remote_default_even_when_local_main_is_behind() {
    let (tmp, repo, ws) = fixture();
    add_remote(tmp.path(), &repo);
    git(&repo, &["remote", "set-head", "origin", "main"]);
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "one.txt", "1\n");
    ws.record(&w, "one").unwrap();
    ws.release(&w, false).unwrap();
    assert!(!list_run_branches(&repo).unwrap()[0].merged);
    // The work lands on the remote's main (say, through a pull request); local main is behind.
    git(
        &repo,
        &["push", "-q", "origin", &format!("{}:main", w.branch)],
    );
    assert!(list_run_branches(&repo).unwrap()[0].merged);
}

#[test]
fn delete_run_branch_never_deletes_a_branch_a_worktree_uses_even_with_force() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    for force in [false, true] {
        let err = delete_run_branch(&repo, &run_id(1), force).unwrap_err();
        assert_eq!(err.kind, FaultKind::Invalid, "{err}");
        assert!(err.message.contains("worktree"), "{err}");
    }
    assert_eq!(git(&repo, &["rev-parse", &w.branch]), w.base_commit);
}

#[test]
fn delete_run_branch_without_force_keeps_unmerged_work_and_force_deletes_it() {
    let (_tmp, repo, ws) = fixture();
    let w = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&w.path, "one.txt", "1\n");
    let change = ws.record(&w, "one").unwrap().expect("a change");
    ws.release(&w, false).unwrap();

    let err = delete_run_branch(&repo, &run_id(1), false).unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid, "{err}");
    assert_eq!(git(&repo, &["rev-parse", &w.branch]), change.commit);

    assert!(delete_run_branch(&repo, &run_id(1), true).unwrap());
    assert!(list_run_branches(&repo).unwrap().is_empty());
}

#[test]
fn delete_run_branch_without_force_deletes_a_merged_branch_and_one_with_no_commits() {
    let (_tmp, repo, ws) = fixture();
    // Merged.
    let merged = ws.prepare(&run_id(1), &spec(Some(&repo), None)).unwrap();
    write(&merged.path, "one.txt", "1\n");
    ws.record(&merged, "one").unwrap();
    ws.release(&merged, false).unwrap();
    git(
        &repo,
        &["merge", "-q", "--no-edit", "--no-ff", &merged.branch],
    );
    assert!(delete_run_branch(&repo, &run_id(1), false).unwrap());
    // No commits of its own: it was never worked on.
    let idle = ws.prepare(&run_id(2), &spec(Some(&repo), None)).unwrap();
    ws.release(&idle, false).unwrap();
    assert!(delete_run_branch(&repo, &run_id(2), false).unwrap());
    // Not merged into the default, but every commit lives on another branch.
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    write(&repo, "f.txt", "f\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "feature"]);
    git(&repo, &["branch", "nk/copy", "feature"]);
    git(&repo, &["checkout", "-q", "main"]);
    assert!(!list_run_branches(&repo).unwrap()[0].merged);
    assert!(delete_run_branch(&repo, &RunId::from("copy"), false).unwrap());
    assert_eq!(
        git(&repo, &["branch", "--list", "feature"]).trim(),
        "feature"
    );
}

#[test]
fn delete_run_branch_only_touches_nk_branches() {
    let (_tmp, repo, ws) = fixture();
    git(&repo, &["branch", "keep-me"]);
    // `main` and `keep-me` are not run branches, so naming them as runs finds nothing.
    assert!(!delete_run_branch(&repo, &RunId::from("main"), true).unwrap());
    assert!(!delete_run_branch(&repo, &RunId::from("keep-me"), true).unwrap());
    assert!(!delete_run_branch(&repo, &run_id(9), true).unwrap());
    for bad in ["../main", "a/b", "-D", ""] {
        let err = delete_run_branch(&repo, &RunId::from(bad), true).unwrap_err();
        assert_eq!(err.kind, FaultKind::Invalid, "{bad:?}: {err}");
    }
    assert!(!git(&repo, &["branch", "--list", "main", "keep-me"]).is_empty());
    assert!(ws.warnings().is_empty());
}

#[test]
fn run_branch_functions_refuse_a_path_that_is_not_a_repository() {
    let tmp = TempDir::new().unwrap();
    let plain = tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    for err in [
        list_run_branches(&plain).unwrap_err(),
        delete_run_branch(&plain, &run_id(1), true).unwrap_err(),
        list_run_branches(&tmp.path().join("missing")).unwrap_err(),
    ] {
        assert_eq!(err.kind, FaultKind::Invalid, "{err}");
    }
}
