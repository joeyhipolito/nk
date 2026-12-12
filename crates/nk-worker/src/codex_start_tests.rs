//! A Codex worker can start.
//!
//! The Codex installed on 2026-11-17 (codex-cli 0.167.1) keeps its program in
//! `~/.codex/packages/standalone/releases/<version>/bin/codex`, links to it twice (`.../current`
//! and `~/.local/bin/codex`), and loads AGENTS.md through a helper that runs its own program again
//! under `sandbox-exec` by the path it was started with. The hidden list names everything under
//! `~/.codex` except a few folders, so the profile denied reading `~/.codex/packages`, the sandbox
//! could not read the link, and every worker in a permission profile died at start with
//! "sandbox-exec: execvp() of '.../codex' failed: Operation not permitted" (live, by hand: the
//! writer and the walled read-only worker failed; Codex's own `workspace-write` and `read-only`
//! sandboxes started). These tests are about what nk hands Codex, which is all they can be about
//! without spending tokens; the real start is tried by hand.

use crate::command::invocation;
use crate::confine::{self, Plan};
use crate::{CodexWriteSandbox, WorkerConfig};
use nk_core::{Runtime, Tier, WorkRequest};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn request(may_write: bool) -> WorkRequest {
    WorkRequest {
        run: nk_core::RunId::from("run_1"),
        phase: "build".into(),
        attempt: 1,
        workdir: "/work/space".into(),
        prompt: "do the thing".into(),
        runtime: Runtime::Codex,
        model: String::new(),
        tier: Tier::Work,
        timeout: Duration::from_secs(5),
        may_write,
        resume_session: None,
        skills: Vec::new(),
    }
}

/// An installation like the real one: the program in a folder of its own, reached through two
/// links in other folders. Returns (guard, real program as the system names it, outermost link).
fn installed_through_links() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let base = root.path().canonicalize().unwrap_or_else(|e| panic!("{e}"));
    let release = base.join("packages/standalone/releases/9.9.9/bin");
    fs::create_dir_all(&release).unwrap_or_else(|e| panic!("{e}"));
    let real = release.join("codex");
    fs::write(&real, "#!/bin/sh\n").unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
    let current = base.join("packages/standalone/current");
    symlink(base.join("packages/standalone/releases/9.9.9"), &current).unwrap_or_else(|e| panic!("{e}"));
    fs::create_dir_all(base.join("bin")).unwrap_or_else(|e| panic!("{e}"));
    let link = base.join("bin/codex");
    symlink(current.join("bin/codex"), &link).unwrap_or_else(|e| panic!("{e}"));
    (root, real, link)
}

fn config_for(program: &Path, sandbox: CodexWriteSandbox) -> WorkerConfig {
    WorkerConfig { codex_program: program.to_path_buf(), codex_write_sandbox: sandbox, ..WorkerConfig::default() }
}

fn table(args: &[String]) -> String {
    args.iter().find_map(|a| a.strip_prefix("permissions.nk-worker.filesystem=")).unwrap_or("").to_string()
}

fn hidden_packages() -> Plan {
    Plan { unreadable: vec!["/h/.codex/packages".into(), "/h/.ssh".into()], ..Plan::default() }
}

#[test]
fn every_codex_mode_starts_the_program_by_its_real_path_not_through_a_link() {
    let (_root, real, link) = installed_through_links();
    for sandbox in [CodexWriteSandbox::Profile, CodexWriteSandbox::WorkspaceWrite, CodexWriteSandbox::Off] {
        for may_write in [true, false] {
            let inv = invocation(&config_for(&link, sandbox), &request(may_write), "", None, &[], &hidden_packages());
            assert_eq!(inv.program, real, "{sandbox:?}, may_write {may_write}: the helper runs this path again under the sandbox");
        }
    }
}

#[test]
fn a_program_that_is_not_there_is_started_as_given_so_the_error_names_what_the_person_set() {
    let inv = invocation(&config_for(Path::new("/no/such/place/codex"), CodexWriteSandbox::Profile), &request(true), "", None, &[], &Plan::default());
    assert_eq!(inv.program, PathBuf::from("/no/such/place/codex"));
}

#[test]
fn the_profile_lets_codex_read_its_own_program_even_when_the_folder_it_lives_in_is_hidden() {
    let (_root, real, link) = installed_through_links();
    let real_text = real.display().to_string();
    // A writer, and a reviewer behind the wall: both run in a profile, both start the helper.
    for may_write in [true, false] {
        let plan = Plan { codex_writable: vec!["/w".into()], ..hidden_packages() };
        let inv = invocation(&config_for(&link, CodexWriteSandbox::Profile), &request(may_write), "", None, &[], &plan);
        let table = table(&inv.args);
        assert!(table.contains(&format!("\"{real_text}\"=\"read\"")), "may_write {may_write}: {table}");
        // The folder is still hidden: only the program itself is let through, and it is named by
        // its real path (a link cannot be granted, Codex follows it).
        assert!(table.contains("\"/h/.codex/packages\"=\"deny\""), "{table}");
        assert!(!table.contains(&link.display().to_string()), "{table}");
    }
}

