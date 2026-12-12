//! `nk-context` round 2, items 9, 12 and 13: what every worker is started with, through the real
//! spawn path.
//!
//! - item 12: every `claude` the engine starts has the person's memory turned off;
//! - item 13: a read-only worker (a reviewer, the planner) cannot read the sign-in paths a writer
//!   cannot, and the default list holds the new paths;
//! - item 9: a model whose name contains `fable` is refused, whoever asks.
//!
//! The programs are fake scripts that record their arguments and their environment.
//!
//! Round 3 changed one test here: the list no longer leaves `history.jsonl`, `settings.json` and
//! `config.toml` open. Everything directly under `~/.claude` and `~/.codex` is hidden except a
//! short keep list.

use crate::confine::default_unreadable;
use crate::{ClaudeWriteSandbox, ProcessWorker, WorkerConfig};
use nk_core::{CancelToken, Event, EventKind, EventSink, Fault, FaultKind, Outcome, PhaseId, RunId, Runtime, Tier, WorkRequest, Worker, WorkerExit};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

/// The variable that turns off Claude Code's per-repository memory.
const SWITCH: &str = "CLAUDE_CODE_DISABLE_AUTO_MEMORY";

/// Runs `body` in a copy of this test program that does not have the memory switch in its own
/// environment. A person's Claude Code session may have it set already, and then a test that
/// looks for it in a child's environment proves nothing: it would be inherited, not set. The
/// copy runs only the test named `name` (its path in this crate).
fn without_the_switch_inherited(name: &str, body: impl FnOnce()) {
    if std::env::var_os("NK_ROUND2_INNER").is_some() {
        body();
        return;
    }
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("{e}"));
    let module = module_path!().split_once("::").map_or("", |(_, rest)| rest);
    let out = Command::new(exe)
        .args(["--exact", &format!("{module}::{name}"), "--test-threads=1"])
        .env_remove(SWITCH)
        .env("NK_ROUND2_INNER", "1")
        .output()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "the copy without the switch failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A sink that keeps nothing: these tests look at the command line, not at the events.
struct Quiet(Mutex<u64>);

impl EventSink for Quiet {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut n = self.0.lock().map_err(|_| Fault::internal("poisoned"))?;
        *n += 1;
        Ok(Event { seq: *n, at_ms: 0, run: RunId::from("run_test"), phase: phase.cloned(), attempt, kind })
    }
}

const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s","model":"m","claude_code_version":"2.1.322"}"#;
const CODEX_DONE: &str = r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#;

/// A fake program: it records its arguments (`<name>.args`) and its environment (`<name>.env`),
/// prints `lines` and exits 0.
fn fake(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let printed: String = lines.iter().map(|l| format!("echo '{l}'\n")).collect();
    let body = format!("#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' \"$@\" > \"$0.args\"\nenv > \"$0.env\"\n{printed}\n");
    fs::write(&path, body).unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
    path
}

/// A config that looks nothing up on this computer: no cache discovery, no hidden paths unless
/// a test names some, and Claude's write sandbox off so the fake needs no `init` line.
fn quiet() -> WorkerConfig {
    WorkerConfig {
        discover_tool_caches: false,
        unreadable_paths: Vec::new(),
        claude_write_sandbox: ClaudeWriteSandbox::Off,
        ..WorkerConfig::default()
    }
}

fn request(runtime: Runtime, dir: &Path, may_write: bool, model: &str) -> WorkRequest {
    WorkRequest {
        run: RunId::from("run_test"),
        phase: PhaseId::from("plan"),
        attempt: 1,
        workdir: dir.to_path_buf(),
        prompt: "do it".into(),
        runtime,
        model: model.into(),
        tier: Tier::Quick,
        timeout: Duration::from_secs(20),
        may_write,
        resume_session: None,
        skills: Vec::new(),
    }
}

/// What a run left behind: the result, and the arguments and environment the fake recorded.
struct Ran {
    result: Outcome<nk_core::AttemptResult>,
    args: String,
    env: String,
}

