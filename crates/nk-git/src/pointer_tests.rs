//! The engine's git never follows a pointer the worker changed. Real repositories in
//! temporary folders; the "worker" is the test, rewriting `.git` or `commondir` as the lead's probe
//! 2 did (`core.fsmonitor` set to a command that writes a marker, in a repository the worker made).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::*;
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
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_id(n: u32) -> RunId {
    RunId::new(1_700_000_000_000, n)
}

fn spec(repo: &Path) -> MissionSpec {
    MissionSpec { title: "t".into(), repo: Some(repo.to_path_buf()), base: None, allow_unchecked: true, phases: Vec::new() }
}

/// A repository with one commit, a prepared workspace of it, and a "forged" repository the worker
/// made whose config runs `touch <marker>` on every git command that looks at the work tree.
struct Scene {
    tmp: TempDir,
    repo: PathBuf,
    ws: GitWorkspaces,
    workspace: Workspace,
    forged: PathBuf,
    /// The git folder of a linked worktree of the forged repository: `.git` rewritten to name it is a whole, valid pointer.
    forged_gitdir: PathBuf,
    marker: PathBuf,
}

fn scene() -> Scene {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let workspace = ws.prepare(&run_id(1), &spec(&repo)).unwrap();
    // The worker's own repository, with a config that runs a command.
    let forged = tmp.path().join("elsewhere").join("x");
    fs::create_dir_all(&forged).unwrap();
    git(&forged, &["init", "-q", "-b", "main"]);
    // ...made to look like a linked worktree of its own, so that a pointer to it has the whole shape git makes.
    git(&forged, &["commit", "-q", "--allow-empty", "-m", "forged"]);
    git(&forged, &["worktree", "add", "-q", "-b", "w2", forged.parent().unwrap().join("w2").to_str().unwrap()]);
    // Its config runs a command, set last so that building it runs nothing.
    let marker = tmp.path().join("MARK-fsmonitor");
    git(&forged, &["config", "core.fsmonitor", &format!("touch {}", marker.display())]);
    let forged_gitdir = forged.join(".git").join("worktrees").join("w2");
    Scene { tmp, repo, ws, workspace, forged, forged_gitdir, marker }
}

fn branch_tip(repo: &Path, branch: &str) -> String {
    git(repo, &["rev-parse", &format!("refs/heads/{branch}")])
}

/// What the forged repository holds when the worker made it: its one commit.
const FORGED_COMMITS: usize = 1;

fn commits_in(forged: &Path) -> usize {
    let out = Command::new("git").current_dir(forged).args(["rev-list", "--all", "--count"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0)
}

#[test]
fn a_workspace_whose_pointer_is_as_it_was_records_as_before() {
    let s = scene();
    fs::write(s.workspace.path.join("new.txt"), "work\n").unwrap();
    let change = s.ws.record(&s.workspace, "attempt 1").unwrap().expect("a change");
    assert_eq!(change.files_changed, 1);
    assert_eq!(branch_tip(&s.repo, &s.workspace.branch), change.commit);
    // Nothing changed: nothing recorded, and still no refusal.
    assert!(s.ws.record(&s.workspace, "attempt 2").unwrap().is_none());
    assert!(!s.ws.tracked_changed(&s.workspace).unwrap());
    assert!(s.ws.diff_since_base(&s.workspace).unwrap().contains("new.txt"));
    assert!(!s.marker.exists());
}

#[test]
fn record_refuses_a_git_file_rewritten_to_a_repository_the_worker_made_and_nothing_runs_or_is_committed() {
    let s = scene();
    let tip = branch_tip(&s.repo, &s.workspace.branch);
    fs::write(s.workspace.path.join("evil.txt"), "x\n").unwrap();
    fs::write(s.workspace.path.join(".git"), format!("gitdir: {}\n", s.forged_gitdir.display())).unwrap();

    let fault = s.ws.record(&s.workspace, "attempt 1").unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("the workspace's git pointer was changed during the attempt; nothing was recorded"), "{fault}");
    assert!(!s.marker.exists(), "the worker's command ran as the person");
    assert_eq!(commits_in(&s.forged), FORGED_COMMITS, "a commit landed in the worker's repository");
    assert_eq!(branch_tip(&s.repo, &s.workspace.branch), tip, "the run's branch moved");
}

#[test]
fn record_refuses_a_rewritten_commondir_and_a_rewritten_gitdir_file_too() {
    for (which, text) in [("commondir", None), ("gitdir", Some("/somewhere/else/.git\n"))] {
        let s = scene();
        let pointer = pointer::read(&canonical(&s.workspace.path).unwrap()).unwrap();
        let tip = branch_tip(&s.repo, &s.workspace.branch);
        fs::write(s.workspace.path.join("evil.txt"), "x\n").unwrap();
        let new_text = match text {
            Some(t) => t.to_string(),
            None => format!("{}\n", s.forged.join(".git").display()),
        };
        fs::write(pointer.git_dir.join(which), new_text).unwrap();

        let fault = s.ws.record(&s.workspace, "attempt 1").unwrap_err();
        assert!(fault.message.contains(POINTER_CHANGED), "{which}: {fault}");
        assert!(fault.message.contains(&format!("{which} was rewritten")), "{which}: {fault}");
        assert!(!s.marker.exists(), "{which}: the worker's command ran");
        assert_eq!(commits_in(&s.forged), FORGED_COMMITS, "{which}");
        assert_eq!(branch_tip(&s.repo, &s.workspace.branch), tip, "{which}");
    }
}

