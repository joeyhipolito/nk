//! An allowance for a Claude worker to read the folder Claude Code keeps its own run's session in was WITHDRAWN: listing `~/.claude/projects` entry by entry grew with the person's history (10,656 entries made a
//! `--settings` argument of about 5 MB, past `ARG_MAX`, so no Claude attempt could start), and in the wiring that ships the
//! startup list put the folder back whole, so the allowance did nothing. These tests hold the withdrawal: a Claude attempt is
//! denied `~/.claude/projects` whole, through the configuration the CLI really builds, and the argument stays small whatever the
//! person's history holds.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::command;
use crate::confine::Plan;
use crate::{ClaudeWriteSandbox, WorkerConfig, report};
use nk_core::{PhaseId, RunId, Runtime, Tier, WorkRequest};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A home folder like the person's, with the sessions of some workspaces under `~/.claude/projects`.
struct Home {
    _dir: tempfile::TempDir,
    root: PathBuf,
    own: PathBuf,
    /// `~/.claude/projects`
    projects: PathBuf,
}

/// A home with `slugs` folders under `~/.claude/projects`, each holding a session file.
fn home(slugs: usize) -> Home {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let own = root.join(".alluka/engine/worktrees/run_a/repo");
    fs::create_dir_all(&own).unwrap();
    fs::create_dir_all(root.join(".alluka/secrets")).unwrap();
    let projects = root.join(".claude/projects");
    for n in 0..slugs {
        let folder = projects.join(format!("-home-someone-code-project-{n:05}-with-a-long-enough-name-to-look-real"));
        fs::create_dir_all(folder.join("session-1/tool-results")).unwrap();
        fs::write(folder.join("session-1/tool-results/abc.txt"), "a long diff").unwrap();
    }
    // The attempt's own session folder, named the way Claude Code names it (every character that is not a letter or digit is a dash).
    let own_slug: String = own.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    fs::create_dir_all(projects.join(own_slug).join("session-1/tool-results")).unwrap();
    fs::write(root.join(".claude.json"), "{}").unwrap();
    Home { _dir: dir, root, own, projects }
}

/// The configuration the CLI builds: `WorkerConfig::default()` with `hidden_home` set to the home to list again for every attempt.
/// `default()` seeds `unreadable_paths` from `$HOME` (`confine::default_unreadable`), which in `nk run` is the same home; here the
/// seed is made from the fake home, so that the test does not depend on what the Mac it runs on holds, and the seed is NOT cleared
/// (the review's B2: the seed holds `~/.claude/projects`, and the attempt's list gets it back from there).
fn wired(home: &Home) -> WorkerConfig {
    WorkerConfig {
        unreadable_paths: crate::confine::default_unreadable(Some(&home.root)),
        hidden_home: Some(home.root.clone()),
        discover_tool_caches: false,
        room_dir: None,
        claude_write_sandbox: ClaudeWriteSandbox::Confined,
        ..WorkerConfig::default()
    }
}

fn request(runtime: Runtime, workdir: &Path, may_write: bool) -> WorkRequest {
    WorkRequest {
        run: RunId::from("run_claude_projects"),
        phase: PhaseId::from("build"),
        attempt: 1,
        workdir: workdir.to_path_buf(),
        prompt: "do the thing".into(),
        runtime,
        model: String::new(),
        tier: Tier::Work,
        timeout: Duration::from_secs(20),
        may_write,
        resume_session: None,
        skills: Vec::new(),
    }
}

fn settings_text(args: &[String]) -> &str {
    &args[args.iter().position(|a| a == "--settings").unwrap() + 1]
}

