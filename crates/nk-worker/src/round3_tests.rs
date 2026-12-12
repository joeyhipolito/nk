//! `nk-context` round 3, items 2 and 3: what a worker inherits, and the hidden list made again for
//! every attempt.
//!
//! The environment tests run in a copy of this test program whose environment the test controls
//! (nothing but `PATH`, `HOME` and the variables the test names), because the variables a worker
//! inherits are the ones of the process that starts it. The fake program prints its environment
//! to a file; the tests read names from it and never print a value.

use crate::{ClaudeWriteSandbox, ProcessWorker, WorkerConfig, env_report};
use nk_core::{CancelToken, Event, EventKind, EventSink, FaultKind, Outcome, PhaseId, RunId, Runtime, Tier, WorkRequest, Worker};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
const CODEX_DONE: &str = r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#;

/// The marker the copy of this program is given so it knows to run the body. Its name starts with
/// `NK_`, so the rules drop it, and a report of the dropped names shows it.
const MARKER: &str = "NK_ROUND3_INNER";

/// Runs `body` in a copy of this test program that has only `PATH`, `HOME`, the marker and `vars`
/// in its environment. The copy runs only the test named `name`.
fn in_clean_child(name: &str, vars: &[(&str, &str)], body: impl FnOnce()) {
    if std::env::var_os(MARKER).is_some() {
        body();
        return;
    }
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("{e}"));
    let module = module_path!().split_once("::").map_or("", |(_, rest)| rest);
    let mut command = Command::new(exe);
    command.args(["--exact", &format!("{module}::{name}"), "--test-threads=1"]).env_clear().env(MARKER, "1");
    for keep in ["PATH", "HOME"] {
        if let Some(value) = std::env::var_os(keep) {
            command.env(keep, value);
        }
    }
    for (key, value) in vars {
        command.env(key, value);
    }
    let out = command.output().unwrap_or_else(|e| panic!("{e}"));
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "the child with its own environment failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Quiet(Mutex<u64>);

impl EventSink for Quiet {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut n = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *n += 1;
        Ok(Event { seq: *n, at_ms: 0, run: RunId::from("run_test"), phase: phase.cloned(), attempt, kind })
    }
}

/// A fake program that records its arguments and environment next to itself and ends well.
fn fake(dir: &Path, runtime: Runtime) -> PathBuf {
    let name = if runtime == Runtime::Claude { "claude" } else { "codex" };
    let path = dir.join(name);
    let last = if runtime == Runtime::Claude { RESULT.to_string() } else { format!("{CODEX_DONE}\n{RESULT}") };
    let printed: String = last.lines().map(|l| format!("echo '{l}'\n")).collect();
    let body = format!("#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' \"$@\" > \"$0.args\"\nenv > \"$0.env\"\n{printed}\n");
    fs::write(&path, body).unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
    path
}

fn quiet() -> WorkerConfig {
    WorkerConfig {
        discover_tool_caches: false,
        unreadable_paths: Vec::new(),
        claude_write_sandbox: ClaudeWriteSandbox::Off,
        ..WorkerConfig::default()
    }
}

fn request(runtime: Runtime, dir: &Path, may_write: bool) -> WorkRequest {
    WorkRequest {
        run: RunId::from("run_test"),
        phase: PhaseId::from("plan"),
        attempt: 1,
        workdir: dir.to_path_buf(),
        prompt: "do it".into(),
        runtime,
        model: String::new(),
        tier: Tier::Quick,
        timeout: Duration::from_secs(20),
        may_write,
        resume_session: None,
        skills: Vec::new(),
    }
}

/// One attempt with the worker given; returns the result and the arguments and environment the
/// fake recorded (empty when the program was not started).
fn attempt(worker: &ProcessWorker, runtime: Runtime, dir: &Path, may_write: bool) -> (Outcome<nk_core::AttemptResult>, String, String) {
    let name = if runtime == Runtime::Claude { "claude" } else { "codex" };
    let _ = fs::remove_file(dir.join(format!("{name}.args")));
    let _ = fs::remove_file(dir.join(format!("{name}.env")));
    let result = worker.run(&request(runtime, dir, may_write), &Quiet(Mutex::new(0)), &CancelToken::new());
    let args = fs::read_to_string(dir.join(format!("{name}.args"))).unwrap_or_default();
    let env = fs::read_to_string(dir.join(format!("{name}.env"))).unwrap_or_default();
    (result, args, env)
}

/// The names (not the values) in what the fake recorded.
fn names(env: &str) -> Vec<String> {
    env.lines().filter_map(|l| l.split_once('=').map(|(n, _)| n.to_string())).collect()
}

