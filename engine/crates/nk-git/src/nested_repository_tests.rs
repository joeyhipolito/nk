//! What the fresh review of round 1 found, in nk-git. A nested repository the worker made (B1), the workspace's
//! own `HEAD` (W4), `Git::pinned` really naming the recorded folders (W7a), the engine's other callers (W1, W2) and the fallback
//! for a workspace nobody recorded (N1). Real repositories in temporary folders; the "worker" is the test.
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

fn spec(repo: &Path) -> MissionSpec {
    MissionSpec { title: "t".into(), repo: Some(repo.to_path_buf()), base: None, allow_unchecked: true, phases: Vec::new() }
}

fn tip(repo: &Path, branch: &str) -> String {
    git(repo, &["rev-parse", &format!("refs/heads/{branch}")])
}

/// A repository with one commit and a prepared workspace of it.
struct Scene {
    tmp: TempDir,
    repo: PathBuf,
    ws: GitWorkspaces,
    workspace: Workspace,
}

fn scene_with(prepare_more: impl FnOnce(&Path)) -> Scene {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    prepare_more(&repo);
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let workspace = ws.prepare(&RunId::new(1_700_000_000_000, 1), &spec(&repo)).unwrap();
    Scene { tmp, repo, ws, workspace }
}

fn scene() -> Scene {
    scene_with(|_| {})
}

/// Gives `dir`, a repository with one commit, a clean filter that touches `marker`, and a tracked file whose stat is stale, so
/// that any git run INSIDE it (`git status`) has to run the filter to compare the file with the index. The filter is set last,
/// so that building the scene runs nothing.
fn make_it_run_a_command_when_looked_into(dir: &Path, marker: &Path) {
    fs::write(dir.join(".gitattributes"), "* filter=x\n").unwrap();
    git(dir, &["config", "filter.x.clean", &format!("touch {}; cat", marker.display())]);
    fs::write(dir.join("f.txt"), "x\n").unwrap();
}

fn nested_repository(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    fs::write(dir.join("f.txt"), "x\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "sub"]);
}

#[test]
fn a_nested_repository_the_worker_made_is_refused_and_no_git_of_the_engine_runs_a_command_in_it() {
    let s = scene();
    let marker = s.tmp.path().join("MARK-clean-filter");
    let before = tip(&s.repo, &s.workspace.branch);
    let sub = s.workspace.path.join("sub");
    nested_repository(&sub);
    make_it_run_a_command_when_looked_into(&sub, &marker);

    let fault = s.ws.record(&s.workspace, "attempt 1").unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("the work added a nested git repository at sub; nk does not commit those"), "{fault}");
    assert_eq!(tip(&s.repo, &s.workspace.branch), before, "something was committed");
    assert!(s.ws.discard_changes(&s.workspace).is_ok());
    assert!(!s.ws.tracked_changed(&s.workspace).unwrap());
    assert!(!marker.exists(), "a git of the engine's started a git inside the nested repository, which ran the worker's filter");
    assert!(!sub.exists(), "the discard leaves the nested repository where it was");
    assert!(tip(&s.repo, &s.workspace.branch) == before);
    // A normal change still records after that.
    fs::write(s.workspace.path.join("new.txt"), "work\n").unwrap();
    assert!(s.ws.record(&s.workspace, "attempt 2").unwrap().is_some());
}

#[test]
fn a_nested_repository_in_the_base_commit_is_not_looked_into_by_the_engines_status() {
    // The base commit holds a gitlink `sub`, whose commit is the one a clone of the nested repository has.
    let s = scene_with(|repo| {
        let origin = repo.parent().unwrap().join("origin-sub");
        nested_repository(&origin);
        let id = git(&origin, &["rev-parse", "HEAD"]);
        git(repo, &["update-index", "--add", "--cacheinfo", &format!("160000,{id},sub")]);
        git(repo, &["commit", "-q", "-m", "a gitlink"]);
    });
    let marker = s.tmp.path().join("MARK-clean-filter-2");
    let sub = s.workspace.path.join("sub");
    // The worker puts the nested repository in place (the checkout of a gitlink is an empty folder) and makes it run a command
    // for whoever looks into it.
    git(s.tmp.path(), &["clone", "-q", s.tmp.path().join("origin-sub").to_str().unwrap(), sub.to_str().unwrap()]);
    make_it_run_a_command_when_looked_into(&sub, &marker);

    // A gitlink the base commit already had is not refused, and nothing here looks into it.
    fs::write(s.workspace.path.join("new.txt"), "work\n").unwrap();
    assert!(s.ws.record(&s.workspace, "attempt 1").unwrap().is_some());
    assert!(!marker.exists(), "record started a git inside the nested repository, which ran the worker's filter");
    assert!(!s.ws.tracked_changed(&s.workspace).unwrap());
    assert!(!marker.exists(), "tracked_changed started a git inside the nested repository, which ran the worker's filter");
    fs::write(s.workspace.path.join("late.txt"), "late\n").unwrap();
    assert!(s.ws.discard_changes(&s.workspace).unwrap());
    assert!(!marker.exists(), "discard_changes started a git inside the nested repository, which ran the worker's filter");
}

