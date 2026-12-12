//! Round 5: every hidden path is whole, a worker can always reach its own work, and a path is
//! written as given and as the path it resolves to.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::{ClaudeWriteSandbox, ProcessWorker, WorkerConfig};
use nk_core::{CancelToken, Event, EventKind, EventSink, Outcome, PhaseId, RunId, Runtime, Tier, WorkRequest, Worker};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Round 6's tests (the log's redactor, and a hidden path that does not exist yet) live in their
/// own file, which is read from here.
#[path = "round6_tests.rs"]
mod round6;

/// Round 7's tests (no raw piece of a cut line, a value split across pieces, a short value, and
/// `..` in a hidden path) live in their own file, which is read from here.
#[path = "round7_tests.rs"]
mod round7;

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

/// A home folder that is already in its resolved form (so the paths compared below match).
fn home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

fn walled(home: &Path) -> WorkerConfig {
    WorkerConfig { hidden_home: Some(home.to_path_buf()), unreadable_paths: Vec::new(), discover_tool_caches: false, ..WorkerConfig::default() }
}

#[test]
fn a_worktrees_folder_moved_inside_the_engine_folder_never_hides_the_workspace_it_holds() {
    let (_keep, h) = home();
    make(&h, &[".alluka/engine/custom-wt/run_a/repo", ".alluka/engine/custom-wt/run_b/repo", ".alluka/engine/runs"], &[".alluka/engine/serve.json"]);
    let own = h.join(".alluka/engine/custom-wt/run_a/repo");
    let mut config = walled(&h);
    config.worktrees_dir = Some(h.join(".alluka/engine/custom-wt"));
    let list = config.hidden_for(Some(&own)).unwrap();
    for open in [".alluka/engine/custom-wt", ".alluka/engine/custom-wt/run_a", ".alluka/engine/custom-wt/run_a/repo", ".alluka/engine"] {
        assert!(!list.contains(&h.join(open)), "{open} is the way to the workspace: {list:?}");
    }
    for hidden in [".alluka/engine/custom-wt/run_b", ".alluka/engine/serve.json", ".alluka/engine/runs"] {
        assert!(list.contains(&h.join(hidden)), "{hidden}: {list:?}");
    }
}

#[test]
fn a_worktrees_folder_moved_under_a_hidden_alluka_folder_is_opened_down_to_the_workspace_too() {
    let (_keep, h) = home();
    make(&h, &[".alluka/elsewhere/deep/wt/run_a/repo", ".alluka/elsewhere/deep/wt/run_b", ".alluka/elsewhere/other", ".alluka/vault"], &[]);
    let own = h.join(".alluka/elsewhere/deep/wt/run_a/repo");
    let mut config = walled(&h);
    config.worktrees_dir = Some(h.join(".alluka/elsewhere/deep/wt"));
    let list = config.hidden_for(Some(&own)).unwrap();
    for open in [".alluka/elsewhere", ".alluka/elsewhere/deep", ".alluka/elsewhere/deep/wt", ".alluka/elsewhere/deep/wt/run_a", ".alluka/elsewhere/deep/wt/run_a/repo"] {
        assert!(!list.contains(&h.join(open)), "{open}: {list:?}");
    }
    for hidden in [".alluka/elsewhere/other", ".alluka/elsewhere/deep/wt/run_b", ".alluka/vault"] {
        assert!(list.contains(&h.join(hidden)), "{hidden}: {list:?}");
    }
}

#[test]
fn a_standalone_read_only_planner_in_a_worktree_can_read_its_own_repository() {
    // `nk plan --repo ~/.alluka/engine/worktrees/run_a`: a bare config (no home folder to list
    // again) that carries the first list, which holds every entry of the worktrees folder.
    let (_keep, h) = home();
    make(&h, &[".alluka/engine/worktrees/run_a", ".alluka/engine/worktrees/run_b"], &[]);
    let carried = walled(&h).hidden_now().unwrap();
    assert!(carried.contains(&h.join(".alluka/engine/worktrees/run_a")));
    let bare = WorkerConfig { unreadable_paths: carried, hidden_home: None, ..WorkerConfig::default() };
    let repo = h.join(".alluka/engine/worktrees/run_a");
    let list = bare.hidden_for(Some(&repo)).unwrap();
    assert!(!list.contains(&repo), "the planner's own repository is not hidden: {list:?}");
    assert!(list.contains(&h.join(".alluka/engine/worktrees/run_b")), "{list:?}");
}

#[test]
fn a_relative_hidden_path_or_a_relative_folder_that_exists_fails_the_list_and_is_never_skipped() {
    let (_keep, h) = home();
    make(&h, &[".alluka/engine/worktrees/run_a/repo"], &[]);
    let own = h.join(".alluka/engine/worktrees/run_a/repo");
    let mut carried = walled(&h);
    carried.unreadable_paths = vec![PathBuf::from("serve.json")];
    let fault = carried.hidden_for(Some(&own)).unwrap_err();
    assert!(fault.message.contains("serve.json") && fault.message.contains("not a whole path"), "{}", fault.message);
    // A relative runs folder that exists (the test runs in the crate folder, which has `src`).
    let mut moved = walled(&h);
    moved.runs_dir = Some(PathBuf::from("src"));
    let fault = moved.hidden_for(Some(&own)).unwrap_err();
    assert!(fault.message.contains("src") && fault.message.contains("not a whole path"), "{}", fault.message);
}

struct Quiet(Mutex<u64>);

impl EventSink for Quiet {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut n = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *n += 1;
        Ok(Event { seq: *n, at_ms: 0, run: RunId::from("run_test"), phase: phase.cloned(), attempt, kind })
    }
}

#[test]
fn an_attempt_whose_hidden_list_holds_a_relative_path_never_starts_the_program() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("claude");
    fs::write(&program, "#!/bin/sh\ntouch \"$0.ran\"\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let config = WorkerConfig {
        claude_program: program,
        claude_write_sandbox: ClaudeWriteSandbox::Confined,
        unreadable_paths: vec![PathBuf::from("settings.json")],
        discover_tool_caches: false,
        ..WorkerConfig::default()
    };
    let request = WorkRequest {
        run: RunId::from("run_test"),
        phase: PhaseId::from("plan"),
        attempt: 1,
        workdir: dir.path().to_path_buf(),
        prompt: "x".into(),
        runtime: Runtime::Claude,
        model: String::new(),
        tier: Tier::Quick,
        timeout: Duration::from_secs(10),
        may_write: false,
        resume_session: None,
        skills: Vec::new(),
    };
    let result = ProcessWorker::new(config).run(&request, &Quiet(Mutex::new(0)), &CancelToken::new());
    let fault = result.unwrap_err();
    assert!(fault.message.contains("not a whole path"), "{}", fault.message);
    assert!(!dir.path().join("claude.ran").exists(), "the program was started with a list that had a hole in it");
}

#[test]
fn a_link_to_a_hidden_folder_is_hidden_as_given_and_as_the_folder_it_leads_to() {
    let (_keep, h) = home();
    make(&h, &["real/store"], &[]);
    std::os::unix::fs::symlink(h.join("real"), h.join("link")).unwrap();
    let mut config = walled(&h);
    config.unreadable_paths = vec![h.join("link")];
    let list = config.hidden_for(None).unwrap();
    assert!(list.contains(&h.join("link")) && list.contains(&h.join("real")), "{list:?}");
}
