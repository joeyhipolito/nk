//! Rounds 5 to 7: what a confined writer is started with, through the real spawn path.
//!
//! The confinement itself is Claude Code's and Codex's, so it cannot be proved with a fake
//! program. These tests prove what this crate controls: the settings and the profile reach the
//! program, the lists are shared and discovered, the switches work, reviewers do not get any of
//! it, an old Claude Code is stopped before its first model turn, and a program that refuses to
//! start its sandbox is a crash, never a success. The live probes that show Claude Code and
//! Codex enforcing the settings are run by hand and are not part of the test suite.

use super::*;
use nk_core::{Event, PhaseId, RunId, Worker};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

/// A sink that keeps every event kind.
#[derive(Default)]
struct Keep(Mutex<Vec<EventKind>>);

impl Keep {
    /// What the stream said. The two `ProcessStarted` marks of an attempt are not part of it
    /// (`after_tests.rs` tests them).
    fn kinds(&self) -> Vec<EventKind> {
        let all = self.0.lock().map(|k| k.clone()).unwrap_or_default();
        all.into_iter().filter(|kind| !matches!(kind, EventKind::ProcessStarted { .. })).collect()
    }
}

impl EventSink for Keep {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut kinds = self.0.lock().map_err(|_| Fault::internal("poisoned"))?;
        kinds.push(kind.clone());
        Ok(Event { seq: kinds.len() as u64, at_ms: 0, run: RunId::from("run_test"), phase: phase.cloned(), attempt, kind })
    }
}