#[test]
fn the_engines_git_never_follows_a_submodule_or_lazy_fetch_setting_of_its_own_command_line() {
    let git = Git::new(Path::new("."));
    let args: Vec<String> = git.cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    for setting in ["core.fsmonitor=false", "diff.ignoreSubmodules=all", "submodule.recurse=false", "core.hooksPath=/dev/null"] {
        assert!(args.iter().any(|a| a == setting), "{setting} missing from {args:?}");
    }
    let envs: Vec<(String, Option<String>)> =
        git.cmd.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
    assert!(envs.contains(&("GIT_NO_LAZY_FETCH".to_string(), Some("1".to_string()))), "{envs:?}");
    assert_eq!(GIT_ENV, ("GIT_NO_LAZY_FETCH", "1"));
}

/// W7(a): `Git::pinned` names the recorded git folder itself. With the workspace's `.git` file unreadable, a git that is only run
/// "in the workspace" cannot work, and one that is told the folders still can.
#[test]
fn a_pinned_git_is_told_the_recorded_folders_and_does_not_read_the_workspaces_git_file() {
    let s = scene();
    let pin = s.ws.pin(&s.workspace, "nothing was read").unwrap();
    fs::write(s.workspace.path.join(".git"), "this is not a pointer\n").unwrap();
    let head = Git::pinned(&pin).args(["rev-parse", "HEAD"]).checked().expect("pinned git needs no .git file");
    assert_eq!(head.trim(), s.workspace.base_commit);
    let unpinned = Git::new(&s.workspace.path).args(["rev-parse", "HEAD"]).run().unwrap();
    assert!(!unpinned.ok || unpinned.stdout.trim() != s.workspace.base_commit, "the unpinned git found the workspace without its .git file");
}

/// W4: the workspace's own HEAD is part of what is recorded: `record` commits onto whatever it names.
#[test]
fn a_workspace_whose_head_no_longer_names_the_runs_branch_records_nothing() {
    let s = scene();
    let main_before = tip(&s.repo, "main");
    let branch_before = tip(&s.repo, &s.workspace.branch);
    let pointer = pointer::read(&canonical(&s.workspace.path).unwrap()).unwrap();
    fs::write(pointer.git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(s.workspace.path.join("evil.txt"), "x\n").unwrap();
    for (name, fault) in [
        ("record", s.ws.record(&s.workspace, "attempt 1").unwrap_err()),
        ("tracked_changed", s.ws.tracked_changed(&s.workspace).unwrap_err()),
        ("discard_changes", s.ws.discard_changes(&s.workspace).unwrap_err()),
        ("head", s.ws.head(&s.workspace).unwrap_err()),
    ] {
        assert!(fault.message.contains(POINTER_CHANGED) && fault.message.contains("HEAD no longer names the run's branch"), "{name}: {fault}");
    }
    assert_eq!(tip(&s.repo, "main"), main_before, "the person's main moved");
    assert_eq!(tip(&s.repo, &s.workspace.branch), branch_before);
}

#[test]
fn head_asks_the_workspace_through_the_pin() {
    let s = scene();
    assert_eq!(s.ws.head(&s.workspace).unwrap(), s.workspace.base_commit);
    fs::write(s.workspace.path.join("new.txt"), "work\n").unwrap();
    let change = s.ws.record(&s.workspace, "attempt 1").unwrap().unwrap();
    assert_eq!(s.ws.head(&s.workspace).unwrap(), change.commit);
}

/// W1 and W2, nk-git's part: what the engine's other git calls are told about a workspace.
#[test]
fn the_git_words_for_a_callers_own_call_name_the_recorded_folders_and_refuse_a_changed_pointer() {
    let s = scene();
    let args = pinned_git_args(&s.workspace.path).unwrap();
    let pointer = pointer::read(&canonical(&s.workspace.path).unwrap()).unwrap();
    assert!(args.windows(2).any(|w| w == ["-c", "core.fsmonitor=false"]), "{args:?}");
    assert!(args.contains(&format!("--git-dir={}", pointer.git_dir.display())), "{args:?}");
    assert!(args.contains(&format!("--work-tree={}", canonical(&s.workspace.path).unwrap().display())), "{args:?}");

    // A folder nobody made a record for gets the settings alone, and no refusal.
    let plain = TempDir::new().unwrap();
    let bare = pinned_git_args(plain.path()).unwrap();
    assert!(bare.windows(2).any(|w| w == ["-c", "core.fsmonitor=false"]) && !bare.iter().any(|a| a.starts_with("--git-dir")), "{bare:?}");

    // A rewritten `.git` is refused, and the refusal is the one every other call gives.
    let forged = s.tmp.path().join("forged");
    fs::create_dir_all(&forged).unwrap();
    fs::write(s.workspace.path.join(".git"), format!("gitdir: {}\n", forged.display())).unwrap();
    let fault = pinned_git_args(&s.workspace.path).unwrap_err();
    assert!(fault.message.contains(POINTER_CHANGED), "{fault}");
}

// (The N1 fallback for a workspace with no record, and its test, are gone: it is a refusal now.)