/// Runs one attempt of `runtime` against a fake program that prints `lines`.
fn run_with(runtime: Runtime, cfg: WorkerConfig, may_write: bool, model: &str, lines: &[&str]) -> Ran {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let name = if runtime == Runtime::Claude { "claude" } else { "codex" };
    let program = fake(dir.path(), name, lines);
    let cfg = WorkerConfig { claude_program: program.clone(), codex_program: program, ..cfg };
    let result = ProcessWorker::new(cfg).run(&request(runtime, dir.path(), may_write, model), &Quiet(Mutex::new(0)), &CancelToken::new());
    let args = fs::read_to_string(dir.path().join(format!("{name}.args"))).unwrap_or_default();
    let env = fs::read_to_string(dir.path().join(format!("{name}.env"))).unwrap_or_default();
    Ran { result, args, env }
}

fn run(runtime: Runtime, cfg: WorkerConfig, may_write: bool, model: &str) -> Ran {
    let lines: &[&str] = if runtime == Runtime::Claude { &[RESULT] } else { &[CODEX_DONE, RESULT] };
    run_with(runtime, cfg, may_write, model, lines)
}

fn settings(args: &str) -> serde_json::Value {
    let json = args.split("--settings\n").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_default();
    serde_json::from_str(json).unwrap_or(serde_json::Value::Null)
}

fn strings(v: &serde_json::Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

// ------------------------------------------------------------------------ item 12

#[test]
fn every_claude_worker_is_started_with_the_persons_memory_turned_off() {
    without_the_switch_inherited("every_claude_worker_is_started_with_the_persons_memory_turned_off", || {
        // A writer, a read-only worker, and the planner's shape (read-only, a model named, the
        // cheapest tier): all go through the one call that starts a program.
        let writer = run(Runtime::Claude, quiet(), true, "");
        let reader = run(Runtime::Claude, quiet(), false, "");
        let planner = run(Runtime::Claude, quiet(), false, "haiku");
        for (who, ran) in [("writer", &writer), ("read-only worker", &reader), ("planner", &planner)] {
            assert!(ran.result.is_ok(), "{who}: {:?}", ran.result);
            assert!(ran.env.lines().any(|l| l == format!("{SWITCH}=1")), "{who} did not get {SWITCH}=1 in its environment:\n{}", ran.env);
        }
    });
}

#[test]
fn a_confined_claude_writer_gets_the_switch_too() {
    without_the_switch_inherited("a_confined_claude_writer_gets_the_switch_too", || {
        let cfg = WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Confined, ..quiet() };
        let ran = run_with(Runtime::Claude, cfg, true, "", &[INIT, RESULT]);
        assert_eq!(ran.result.map(|r| r.exit).ok(), Some(WorkerExit::Completed));
        assert!(ran.env.lines().any(|l| l == format!("{SWITCH}=1")), "{}", ran.env);
    });
}

#[test]
fn a_switch_the_person_set_to_something_else_is_overridden() {
    // The engine's value wins over whatever the process inherited.
    let ran = run(Runtime::Claude, quiet(), true, "");
    assert_eq!(ran.env.lines().filter(|l| l.starts_with(&format!("{SWITCH}="))).collect::<Vec<_>>(), [format!("{SWITCH}=1")], "{}", ran.env);
}

// ------------------------------------------------------------------------ item 13

#[test]
fn the_default_hidden_list_holds_the_new_sign_in_and_memory_paths_that_exist() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let h = home.path();
    let dirs = [
        ".alluka/secrets",
        ".claude/projects",
        ".codex/sessions",
        ".config/crew",
        ".ssh",
        // On the keep list: the person's skills of the same programs.
        ".claude/skills",
        ".codex/skills",
    ];
    for dir in dirs {
        fs::create_dir_all(h.join(dir)).unwrap_or_else(|e| panic!("{e}"));
    }
    let files = [
        // A sign-in file directly under `.claude` and `.codex`.
        ".claude/mcp-needs-auth-cache.json",
        ".claude/daemon-auth-status.json",
        ".codex/mcp-oauth-locks",
        ".codex/some-refresh-token.json",
        ".codex/auth.json",
        // Round 3: past prompts, settings and whatever else is there are hidden too (round 2 left
        // these three open; the list now hides everything outside the keep list).
        ".claude/settings.json",
        ".codex/config.toml",
        ".claude/history.jsonl",
        // On the keep list.
        ".claude/CLAUDE.md",
    ];
    for file in files {
        fs::write(h.join(file), "").unwrap_or_else(|e| panic!("{e}"));
    }
    let got: Vec<PathBuf> = default_unreadable(Some(h));
    let has = |rel: &str| got.contains(&h.join(rel));
    for hidden in [
        ".alluka/secrets",
        ".claude/projects",
        ".codex/sessions",
        ".config/crew",
        ".claude/mcp-needs-auth-cache.json",
        ".claude/daemon-auth-status.json",
        ".codex/mcp-oauth-locks",
        ".codex/some-refresh-token.json",
        ".codex/auth.json",
        ".ssh",
        ".claude/settings.json",
        ".codex/config.toml",
        ".claude/history.jsonl",
    ] {
        assert!(has(hidden), "{hidden} should be hidden: {got:?}");
    }
    for open in [".claude/skills", ".codex/skills", ".claude/CLAUDE.md"] {
        assert!(!has(open), "{open} is on the keep list: {got:?}");
    }
    // A path that does not exist is not listed.
    assert!(!has(".alluka/secrets.env") && !has(".claude.json"), "{got:?}");
    let mut sorted = got.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), got.len(), "each path once: {got:?}");
}