fn init_line(version: &str) -> String {
    format!(r#"{{"type":"system","subtype":"init","session_id":"s","model":"m","claude_code_version":"{version}"}}"#)
}

const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
const CODEX_DONE: &str = r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#;

/// A fake program that records its arguments, prints `lines`, then runs `after`.
fn fake(dir: &Path, name: &str, lines: &[String], after: &str) -> PathBuf {
    let path = dir.join(name);
    let printed: String = lines.iter().map(|l| format!("echo '{l}'\n")).collect();
    let body = format!("#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' \"$@\" > \"$0.args\"\n{printed}{after}\n");
    fs::write(&path, body).unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
    path
}

fn quiet() -> WorkerConfig {
    // Nothing host-specific: no discovery (it asks `go`), no credential list unless a test sets one.
    WorkerConfig { discover_tool_caches: false, unreadable_paths: Vec::new(), ..WorkerConfig::default() }
}

struct Ran {
    exit: WorkerExit,
    args: String,
    events: Vec<EventKind>,
    dir: tempfile::TempDir,
}

fn run_in(work: Option<&Path>, runtime: Runtime, cfg: WorkerConfig, may_write: bool, lines: &[String], after: &str) -> Ran {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let name = if runtime == Runtime::Claude { "claude" } else { "codex" };
    let program = fake(dir.path(), name, lines, after);
    let request = WorkRequest {
        run: RunId::from("run_test"),
        phase: PhaseId::from("build"),
        attempt: 1,
        workdir: work.unwrap_or(dir.path()).to_path_buf(),
        prompt: "build it".into(),
        runtime,
        model: String::new(),
        tier: Tier::Work,
        timeout: Duration::from_secs(20),
        may_write,
        resume_session: None,
        skills: Vec::new(),
    };
    let cfg = WorkerConfig { claude_program: program.clone(), codex_program: program, ..cfg };
    let sink = Keep::default();
    let result = ProcessWorker::new(cfg).run(&request, &sink, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    let args = fs::read_to_string(dir.path().join(format!("{name}.args"))).unwrap_or_default();
    Ran { exit: result.exit, args, events: sink.kinds(), dir }
}

fn claude_run(cfg: WorkerConfig, may_write: bool, lines: &[String]) -> Ran {
    run_in(None, Runtime::Claude, cfg, may_write, lines, "")
}

fn codex_run(cfg: WorkerConfig, may_write: bool) -> Ran {
    run_in(None, Runtime::Codex, cfg, may_write, &[CODEX_DONE.to_string(), RESULT.to_string()], "")
}

/// The JSON that followed `--settings` on the recorded command line.
fn settings(args: &str) -> serde_json::Value {
    let json = args.split("--settings\n").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_default();
    serde_json::from_str(json).unwrap_or(serde_json::Value::Null)
}

fn strings(v: &serde_json::Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn warnings(events: &[EventKind]) -> Vec<String> {
    events
        .iter()
        .filter_map(|k| match k {
            EventKind::Note { level: Level::Warn, message } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// The `permissions.nk-worker.filesystem` table on a recorded Codex command line.
fn profile(args: &str) -> String {
    args.lines().find_map(|l| l.strip_prefix("permissions.nk-worker.filesystem=")).unwrap_or_default().to_string()
}

// ------------------------------------------------------------------ round 5

#[test]
fn a_claude_writer_is_started_confined_by_default_and_never_prompts() {
    let ran = claude_run(quiet(), true, &[init_line("2.1.322"), RESULT.to_string()]);
    assert_eq!(ran.exit, WorkerExit::Completed);
    let s = settings(&ran.args);
    assert_eq!(s["sandbox"]["enabled"], true, "{}", ran.args);
    assert_eq!(s["sandbox"]["failIfUnavailable"], true, "{}", ran.args);
    assert_eq!(s["sandbox"]["allowUnsandboxedCommands"], false, "{}", ran.args);
    assert_eq!(s["permissions"]["blockWritesOutsideWorkingDirectories"], true, "{}", ran.args);
    assert!(ran.args.contains("--permission-mode\nbypassPermissions\n"), "{}", ran.args);
}

#[test]
fn the_extra_folder_list_that_codex_uses_also_reaches_claude() {
    let cfg = WorkerConfig { writable_dirs: vec!["/shared/target".into()], ..quiet() };
    let ran = claude_run(cfg, true, &[init_line("2.1.322"), RESULT.to_string()]);
    let s = settings(&ran.args);
    assert!(strings(&s["sandbox"]["filesystem"]["allowWrite"]).contains(&"/shared/target".to_string()), "{}", ran.args);
    assert!(strings(&s["permissions"]["additionalDirectories"]).contains(&"/shared/target".to_string()), "{}", ran.args);
}

#[test]
fn the_old_unconfined_behaviour_is_one_setting_away_and_needs_no_version() {
    let cfg = WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Off, ..quiet() };
    let ran = claude_run(cfg, true, &[RESULT.to_string()]);
    assert_eq!(ran.exit, WorkerExit::Completed);
    assert!(!ran.args.contains("--settings") && !ran.args.contains("sandbox"), "{}", ran.args);
    assert!(ran.args.contains("--permission-mode\nbypassPermissions\n"), "{}", ran.args);
}

#[test]
fn a_reviewer_is_not_given_the_sandbox_settings_and_is_not_version_checked() {
    let ran = claude_run(quiet(), false, &[RESULT.to_string()]);
    assert_eq!(ran.exit, WorkerExit::Completed);
    assert!(!ran.args.contains("--settings"), "{}", ran.args);
    assert!(ran.args.contains("--permission-mode\ndontAsk\n"), "{}", ran.args);
}

#[test]
fn a_program_that_cannot_start_its_sandbox_is_a_crash_and_never_a_success() {
    let refuse = "echo 'sandbox.failIfUnavailable is set but the sandbox cannot start' >&2\nexit 1";
    let ran = run_in(None, Runtime::Claude, quiet(), true, &[], refuse);
    match ran.exit {
        WorkerExit::Crashed { exit_code, detail } => {
            assert_eq!(exit_code, Some(1));
            assert!(detail.contains("cannot start"), "{detail}");
        }
        other => panic!("expected a crash, got {other:?}"),
    }
    assert!(ran.args.contains("--settings"), "{}", ran.args);
}

// ------------------------------------------------------------------ round 6, item 1 and 2

#[test]
fn extra_cache_folders_are_writable_for_the_shell_only() {
    let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let cfg = WorkerConfig { extra_cache_dirs: vec![cache.path().to_path_buf()], ..quiet() };
    let ran = claude_run(cfg, true, &[init_line("2.1.322"), RESULT.to_string()]);
    let s = settings(&ran.args);
    let want = cache.path().display().to_string();
    assert!(strings(&s["sandbox"]["filesystem"]["allowWrite"]).contains(&want), "{}", ran.args);
    assert!(!strings(&s["permissions"]["additionalDirectories"]).contains(&want), "{}", ran.args);
}

#[test]
fn the_codex_fallback_gets_the_caches_as_writable_roots() {
    let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let cfg = WorkerConfig {
        codex_write_sandbox: CodexWriteSandbox::WorkspaceWrite,
        extra_cache_dirs: vec![cache.path().to_path_buf()],
        writable_dirs: vec!["/shared".into()],
        ..quiet()
    };
    let ran = codex_run(cfg, true);
    assert_eq!(ran.exit, WorkerExit::Completed);
    let want = format!("sandbox_workspace_write.writable_roots=[\"/shared\",\"{}\"]", cache.path().display());
    assert!(ran.args.contains(&want), "{}", ran.args);
}

#[test]
fn a_cache_that_is_too_wide_is_left_out_and_said_so_in_one_warning() {
    let cfg = WorkerConfig { extra_cache_dirs: vec!["/".into()], ..quiet() };
    let ran = claude_run(cfg, true, &[init_line("2.1.322"), RESULT.to_string()]);
    assert_eq!(ran.exit, WorkerExit::Completed);
    let warns = warnings(&ran.events);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(warns[0].contains("too wide") && warns[0].contains("the root folder"), "{warns:?}");
    let s = settings(&ran.args);
    assert!(!strings(&s["sandbox"]["filesystem"]["allowWrite"]).contains(&"/".to_string()), "{}", ran.args);
    // Nothing refused, nothing said.
    let clean = claude_run(quiet(), true, &[init_line("2.1.322"), RESULT.to_string()]);
    assert!(warnings(&clean.events).is_empty(), "{:?}", clean.events);
}

#[test]
fn an_unconfined_attempt_looks_for_no_caches_and_says_nothing() {
    let cfg = WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Off, extra_cache_dirs: vec!["/".into()], ..quiet() };
    let ran = claude_run(cfg, true, &[RESULT.to_string()]);
    assert!(warnings(&ran.events).is_empty(), "{:?}", ran.events);
}

// ------------------------------------------------------------------ round 6, item 3

/// A fake that, if it is allowed to go on after printing its first line, leaves a marker: it
/// stands for the first model turn.
const TURN: &str = "sleep 1\ntouch \"$0.model-turn\"\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}'";

#[test]
fn an_old_claude_code_is_stopped_before_any_model_turn_with_what_to_do() {
    let started = Instant::now();
    let ran = run_in(None, Runtime::Claude, quiet(), true, &[init_line("2.1.300")], TURN);
    match &ran.exit {
        WorkerExit::Crashed { exit_code: None, detail } => {
            assert!(detail.contains("2.1.300") && detail.contains("2.1.314"), "{detail}");
            assert!(detail.contains("Upgrade Claude Code") && detail.contains("`Off`"), "{detail}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(5), "it was not stopped at once");
    // The child was killed before it could take a turn, and nothing it said was passed on.
    thread::sleep(Duration::from_millis(1600));
    assert!(!ran.dir.path().join("claude.model-turn").exists(), "the model turn happened");
    assert!(ran.events.is_empty(), "{:?}", ran.events);
}

#[test]
fn a_first_event_without_a_version_or_not_init_is_refused_for_a_confined_writer() {
    let no_version = r#"{"type":"system","subtype":"init","session_id":"s","model":"m"}"#.to_string();
    let ran = run_in(None, Runtime::Claude, quiet(), true, &[no_version], TURN);
    assert!(matches!(&ran.exit, WorkerExit::Crashed { detail, .. } if detail.contains("did not report its version")), "{:?}", ran.exit);
    let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#.to_string();
    let ran = run_in(None, Runtime::Claude, quiet(), true, &[text], TURN);
    assert!(matches!(&ran.exit, WorkerExit::Crashed { detail, .. } if detail.contains("not its init event")), "{:?}", ran.exit);
    assert!(ran.events.is_empty(), "{:?}", ran.events);
    let ran = run_in(None, Runtime::Claude, quiet(), true, &["not json".to_string()], TURN);
    assert!(matches!(&ran.exit, WorkerExit::Crashed { .. }), "{:?}", ran.exit);
}

#[test]
fn a_hook_line_before_init_is_waited_past_and_the_stream_then_flows_normally() {
    let hook = r#"{"type":"system","subtype":"hook_started","hook_name":"x"}"#.to_string();
    let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello"}]}}"#.to_string();
    let ran = claude_run(quiet(), true, &[hook, init_line("2.1.322"), text, RESULT.to_string()]);
    assert_eq!(ran.exit, WorkerExit::Completed);
    assert!(ran.events.contains(&EventKind::WorkerText { text: "hello".into() }), "{:?}", ran.events);
}

#[test]
fn the_version_check_applies_only_to_confined_claude_writers() {
    // Codex has no such line and is not asked for one, in any of its sandboxes.
    for sandbox in [CodexWriteSandbox::Profile, CodexWriteSandbox::WorkspaceWrite, CodexWriteSandbox::Off] {
        let ran = codex_run(WorkerConfig { codex_write_sandbox: sandbox, ..quiet() }, true);
        assert_eq!(ran.exit, WorkerExit::Completed, "{sandbox:?}");
    }
    // A confined writer with a new enough version carries on to its result.
    let ran = claude_run(quiet(), true, &[init_line("2.1.314"), RESULT.to_string()]);
    assert_eq!(ran.exit, WorkerExit::Completed);
    let ran = claude_run(quiet(), true, &[init_line("2.1.313"), RESULT.to_string()]);
    assert!(matches!(ran.exit, WorkerExit::Crashed { .. }), "{:?}", ran.exit);
}

// ------------------------------------------------------------------ round 6, item 4

#[test]
fn credential_stores_are_denied_to_the_shell_and_the_file_tools_in_the_settings() {
    let cfg = WorkerConfig { unreadable_paths: vec!["/h/.ssh".into(), "/h/.npmrc".into()], ..quiet() };
    let ran = claude_run(cfg, true, &[init_line("2.1.322"), RESULT.to_string()]);
    let s = settings(&ran.args);
    assert_eq!(strings(&s["sandbox"]["filesystem"]["denyRead"]), ["/h/.ssh", "/h/.npmrc"], "{}", ran.args);
    let rules = strings(&s["permissions"]["deny"]);
    assert!(rules.contains(&"Read(//h/.ssh/**)".to_string()) && rules.contains(&"Read(//h/.npmrc)".to_string()), "{rules:?}");
    // An empty list means no wall.
    let ran = claude_run(quiet(), true, &[init_line("2.1.322"), RESULT.to_string()]);
    let s = settings(&ran.args);
    assert!(s["sandbox"]["filesystem"].get("denyRead").is_none() && s["permissions"].get("deny").is_none(), "{}", ran.args);
}

#[test]
fn the_default_credential_list_is_the_agreed_stores_that_exist_under_home() {
    let cfg = WorkerConfig::default();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    for path in &cfg.unreadable_paths {
        assert!(path.starts_with(&home) && path.exists(), "{path:?}");
    }
    let agreed = [
        ".ssh", ".aws", ".gnupg", ".kube", ".docker/config.json", ".netrc", ".pypirc", ".npmrc", ".config/gh",
        ".config/gcloud", ".config/linear", ".azure", ".codex/auth.json", ".claude/.credentials.json",
        ".cargo/credentials.toml", "Library/Keychains",
    ];
    for want in agreed {
        assert_eq!(cfg.unreadable_paths.contains(&home.join(want)), home.join(want).exists(), "{want}");
    }
}

// ------------------------------------------------------------------ round 6, item 5

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_linked_worktree_has_the_source_refs_denied_and_a_plain_folder_does_not() {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let repo = root.path().join("repo");
    let work = root.path().join("work");
    fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a"), "a").unwrap_or_else(|e| panic!("{e}"));
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    git(&repo, &["worktree", "add", "-q", &work.display().to_string(), "-b", "nk/run"]);

    let lines = [init_line("2.1.322"), RESULT.to_string()];
    let ran = run_in(Some(&work), Runtime::Claude, quiet(), true, &lines, "");
    let denied = strings(&settings(&ran.args)["sandbox"]["filesystem"]["denyWrite"]);
    let tail: Vec<String> = denied.iter().map(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()).collect();
    assert_eq!(tail, [".git", "work", ".git"], "{denied:?}");
    let common = repo.join(".git").canonicalize().unwrap_or_default();
    // After the workspace's `.git` and its git folder comes the whole shared folder.
    assert_eq!(Path::new(&denied[2]).canonicalize().ok().as_deref(), Some(common.as_path()), "{denied:?}");

    // The repository's own folder is not a linked worktree: nothing extra is denied.
    let ran = run_in(Some(&repo), Runtime::Claude, quiet(), true, &lines, "");
    assert!(settings(&ran.args)["sandbox"]["filesystem"].get("denyWrite").is_none(), "{}", ran.args);
    // Neither is a folder with no repository.
    let ran = claude_run(quiet(), true, &lines);
    assert!(settings(&ran.args)["sandbox"]["filesystem"].get("denyWrite").is_none(), "{}", ran.args);
}

// ------------------------------------------------------------------ the TLS trust service and defaults

#[test]
fn the_tls_trust_service_switch_reaches_the_settings() {
    let lines = [init_line("2.1.322"), RESULT.to_string()];
    assert_eq!(settings(&claude_run(quiet(), true, &lines).args)["sandbox"]["enableWeakerNetworkIsolation"], true);
    let cfg = WorkerConfig { claude_tls_trust_service: false, ..quiet() };
    assert!(settings(&claude_run(cfg, true, &lines).args)["sandbox"].get("enableWeakerNetworkIsolation").is_none());
}

#[test]
fn round_six_config_defaults() {
    let cfg = WorkerConfig::default();
    assert_eq!(cfg.claude_write_sandbox, ClaudeWriteSandbox::Confined);
    assert!(cfg.discover_tool_caches && cfg.claude_tls_trust_service);
    assert!(cfg.writable_dirs.is_empty() && cfg.extra_cache_dirs.is_empty());
}

// ------------------------------------------------------------------ round 7: the same wall for Codex

#[test]
fn a_codex_writer_is_started_with_a_profile_that_hides_the_credential_stores_and_opens_the_network() {
    let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let shared = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let cfg = WorkerConfig {
        extra_cache_dirs: vec![cache.path().to_path_buf()],
        writable_dirs: vec![shared.path().to_path_buf()],
        unreadable_paths: vec!["/h/.ssh".into(), "/h/.npmrc".into()],
        ..quiet()
    };
    let ran = codex_run(cfg, true);
    assert_eq!(ran.exit, WorkerExit::Completed);
    let table = profile(&ran.args);
    assert!(table.starts_with("{\":minimal\"=\"read\",\"/\"=\"read\","), "{table}");
    // The workspace (where the fake ran), the extra folder and the cache are writable, resolved.
    for folder in [ran.dir.path(), shared.path(), cache.path()] {
        let real = folder.canonicalize().unwrap_or_default();
        assert!(table.contains(&format!("\"{}\"=\"write\"", real.display())), "{} missing from {table}", real.display());
    }
    assert!(table.contains("\"/h/.ssh\"=\"deny\"") && table.contains("\"/h/.npmrc\"=\"deny\""), "{table}");
    assert!(ran.args.contains("default_permissions=\"nk-worker\""), "{}", ran.args);
    assert!(ran.args.contains("permissions.nk-worker.network.enabled=true"), "{}", ran.args);
    assert!(ran.args.contains("approval_policy=\"never\""), "{}", ran.args);
    assert!(ran.args.contains("--strict-config"), "{}", ran.args);
    // No sandbox mode next to the profile (Codex refuses both), and no unknown-key escape.
    assert!(!ran.args.contains("sandbox_mode") && !ran.args.contains("-s\n") && !ran.args.contains("sandbox_workspace_write"), "{}", ran.args);
}

#[test]
fn a_codex_reviewer_keeps_the_read_only_sandbox_and_gets_no_profile() {
    let ran = codex_run(quiet(), false);
    assert_eq!(ran.exit, WorkerExit::Completed);
    assert!(ran.args.contains("-s\nread-only\n"), "{}", ran.args);
    assert!(!ran.args.contains("default_permissions") && !ran.args.contains("--strict-config"), "{}", ran.args);
}

#[test]
fn the_codex_profile_says_one_warning_for_a_too_wide_cache_and_leaves_it_out() {
    let cfg = WorkerConfig { extra_cache_dirs: vec!["/".into()], ..quiet() };
    let ran = codex_run(cfg, true);
    let warns = warnings(&ran.events);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(warns[0].contains("the root folder"), "{warns:?}");
    assert!(!profile(&ran.args).contains("\"/\"=\"write\""), "{}", profile(&ran.args));
}

#[test]
fn the_codex_profile_and_its_fallback_and_off_are_three_named_choices() {
    let profile_run = codex_run(quiet(), true);
    assert!(profile_run.args.contains("default_permissions") && !profile_run.args.contains("workspace-write"), "{}", profile_run.args);
    let fallback = codex_run(WorkerConfig { codex_write_sandbox: CodexWriteSandbox::WorkspaceWrite, ..quiet() }, true);
    assert!(fallback.args.contains("-s\nworkspace-write\n") && !fallback.args.contains("default_permissions"), "{}", fallback.args);
    let off = codex_run(WorkerConfig { codex_write_sandbox: CodexWriteSandbox::Off, ..quiet() }, true);
    assert!(off.args.contains("--dangerously-bypass-approvals-and-sandbox") && !off.args.contains("default_permissions"), "{}", off.args);
}

#[test]
fn a_codex_that_refuses_the_profile_is_a_crash_with_its_message_never_a_success() {
    // What `--strict-config` produces on a Codex that does not know a key.
    let after = "echo 'Error loading config.toml: unknown configuration field `permissions` in -c/--config override' >&2\nexit 1";
    let ran = run_in(None, Runtime::Codex, quiet(), true, &[], after);
    match ran.exit {
        WorkerExit::Crashed { exit_code: Some(1), detail } => assert!(detail.contains("unknown configuration field"), "{detail}"),
        other => panic!("expected a crash, got {other:?}"),
    }
}