#[test]
fn the_older_sandboxes_and_a_missing_program_add_no_grant() {
    let (_root, _real, link) = installed_through_links();
    for sandbox in [CodexWriteSandbox::WorkspaceWrite, CodexWriteSandbox::Off] {
        let inv = invocation(&config_for(&link, sandbox), &request(true), "", None, &[], &hidden_packages());
        assert!(table(&inv.args).is_empty(), "{sandbox:?} has no table: {:?}", inv.args);
    }
    let inv = invocation(&config_for(Path::new("/no/such/place/codex"), CodexWriteSandbox::Profile), &request(true), "", None, &[], &hidden_packages());
    assert!(!table(&inv.args).contains("/no/such/place"), "{}", table(&inv.args));
}

#[test]
fn a_program_name_is_looked_for_in_the_folders_of_path_and_followed_through_its_links() {
    let (_root, real, link) = installed_through_links();
    let bin = link.parent().unwrap_or(Path::new("/")).to_path_buf();
    let path = std::env::join_paths([Path::new("/no/such/folder"), bin.as_path()]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(confine::resolve_program(Path::new("codex"), Some(&path)), Some(real.clone()));
    // A name that no folder of PATH holds, no PATH at all, and a path that is not a file.
    assert_eq!(confine::resolve_program(Path::new("nothere"), Some(&path)), None);
    assert_eq!(confine::resolve_program(Path::new("codex"), None), None);
    assert_eq!(confine::resolve_program(&bin, Some(&path)), None, "a folder is not a program");
    // A path with a folder in it is not looked for in PATH.
    assert_eq!(confine::resolve_program(&link, None), Some(real));
}

#[test]
fn a_file_that_cannot_be_run_is_not_a_program() {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let file = root.path().join("codex");
    fs::write(&file, "x").unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(confine::resolve_program(&file, None), None);
}

/// Not a test: starts the REAL Codex through `ProcessWorker` in each mode nk offers except `Off`, on the folder in
/// `NK_LIVE_CODEX_WORKDIR`, with the model in `NK_LIVE_CODEX_MODEL`, and a one-line task. It spends a few tokens, so it
/// runs only by hand:
/// `NK_LIVE_CODEX_WORKDIR=<scratch> NK_LIVE_CODEX_MODEL=gpt-6-luna cargo test -p nk-worker -- --ignored --nocapture a_real_codex`.
#[test]
#[ignore = "starts the real codex and spends a few tokens; run by hand"]
fn a_real_codex_starts_in_every_mode_nk_offers() {
    use nk_core::{CancelToken, Event, EventKind, EventSink, Outcome, PhaseId, Worker, WorkerExit};
    let (Some(work), Some(model)) = (std::env::var_os("NK_LIVE_CODEX_WORKDIR"), std::env::var("NK_LIVE_CODEX_MODEL").ok()) else {
        return;
    };
    struct Quiet;
    impl EventSink for Quiet {
        fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
            Ok(Event { seq: 0, at_ms: 0, run: nk_core::RunId::from("live"), phase: phase.cloned(), attempt, kind })
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut failed: Vec<String> = Vec::new();
    for (label, sandbox, may_write) in [
        ("profile, writer", CodexWriteSandbox::Profile, true),
        ("profile, read-only behind the wall", CodexWriteSandbox::Profile, false),
        ("workspace-write, writer", CodexWriteSandbox::WorkspaceWrite, true),
        ("workspace-write, read-only", CodexWriteSandbox::WorkspaceWrite, false),
    ] {
        let config = WorkerConfig { codex_write_sandbox: sandbox, hidden_home: home.clone(), ..WorkerConfig::default() };
        let mut ask = request(may_write);
        ask.workdir = PathBuf::from(&work);
        ask.model = model.clone();
        ask.prompt = "Reply with the single word: ok".into();
        ask.timeout = Duration::from_secs(180);
        match crate::ProcessWorker::new(config).run(&ask, &Quiet, &CancelToken::new()) {
            Ok(done) => {
                println!("LIVE {label}: {:?} (tokens in {}, out {})", done.exit, done.usage.input_tokens, done.usage.output_tokens);
                if done.exit != WorkerExit::Completed {
                    failed.push(label.to_string());
                }
            }
            Err(fault) => {
                println!("LIVE {label}: fault {fault}");
                failed.push(label.to_string());
            }
        }
    }
    assert!(failed.is_empty(), "these modes did not start: {failed:?}");
}
