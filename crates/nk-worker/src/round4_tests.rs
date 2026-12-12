//! Round 4: the person's other working folders are hidden from a worker, and the attempt's own
//! workspace never is.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::WorkerConfig;
use std::fs;
use std::path::{Path, PathBuf};

fn config_for(home: &Path) -> WorkerConfig {
    WorkerConfig { hidden_home: Some(home.to_path_buf()), unreadable_paths: Vec::new(), ..WorkerConfig::default() }
}

fn make(root: &Path, dirs: &[&str], files: &[&str]) {
    for dir in dirs {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for file in files {
        if let Some(parent) = root.join(file).parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(root.join(file), "x").unwrap();
    }
}

#[test]
fn an_attempt_cannot_read_the_serve_settings_the_vault_or_another_runs_code_but_can_read_its_own_workspace() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    make(
        h,
        &[".alluka/vault", ".alluka/bin", ".alluka/engine/runs/run_a", ".alluka/engine/worktrees/run_a/repo", ".alluka/engine/worktrees/run_b/repo"],
        &[".alluka/engine/serve.json", ".alluka/tracker.db"],
    );
    let own = h.join(".alluka/engine/worktrees/run_a/repo");
    let list = config_for(h).hidden_for(Some(&own)).unwrap();
    for hidden in [".alluka/engine/serve.json", ".alluka/vault", ".alluka/tracker.db", ".alluka/engine/runs", ".alluka/engine/worktrees/run_b"] {
        assert!(list.contains(&h.join(hidden)), "{hidden} should be hidden: {list:?}");
    }
    for open in [".alluka/bin", ".alluka/engine", ".alluka/engine/worktrees", ".alluka/engine/worktrees/run_a"] {
        assert!(!list.contains(&h.join(open)), "{open} must stay readable: {list:?}");
    }
}

#[test]
fn a_list_carried_from_before_the_attempt_never_hides_the_attempts_own_workspace() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    make(h, &[".alluka/engine/worktrees/run_a/repo", ".alluka/engine/worktrees/run_b/repo"], &[]);
    // A resumed run, or a server that started after the workspace was made: the first list (made
    // with no attempt in mind) holds every entry, the attempt's own included.
    let mut config = config_for(h);
    config.unreadable_paths = config_for(h).hidden_now().unwrap();
    assert!(config.unreadable_paths.contains(&h.join(".alluka/engine/worktrees/run_a")), "the carried list starts out with it");
    let own = h.join(".alluka/engine/worktrees/run_a/repo");
    let list = config.hidden_for(Some(&own)).unwrap();
    assert!(!list.contains(&h.join(".alluka/engine/worktrees/run_a")), "{list:?}");
    assert!(list.contains(&h.join(".alluka/engine/worktrees/run_b")), "{list:?}");
}

#[test]
fn a_moved_worktrees_folder_and_a_moved_runs_folder_are_walled_too() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let e = elsewhere.path();
    make(e, &["wt/run_a/repo", "wt/run_b", "runs/run_a"], &[]);
    let mut config = config_for(home.path());
    config.worktrees_dir = Some(e.join("wt"));
    config.runs_dir = Some(e.join("runs"));
    let own: PathBuf = e.join("wt/run_a/repo");
    let list = config.hidden_for(Some(&own)).unwrap();
    assert!(list.contains(&e.join("wt/run_b")) && list.contains(&e.join("runs")), "{list:?}");
    assert!(!list.contains(&e.join("wt/run_a")) && !list.contains(&e.join("wt")), "{list:?}");
}

#[test]
fn what_the_person_made_readable_is_never_in_the_fresh_list() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    make(h, &[".alluka/vault"], &[]);
    let mut config = config_for(h);
    config.readable_paths = vec![h.join(".alluka/vault")];
    let list = config.hidden_for(None).unwrap();
    assert!(!list.contains(&h.join(".alluka/vault")), "{list:?}");
}