fn texts(value: &serde_json::Value) -> Vec<String> {
    value.as_array().map(|list| list.iter().map(|v| v.as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

/// The arguments a Claude attempt in the home's workspace is started with, for a writer or a reviewer that writes nothing.
fn claude_args(h: &Home, may_write: bool) -> Vec<String> {
    let attempt = wired(h).for_attempt(Runtime::Claude, &h.own).unwrap();
    let plan = if may_write { report::plan_for(&attempt, Runtime::Claude, true, &h.own).plan } else { Plan { unreadable: attempt.unreadable_paths.clone(), ..Plan::default() } };
    command::invocation(&attempt, &request(Runtime::Claude, &h.own, may_write), "", None, &[], &plan).args
}

/// B2: through the configuration that ships, a Claude attempt's settings deny `~/.claude/projects` whole: in the shell's sandbox
/// and in the file tools' rules, for a writer and for a reviewer, and no entry of it is named on its own.
#[test]
fn a_claude_attempt_from_the_default_config_with_a_home_set_is_denied_the_whole_projects_folder() {
    let h = home(3);
    for may_write in [true, false] {
        let who = if may_write { "a writer" } else { "a reviewer" };
        let args = claude_args(&h, may_write);
        let settings: serde_json::Value = serde_json::from_str(settings_text(&args)).unwrap();
        let denied = texts(&settings["sandbox"]["filesystem"]["denyRead"]);
        let rules = texts(&settings["permissions"]["deny"]);
        let projects = h.projects.display().to_string();
        assert!(denied.contains(&projects), "{who}: the shell's denyRead holds the whole folder: {denied:?}");
        for rule in [format!("Read(/{projects})"), format!("Read(/{projects}/**)")] {
            assert!(rules.contains(&rule), "{who}: {rule} is a deny rule: {rules:?}");
        }
        // No entry of the folder is listed by itself, so nothing grows with the person's history.
        assert!(!denied.iter().any(|d| d.starts_with(&format!("{projects}/"))), "{who}: no entry of it is listed on its own: {denied:?}");
        assert!(!rules.iter().any(|r| r.contains(&format!("{projects}/-"))), "{who}: no entry of it has a rule of its own: {rules:?}");
        // The older entries on the list are still there.
        assert!(denied.contains(&h.root.join(".claude.json").display().to_string()), "{who}: {denied:?}");
        assert!(denied.contains(&h.root.join(".alluka/secrets").display().to_string()), "{who}: {denied:?}");
    }
}

/// B1: a home with 5,000 slug folders (the person's history grows without end; the real one had 10,656) still gives a `--settings`
/// argument well under what the system will pass to a program, and every argument together stays under the system's limit too.
#[test]
fn the_settings_argument_stays_under_64_kb_whatever_the_person_s_claude_history_holds() {
    let h = home(5000);
    for may_write in [true, false] {
        let args = claude_args(&h, may_write);
        let settings = settings_text(&args);
        assert!(settings.len() < 64 * 1024, "{} bytes of settings for {} slugs", settings.len(), 5000);
        let all: usize = args.iter().map(|a| a.len() + 1).sum();
        assert!(all < 64 * 1024, "{all} bytes of arguments");
    }
}

/// The same, started for real through a fake `claude` that records its arguments: the settings it is handed hold the folder whole.
#[test]
fn a_started_claude_writer_is_handed_settings_that_deny_the_whole_projects_folder() {
    use nk_core::{CancelToken, Event, EventKind, EventSink, Fault, Outcome, Worker};
    use std::os::unix::fs::PermissionsExt;
    struct Quiet(std::sync::Mutex<u64>);
    impl EventSink for Quiet {
        fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
            let mut n = self.0.lock().map_err(|_| Fault::internal("poisoned"))?;
            *n += 1;
            Ok(Event { seq: *n, at_ms: 0, run: RunId::from("run_claude_projects"), phase: phase.cloned(), attempt, kind })
        }
    }
    let h = home(50);
    let bin = tempfile::tempdir().unwrap();
    let fake = bin.path().join("claude");
    let init = r#"{"type":"system","subtype":"init","session_id":"s","model":"m","claude_code_version":"2.1.322"}"#;
    let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
    fs::write(&fake, format!("#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' \"$@\" > \"$0.args\"\necho '{init}'\necho '{result}'\n")).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = wired(&h);
    cfg.claude_program = fake.clone();
    let worker = crate::ProcessWorker::new(cfg);
    let ran = worker.run(&request(Runtime::Claude, &h.own, true), &Quiet(std::sync::Mutex::new(0)), &CancelToken::new());
    assert!(matches!(ran, Ok(ref r) if r.exit == nk_core::WorkerExit::Completed), "{ran:?}");
    let args: Vec<String> = fs::read_to_string(format!("{}.args", fake.display())).unwrap().lines().map(String::from).collect();
    let settings: serde_json::Value = serde_json::from_str(settings_text(&args)).unwrap();
    let denied = texts(&settings["sandbox"]["filesystem"]["denyRead"]);
    assert!(denied.contains(&h.projects.display().to_string()), "{denied:?}");
    assert!(!denied.iter().any(|d| d.starts_with(&format!("{}/", h.projects.display()))), "{denied:?}");
}

/// Codex is unchanged: its profile table denies the whole folder.
#[test]
fn a_codex_profile_keeps_the_whole_projects_folder_refused() {
    let h = home(3);
    let attempt = wired(&h).for_attempt(Runtime::Codex, &h.own).unwrap();
    let plan = report::plan_for(&attempt, Runtime::Codex, true, &h.own).plan;
    let args = command::invocation(&attempt, &request(Runtime::Codex, &h.own, true), "", None, &[], &plan).args;
    let table = args.iter().find(|a| a.starts_with("permissions.nk-worker.filesystem=")).expect("the profile's table").clone();
    assert!(table.contains(&format!("\"{}\"=\"deny\"", h.projects.display())), "{table}");
    assert!(table.contains(&format!("\"{}\"=\"deny\"", h.root.join(".claude.json").display())), "{table}");
}