#[test]
fn a_sign_in_file_that_cannot_be_opened_is_still_listed_so_the_list_never_opens_one() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let h = home.path();
    fs::create_dir_all(h.join(".codex")).unwrap_or_else(|e| panic!("{e}"));
    let secret = h.join(".codex/refresh-token");
    fs::write(&secret, "not a secret").unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap_or_else(|e| panic!("{e}"));
    let got = default_unreadable(Some(h));
    assert!(got.contains(&secret), "{got:?}");
}

const HIDDEN: [&str; 3] = ["/h/.ssh", "/h/.claude/projects", "/h/.config/crew"];

fn with_hidden() -> WorkerConfig {
    WorkerConfig { unreadable_paths: HIDDEN.iter().map(PathBuf::from).collect(), claude_write_sandbox: ClaudeWriteSandbox::Confined, ..quiet() }
}

#[test]
fn a_read_only_claude_worker_cannot_read_what_a_writer_cannot() {
    let ran = run(Runtime::Claude, with_hidden(), false, "");
    assert!(ran.result.is_ok(), "{:?}", ran.result);
    let s = settings(&ran.args);
    assert_eq!(strings(&s["sandbox"]["filesystem"]["denyRead"]), HIDDEN, "{}", ran.args);
    let rules = strings(&s["permissions"]["deny"]);
    for path in HIDDEN {
        assert!(rules.contains(&format!("Read(/{path})")) && rules.contains(&format!("Read(/{path}/**)")), "{rules:?}");
    }
    // Its shell commands run in the sandbox, which fails closed, but are still held to the
    // short allow-list: the sandbox must not let them through unasked.
    assert_eq!(s["sandbox"]["enabled"], true, "{}", ran.args);
    assert_eq!(s["sandbox"]["failIfUnavailable"], true, "{}", ran.args);
    assert_eq!(s["sandbox"]["autoAllowBashIfSandboxed"], false, "{}", ran.args);
    assert_eq!(s["sandbox"]["allowUnsandboxedCommands"], false, "{}", ran.args);
    // It still cannot write, and is still told to ask for nothing.
    assert!(ran.args.contains("--permission-mode\ndontAsk\n"), "{}", ran.args);
    assert!(!ran.args.contains("bypass"), "{}", ran.args);
    // The variadic allow-list stays the last thing on the line.
    let lines: Vec<&str> = ran.args.lines().collect();
    let at = lines.iter().position(|l| *l == "--allowedTools").unwrap_or(0);
    assert!(lines[at + 1..].iter().all(|l| !l.starts_with("--")), "{lines:?}");
}

#[test]
fn a_read_only_claude_worker_gets_the_same_list_as_the_writer_of_the_same_config() {
    let reader = settings(&run(Runtime::Claude, with_hidden(), false, "").args);
    let writer = settings(&run_with(Runtime::Claude, with_hidden(), true, "", &[INIT, RESULT]).args);
    assert_ne!(reader, serde_json::Value::Null);
    assert_eq!(reader["sandbox"]["filesystem"]["denyRead"], writer["sandbox"]["filesystem"]["denyRead"]);
    assert_eq!(reader["permissions"]["deny"], writer["permissions"]["deny"]);
}

#[test]
fn a_path_made_readable_is_not_hidden_from_a_read_only_worker_either() {
    // `--readable` takes a path off the list in the config (nk-cli's `sandbox::apply`); the list
    // is one for every worker, so the read-only worker's wall lacks it too.
    let mut cfg = with_hidden();
    cfg.unreadable_paths.retain(|p| p != Path::new("/h/.claude/projects"));
    let s = settings(&run(Runtime::Claude, cfg, false, "").args);
    assert_eq!(strings(&s["sandbox"]["filesystem"]["denyRead"]), ["/h/.ssh", "/h/.config/crew"]);
    let rules = strings(&s["permissions"]["deny"]);
    assert!(!rules.iter().any(|r| r.contains(".claude/projects")), "{rules:?}");
}