fn denied_reads(args: &str) -> Vec<String> {
    let json = args.split("--settings\n").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_default();
    let value: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
    value["sandbox"]["filesystem"]["denyRead"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

const SENSITIVE: [(&str, &str); 9] = [
    ("CREW_TOKEN", "x1"),
    ("AWS_SECRET_ACCESS_KEY", "x2"),
    ("SSH_AUTH_SOCK", "x3"),
    ("GH_TOKEN", "x4"),
    ("MY_SESSION", "x5"),
    ("DB_PASSWORD", "x6"),
    ("ANTHROPIC_API_KEY", "x7"),
    ("OPENAI_API_KEY", "x8"),
    ("CODEX_API_KEY", "x9"),
];

// ---------------------------------------------------------------------------- item 2

#[test]
fn a_claude_worker_does_not_inherit_a_sign_in_or_an_agent_but_keeps_the_rest_and_its_own_key() {
    let mut vars: Vec<(&str, &str)> = SENSITIVE.to_vec();
    vars.push(("PLAIN_VARIABLE", "p"));
    in_clean_child("a_claude_worker_does_not_inherit_a_sign_in_or_an_agent_but_keeps_the_rest_and_its_own_key", &vars, || {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let program = fake(dir.path(), Runtime::Claude);
        let worker = ProcessWorker::new(WorkerConfig { claude_program: program, ..quiet() });
        let (result, _, env) = attempt(&worker, Runtime::Claude, dir.path(), true);
        assert!(result.is_ok(), "{result:?}");
        let got = names(&env);
        for dropped in ["CREW_TOKEN", "AWS_SECRET_ACCESS_KEY", "SSH_AUTH_SOCK", "GH_TOKEN", "MY_SESSION", "DB_PASSWORD", "OPENAI_API_KEY", "CODEX_API_KEY", MARKER] {
            assert!(!got.iter().any(|n| n == dropped), "{dropped} reached the worker: {got:?}");
        }
        for kept in ["PLAIN_VARIABLE", "PATH", "HOME", "ANTHROPIC_API_KEY", "CLAUDE_CODE_DISABLE_AUTO_MEMORY", "GIT_TERMINAL_PROMPT"] {
            assert!(got.iter().any(|n| n == kept), "{kept} did not reach the worker: {got:?}");
        }
    });
}

#[test]
fn a_codex_worker_keeps_the_keys_of_its_own_runtime_only() {
    in_clean_child("a_codex_worker_keeps_the_keys_of_its_own_runtime_only", &SENSITIVE, || {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let program = fake(dir.path(), Runtime::Codex);
        let worker = ProcessWorker::new(WorkerConfig { codex_program: program, ..quiet() });
        let (result, _, env) = attempt(&worker, Runtime::Codex, dir.path(), true);
        assert!(result.is_ok(), "{result:?}");
        let got = names(&env);
        for kept in ["OPENAI_API_KEY", "CODEX_API_KEY"] {
            assert!(got.iter().any(|n| n == kept), "{kept} did not reach the worker: {got:?}");
        }
        for dropped in ["ANTHROPIC_API_KEY", "CREW_TOKEN", "GH_TOKEN", "SSH_AUTH_SOCK"] {
            assert!(!got.iter().any(|n| n == dropped), "{dropped} reached the worker: {got:?}");
        }
    });
}

#[test]
fn a_name_passed_by_exact_name_reaches_the_worker_and_a_near_name_does_not() {
    in_clean_child("a_name_passed_by_exact_name_reaches_the_worker_and_a_near_name_does_not", &[("GH_TOKEN", "a"), ("GH_TOKEN_OTHER", "b")], || {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let program = fake(dir.path(), Runtime::Claude);
        let worker = ProcessWorker::new(WorkerConfig { claude_program: program, pass_env: vec!["GH_TOKEN".into()], ..quiet() });
        let (result, _, env) = attempt(&worker, Runtime::Claude, dir.path(), false);
        assert!(result.is_ok(), "{result:?}");
        let got = names(&env);
        assert!(got.iter().any(|n| n == "GH_TOKEN"), "{got:?}");
        assert!(!got.iter().any(|n| n == "GH_TOKEN_OTHER"), "{got:?}");
    });
}

#[test]
fn the_doctors_report_names_what_is_dropped_and_what_is_let_through_and_never_a_value() {
    in_clean_child(
        "the_doctors_report_names_what_is_dropped_and_what_is_let_through_and_never_a_value",
        &[("CREW_TOKEN", "value-that-must-not-show"), ("GH_TOKEN", "another-value"), ("ANTHROPIC_API_KEY", "third-value"), ("PLAIN", "p")],
        || {
            let config = WorkerConfig { pass_env: vec!["GH_TOKEN".into()], ..quiet() };
            let report = env_report(&config, Runtime::Claude);
            // The marker the copy was started with is a dropped name too.
            assert_eq!(report.dropped, ["CREW_TOKEN", MARKER], "{report:?}");
            assert_eq!(report.let_through, ["ANTHROPIC_API_KEY", "GH_TOKEN"], "{report:?}");
            let shown = format!("{report:?}");
            assert!(!shown.contains("value-that-must-not-show") && !shown.contains("another-value") && !shown.contains("third-value"), "{shown}");
        },
    );
}

// ---------------------------------------------------------------------------- item 3

fn confined_with_home(home: &Path) -> WorkerConfig {
    WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Confined, hidden_home: Some(home.to_path_buf()), ..quiet() }
}

#[test]
fn a_file_that_appears_between_two_attempts_is_hidden_from_the_second() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    fs::create_dir_all(home.path().join(".claude")).unwrap_or_else(|e| panic!("{e}"));
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let program = fake(dir.path(), Runtime::Claude);
    let worker = ProcessWorker::new(WorkerConfig { claude_program: program, ..confined_with_home(home.path()) });
    let late = home.path().join(".claude/new-sign-in.json");
    let (first, args_first, _) = attempt(&worker, Runtime::Claude, dir.path(), false);
    assert!(first.is_ok(), "{first:?}");
    assert!(!args_first.contains("new-sign-in.json"), "{args_first}");
    fs::write(&late, "").unwrap_or_else(|e| panic!("{e}"));
    let (second, args_second, _) = attempt(&worker, Runtime::Claude, dir.path(), false);
    assert!(second.is_ok(), "{second:?}");
    assert!(denied_reads(&args_second).contains(&late.display().to_string()), "{args_second}");
}

