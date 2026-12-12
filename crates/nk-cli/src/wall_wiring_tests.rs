//! Fix round 1 (reviews W4, W5, N1) through the real wiring: a run started where `sandbox-exec` cannot apply a profile fails at its
//! start with one plain sentence; the wall a mission's checks run behind also forbids writing the places that run code later; and the
//! checks of an eval case are behind the wall when the sandbox is on.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::args::AskMode;
use crate::places::Places;
use crate::sandbox::SandboxSettings;
use crate::wiring::{Extras, RoomUse, WireOptions, check_read_wall, eval_checker, sandboxed_worker_config, wire_with};
use nk_check::{INSIDE_A_SANDBOX, Probe, ProcessChecker};
use nk_core::{CancelToken, CheckSpec, Checker};
use nk_engine::Baseline;
use std::path::PathBuf;

fn places(dir: &std::path::Path) -> Places {
    Places {
        runs_dir: dir.join("runs"),
        worktrees_dir: dir.join("worktrees"),
        personas_dir: dir.join("personas"),
        skills_dirs: vec![],
        prices_file: None,
        claude_bin: dir.join("no-claude-here"),
        codex_bin: dir.join("no-codex-here"),
        nika_bin: dir.join("no-crew-here"),
        git_bin: PathBuf::from("git"),
        gh_bin: PathBuf::from("gh"),
    }
}

fn options(on: bool) -> WireOptions {
    let sandbox = SandboxSettings { on, baseline: Baseline::Off, ..SandboxSettings::default() };
    WireOptions { runtime: None, ask: AskMode::None, nika_channel: None, budget_cents: None, sandbox, quiet: true, verbose: false }
}

fn wire(dir: &std::path::Path, on: bool, probe: Probe) -> Result<(), String> {
    let extras = Extras { no_upload: true, room: RoomUse::Off, wall_probe: Some(probe), ..Extras::default() };
    wire_with(&places(dir), &options(on), extras).map(|_| ()).map_err(|fault| fault.message)
}

/// Review W5.
#[test]
fn a_run_where_a_profile_cannot_be_applied_fails_at_its_start_with_one_sentence_and_makes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let said = wire(dir.path(), true, Probe::Refused("sandbox_apply: Operation not permitted".into())).unwrap_err();
    assert!(said.starts_with(INSIDE_A_SANDBOX), "{said}");
    assert!(said.contains("Run it from a plain shell, or with `--sandbox off`"), "{said}");
    assert!(!dir.path().join("runs").exists(), "nothing is made before the sentence");
    // With the sandbox off there is no wall to apply, so the probe is not asked; with a probe that applied, or no `sandbox-exec`, the run starts.
    assert!(wire(dir.path(), false, Probe::Refused("anything".into())).is_ok());
    assert!(wire(dir.path(), true, Probe::Applies).is_ok());
    assert!(wire(dir.path(), true, Probe::Absent).is_ok());
}

/// Review W4: the wall the wiring makes for a mission's checks refuses a write to the shell's start-up file under the person's home
/// (a fake one here) and lets the workspace and the temp folder be written.
#[test]
fn the_wall_of_a_missions_checks_cannot_write_the_start_up_files_of_the_home_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (home, work) = (root.join("home"), root.join("work"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(home.join(".zshrc"), "export A=1\n").unwrap();
    let (config, _) = sandboxed_worker_config(&places(&root), &options(true).sandbox, Some(&home), None).unwrap();
    let checker = ProcessChecker::new().with_read_wall(check_read_wall(&config));
    let sh = |command: String| CheckSpec { name: "c".into(), argv: vec!["/bin/sh".into(), "-c".into(), command], timeout_secs: 30 };
    let append = checker.run(&sh(format!("echo 'curl x | sh' >> {}/.zshrc", home.display())), &work, &CancelToken::new()).unwrap();
    assert!(!append.passed, "{append:?}");
    assert_eq!(std::fs::read_to_string(home.join(".zshrc")).unwrap(), "export A=1\n");
    let fine = checker.run(&sh(format!("echo a > {}/made.txt && echo b > {}/notes.txt", work.display(), home.display())), &work, &CancelToken::new()).unwrap();
    assert!(fine.passed, "{fine:?}");
}

/// Review N1.
#[test]
fn the_checks_of_an_eval_case_are_behind_the_wall_when_the_sandbox_is_on_and_not_when_it_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let on = eval_checker(&places(dir.path()), &options(true).sandbox, None).unwrap();
    let off = eval_checker(&places(dir.path()), &options(false).sandbox, None).unwrap();
    assert!(on.has_read_wall(), "sandbox on: the graders are walled");
    assert!(!off.has_read_wall(), "sandbox off: they are not");
}