#[test]
fn no_list_or_no_confinement_means_no_wall_for_a_read_only_worker() {
    // An empty list: nothing to hide.
    let ran = run(Runtime::Claude, WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Confined, ..quiet() }, false, "");
    assert!(!ran.args.contains("--settings"), "{}", ran.args);
    // The person turned the sandbox off: workers are not walled in.
    let off = WorkerConfig { unreadable_paths: HIDDEN.iter().map(PathBuf::from).collect(), claude_write_sandbox: ClaudeWriteSandbox::Off, ..quiet() };
    let ran = run(Runtime::Claude, off, false, "");
    assert!(!ran.args.contains("--settings"), "{}", ran.args);
}

#[test]
fn a_read_only_codex_worker_gets_a_profile_with_nothing_writable_and_the_same_hidden_list() {
    let ran = run(Runtime::Codex, with_hidden(), false, "");
    assert!(ran.result.is_ok(), "{:?}", ran.result);
    assert!(ran.args.contains("default_permissions=\"nk-worker\"") && ran.args.contains("--strict-config"), "{}", ran.args);
    let table = ran.args.lines().find_map(|l| l.strip_prefix("permissions.nk-worker.filesystem=")).unwrap_or_default().to_string();
    for path in HIDDEN {
        assert!(table.contains(&format!("\"{path}\"=\"deny\"")), "{table}");
    }
    assert!(!table.contains("\"write\""), "a read-only worker may write nothing: {table}");
    // No sandbox mode next to a profile, and no network the writers' profile turns on.
    assert!(!ran.args.contains("-s\n") && !ran.args.contains("sandbox_mode") && !ran.args.contains("network.enabled"), "{}", ran.args);
}

#[test]
fn a_read_only_codex_worker_is_unchanged_without_a_list_or_in_the_older_sandboxes() {
    let plain = run(Runtime::Codex, quiet(), false, "");
    assert!(plain.args.contains("-s\nread-only\n") && !plain.args.contains("default_permissions"), "{}", plain.args);
    let fallback = WorkerConfig { codex_write_sandbox: crate::CodexWriteSandbox::WorkspaceWrite, ..with_hidden() };
    let ran = run(Runtime::Codex, fallback, false, "");
    assert!(ran.args.contains("-s\nread-only\n") && !ran.args.contains("default_permissions"), "that sandbox cannot hide files: {}", ran.args);
}

// ------------------------------------------------------------------------- item 9

fn refused(ran: &Ran) -> bool {
    matches!(&ran.result, Err(fault) if fault.kind == FaultKind::Invalid && fault.message.to_lowercase().contains("fable"))
}

#[test]
fn a_model_whose_name_contains_fable_is_refused_before_anything_starts() {
    for model in ["claude-fable-5-2", "Fable", "my-FABLE-thing"] {
        for runtime in [Runtime::Claude, Runtime::Codex] {
            let ran = run(runtime, quiet(), true, model);
            assert!(refused(&ran), "{runtime:?} {model}: {:?}", ran.result);
            assert!(ran.args.is_empty(), "the program must not be started: {}", ran.args);
        }
    }
}

#[test]
fn a_model_table_that_names_fable_is_refused_too() {
    let mut cfg = quiet();
    cfg.set_model(Runtime::Claude, Tier::Quick, "claude-fable-5-2");
    let ran = run(Runtime::Claude, cfg, false, "");
    assert!(refused(&ran), "{:?}", ran.result);
    assert!(ran.args.is_empty(), "{}", ran.args);
}

#[test]
fn the_refusal_says_in_plain_words_which_model_and_why() {
    let ran = run(Runtime::Claude, quiet(), true, "claude-fable-5-2");
    let message = ran.result.err().map(|f| f.message).unwrap_or_default();
    assert!(message.contains("claude-fable-5-2") && message.contains("not allowed"), "{message}");
}

#[test]
fn other_models_are_not_refused() {
    let ran = run(Runtime::Claude, quiet(), true, "opus");
    assert!(ran.result.is_ok(), "{:?}", ran.result);
}