#[test]
fn an_unlistable_program_folder_fails_the_attempt_for_a_reader_and_a_writer_without_starting_anything() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let claude = home.path().join(".claude");
    fs::create_dir_all(&claude).unwrap_or_else(|e| panic!("{e}"));
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let program = fake(dir.path(), Runtime::Claude);
    let worker = ProcessWorker::new(WorkerConfig { claude_program: program, ..confined_with_home(home.path()) });
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o000)).unwrap_or_else(|e| panic!("{e}"));
    let reader = attempt(&worker, Runtime::Claude, dir.path(), false);
    let writer = attempt(&worker, Runtime::Claude, dir.path(), true);
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
    for (who, (result, args, _)) in [("reader", reader), ("writer", writer)] {
        match result {
            Err(fault) => {
                assert_eq!(fault.kind, FaultKind::Io, "{who}");
                assert!(fault.message.contains(".claude") && fault.message.contains("not started"), "{who}: {}", fault.message);
                assert!(args.is_empty(), "{who}: the program must not be started: {args}");
            }
            // A user who can list anything (root) cannot show this case.
            Ok(_) => assert!(!args.is_empty(), "{who}"),
        }
    }
}

#[test]
fn a_path_made_readable_stays_open_to_a_read_only_worker_when_the_list_is_made_again() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    fs::create_dir_all(home.path().join(".claude")).unwrap_or_else(|e| panic!("{e}"));
    fs::write(home.path().join(".claude/history.jsonl"), "").unwrap_or_else(|e| panic!("{e}"));
    fs::write(home.path().join(".claude/settings.json"), "").unwrap_or_else(|e| panic!("{e}"));
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let program = fake(dir.path(), Runtime::Claude);
    let opened = home.path().join(".claude/history.jsonl");
    let config = WorkerConfig { claude_program: program, readable_paths: vec![opened.clone()], ..confined_with_home(home.path()) };
    let (result, args, _) = attempt(&ProcessWorker::new(config), Runtime::Claude, dir.path(), false);
    assert!(result.is_ok(), "{result:?}");
    let hidden = denied_reads(&args);
    assert!(!hidden.contains(&opened.display().to_string()), "{hidden:?}");
    assert!(hidden.contains(&home.path().join(".claude/settings.json").display().to_string()), "{hidden:?}");
}

#[test]
fn a_config_without_a_home_to_list_uses_its_list_as_it_stands() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let program = fake(dir.path(), Runtime::Claude);
    let config = WorkerConfig {
        claude_program: program,
        claude_write_sandbox: ClaudeWriteSandbox::Confined,
        unreadable_paths: vec![PathBuf::from("/h/.ssh")],
        ..quiet()
    };
    let (result, args, _) = attempt(&ProcessWorker::new(config), Runtime::Claude, dir.path(), false);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(denied_reads(&args), ["/h/.ssh"]);
}