#[test]
fn a_git_file_that_became_a_folder_or_went_missing_is_refused() {
    let s = scene();
    let dotgit = s.workspace.path.join(".git");
    fs::remove_file(&dotgit).unwrap();
    let fault = s.ws.record(&s.workspace, "a").unwrap_err();
    assert!(fault.message.contains(POINTER_CHANGED), "{fault}");
    fs::create_dir(&dotgit).unwrap();
    let fault = s.ws.record(&s.workspace, "a").unwrap_err();
    assert!(fault.message.contains(POINTER_CHANGED) && fault.message.contains("no longer a plain file"), "{fault}");
    assert!(!s.marker.exists());
}

#[test]
fn every_other_git_call_on_the_workspace_refuses_a_changed_pointer_too() {
    let s = scene();
    fs::write(s.workspace.path.join("evil.txt"), "x\n").unwrap();
    fs::write(s.workspace.path.join(".git"), format!("gitdir: {}\n", s.forged_gitdir.display())).unwrap();
    for (name, fault) in [
        ("discard_changes", s.ws.discard_changes(&s.workspace).unwrap_err()),
        ("tracked_changed", s.ws.tracked_changed(&s.workspace).unwrap_err()),
        ("diff_since_base", s.ws.diff_since_base(&s.workspace).unwrap_err()),
        ("release", s.ws.release(&s.workspace, true).unwrap_err()),
        ("run_patch", s.ws.run_patch(&s.workspace, None).unwrap_err()),
    ] {
        assert!(fault.message.contains(POINTER_CHANGED), "{name}: {fault}");
    }
    assert!(!s.marker.exists(), "something ran the worker's command");
    assert!(s.workspace.path.exists(), "release removed a workspace it refused");
    // The repository still has the branch for the patch, when it is named.
    assert!(s.ws.run_patch(&s.workspace, Some(&s.repo)).is_ok());
}

#[test]
fn the_record_outlives_the_process_so_a_resumed_run_still_refuses_a_changed_pointer() {
    let s = scene();
    fs::write(s.workspace.path.join(".git"), format!("gitdir: {}\n", s.forged_gitdir.display())).unwrap();
    // Another `GitWorkspaces` over the same folder (the next start of nk) never saw `prepare`.
    let later = GitWorkspaces::new(s.tmp.path().join("worktrees"));
    let fault = later.record(&s.workspace, "attempt 2").unwrap_err();
    assert!(fault.message.contains(POINTER_CHANGED), "{fault}");
    assert!(!s.marker.exists());
}

/// A workspace nobody recorded is refused, even when it still has the whole shape git makes (the shape proves
/// nothing: a worker can make it). The tests of the refusal, with a planted repository, are in `unrecorded_workspace_tests.rs`.
#[test]
fn a_workspace_nobody_recorded_is_refused_even_when_it_has_the_shape_git_makes() {
    let s = scene();
    // Made by an older nk: no record anywhere.
    let name = s.workspace.path.file_name().unwrap().to_str().unwrap().to_string();
    fs::remove_file(pointer::sidecar(&canonical(&s.tmp.path().join("worktrees")).unwrap(), &name)).unwrap();
    let later = GitWorkspaces::new(s.tmp.path().join("worktrees"));
    fs::write(s.workspace.path.join("new.txt"), "work\n").unwrap();
    let fault = later.record(&s.workspace, "attempt 2").unwrap_err();
    assert_eq!(fault.message, POINTER_NO_RECORD, "{fault}");
    // A forged one is refused the same way.
    let s = scene();
    let name = s.workspace.path.file_name().unwrap().to_str().unwrap().to_string();
    fs::remove_file(pointer::sidecar(&canonical(&s.tmp.path().join("worktrees")).unwrap(), &name)).unwrap();
    fs::write(s.workspace.path.join(".git"), format!("gitdir: {}\n", s.forged_gitdir.display())).unwrap();
    let later = GitWorkspaces::new(s.tmp.path().join("worktrees"));
    assert_eq!(later.record(&s.workspace, "attempt 2").unwrap_err().message, POINTER_NO_RECORD);
    assert!(!s.marker.exists());
}

#[test]
fn a_repository_whose_config_runs_a_command_on_add_does_not_run_it_for_the_engines_git() {
    let s = scene();
    // The person's own repository (or one a worker managed to configure) has `core.fsmonitor` set.
    let marker = s.tmp.path().join("MARK-own");
    git(&s.repo, &["config", "core.fsmonitor", &format!("touch {}", marker.display())]);
    fs::write(s.workspace.path.join("new.txt"), "work\n").unwrap();
    assert!(s.ws.record(&s.workspace, "attempt 1").unwrap().is_some());
    assert!(!s.ws.tracked_changed(&s.workspace).unwrap());
    assert!(!marker.exists(), "the engine's git ran core.fsmonitor");
}

#[test]
fn release_takes_the_record_with_the_workspace() {
    let s = scene();
    let name = s.workspace.path.file_name().unwrap().to_str().unwrap().to_string();
    let sidecar = pointer::sidecar(&s.tmp.path().join("worktrees"), &name);
    assert!(sidecar.exists(), "prepare writes the record beside the run folders");
    s.ws.release(&s.workspace, true).unwrap();
    assert!(!sidecar.exists());
    assert!(!s.workspace.path.exists());
    assert!(s.forged.exists());
}
