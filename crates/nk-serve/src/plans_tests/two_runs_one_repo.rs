//! Two runs on one repository. Each has a workspace and a branch of its own, made at the same time from two threads as the
//! loop's runs make them; their deliveries into one branch are made one after the other, and the second is told the branch moved and
//! changes nothing. Real git in a scratch folder (as `nk-deliver`'s own tests do); no network, no worker.

use nk_core::{Change, Event, EventKind, MissionSpec, RunId, RunOutcome, Workspace, Workspaces};
use nk_deliver::{MergeStyle, Mode, Settings, plan};
use nk_git::GitWorkspaces;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Test Person")
        .env("GIT_AUTHOR_EMAIL", "test@example.test")
        .env("GIT_COMMITTER_NAME", "Test Person")
        .env("GIT_COMMITTER_EMAIL", "test@example.test")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn spec(title: &str, repo: &Path) -> MissionSpec {
    MissionSpec { title: title.into(), repo: Some(repo.to_path_buf()), base: Some("main".into()), allow_unchecked: true, phases: vec![] }
}

/// The log an accepted run leaves: its start, its workspace, its change and its end.
fn write_log(dir: &Path, run: &RunId, spec: &MissionSpec, workspace: &Workspace, change: &Change) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let kinds = [
        EventKind::RunStarted { title: spec.title.clone(), repo: spec.repo.clone(), phases: vec![], spec: spec.clone(), effort_recorded: false },
        EventKind::WorkspaceReady { path: workspace.path.clone(), branch: workspace.branch.clone(), base_commit: workspace.base_commit.clone() },
        EventKind::ChangeRecorded { commit: change.commit.clone(), files_changed: change.files_changed, insertions: change.insertions, deletions: change.deletions },
        EventKind::RunFinished { outcome: RunOutcome::Accepted },
    ];
    let lines: Vec<String> = kinds
        .into_iter()
        .enumerate()
        .map(|(at, kind)| serde_json::to_string(&Event { seq: at as u64 + 1, at_ms: at as u64 + 1, run: run.clone(), phase: None, attempt: None, kind }).unwrap())
        .collect();
    let path = dir.join("events.jsonl");
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    path
}

#[test]
fn runs_in_motion_two_runs_on_one_repository_have_a_workspace_and_a_branch_each_and_their_deliveries_into_one_branch_go_one_after_the_other() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test Person"]);
    git(&repo, &["config", "user.email", "test@example.test"]);
    std::fs::write(repo.join("a.txt"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);

    // Two runs prepare their workspaces at the same time, each through a `GitWorkspaces` of its own, as two runs in motion do.
    let (run_a, run_b) = (RunId::new(1_700_000_000_000, 1), RunId::new(1_700_000_000_001, 2));
    let (spec_a, spec_b) = (spec("first run", &repo), spec("second run", &repo));
    let worktrees = root.join("worktrees");
    let (workspace_a, workspace_b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| GitWorkspaces::new(worktrees.clone()).prepare(&run_a, &spec_a));
        let b = scope.spawn(|| GitWorkspaces::new(worktrees.clone()).prepare(&run_b, &spec_b));
        (a.join().unwrap().unwrap(), b.join().unwrap().unwrap())
    });
    assert_ne!(workspace_a.path, workspace_b.path, "a folder each");
    assert_ne!(workspace_a.branch, workspace_b.branch, "a branch each");
    assert_eq!(workspace_a.base_commit, workspace_b.base_commit, "from the same start");

    // Each does its own work on the same file.
    let git_workspaces = GitWorkspaces::new(worktrees.clone());
    std::fs::write(workspace_a.path.join("a.txt"), "first\n").unwrap();
    std::fs::write(workspace_b.path.join("a.txt"), "second\n").unwrap();
    let change_a = git_workspaces.record(&workspace_a, "first run's work").unwrap().expect("a change");
    let change_b = git_workspaces.record(&workspace_b, "second run's work").unwrap().expect("a change");
    let log_a = write_log(&root.join("runs/a"), &run_a, &spec_a, &workspace_a, &change_a);
    let log_b = write_log(&root.join("runs/b"), &run_b, &spec_b, &workspace_b, &change_b);

    // Both are planned before either is delivered: neither sees the branch moved.
    let settings = Settings::default();
    let merge = || Mode::Merge { style: MergeStyle::Squash, target: Some("main".into()) };
    let (plan_a, plan_b) = (plan(&log_a, merge(), &settings).unwrap(), plan(&log_b, merge(), &settings).unwrap());
    assert!(!plan_a.target.as_ref().unwrap().moved.is_yes() && !plan_b.target.as_ref().unwrap().moved.is_yes(), "nothing has moved yet");

    // The first is delivered; the branch now has its work.
    let delivered = plan_a.apply().unwrap();
    let after_first = git(&repo, &["rev-parse", "main"]);
    assert_eq!(delivered.commit.as_deref(), Some(after_first.as_str()), "main is at the first run's delivery");
    assert_eq!(git(&repo, &["show", "main:a.txt"]), "first");

    // The second, planned again now, is told the branch moved, and the delivery changes nothing: its work conflicts with the first's.
    let late = plan(&log_b, merge(), &settings).unwrap();
    assert!(late.target.as_ref().unwrap().moved.is_yes(), "the target is not where the second run started");
    assert!(late.warnings.iter().any(|warning| warning.contains("the target branch has moved since the run started")), "{:?}", late.warnings);
    let branch_b = git(&repo, &["rev-parse", &workspace_b.branch]);
    assert!(late.apply().is_err(), "the late delivery is refused");
    assert!(plan_b.apply().is_err(), "and so is the one planned before the branch moved: it sees the branch as the first left it");
    assert_eq!(git(&repo, &["rev-parse", "main"]), after_first, "main is as the first delivery left it");
    assert_eq!(git(&repo, &["rev-parse", &workspace_b.branch]), branch_b, "and the second run's branch is as it was");
    assert_eq!(git(&repo, &["status", "--porcelain"]), "", "nothing was left half done in the repository");
}
