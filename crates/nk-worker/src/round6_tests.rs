//! Round 6 (the fifth outside review): nothing a redactor should take out gets past it, and a
//! hidden path that does not exist yet is resolved as far as it exists. (Round 7 moved the
//! shortest value that is taken out from four characters to eight: see `round7_tests.rs`.)
//!
//! The tests that need a variable in the worker's own environment run in a copy of this test program
//! whose environment the test controls (as round 3's do), because the redactor reads the process's
//! own variables. The fake program is written with the secret inside its script, since the worker
//! does not hand the program the variable.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::redact::Redactor;
use crate::{ClaudeWriteSandbox, ProcessWorker, WorkerConfig};
use nk_core::{CancelToken, Event, EventKind, EventSink, Outcome, PhaseId, RunId, Runtime, Tier, WorkRequest, WorkerExit};
use nk_core::Worker;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

/// The marker the copy of this program is given so it knows to run the body. Its name starts with
/// `NK_`, so the environment rule drops it.
const MARKER: &str = "NK_ROUND6_INNER";

/// Runs `body` in a copy of this test program that has only `PATH`, `HOME`, the marker and `vars`
/// in its environment. The copy runs only the test named `name`.
fn in_clean_child(name: &str, vars: &[(&str, &str)], body: impl FnOnce()) {
    if std::env::var_os(MARKER).is_some() {
        body();
        return;
    }
    let exe = std::env::current_exe().unwrap();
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
    let out = command.output().unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "the child with its own environment failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Keeps every event, so a test can look at all of what an attempt wrote to the log.
struct Collect(Mutex<Vec<Event>>);

impl EventSink for Collect {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let event = Event { seq: all.len() as u64 + 1, at_ms: 0, run: RunId::from("run_test"), phase: phase.cloned(), attempt, kind };
        all.push(event.clone());
        Ok(event)
    }
}

fn os(items: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    items.iter().map(|(a, b)| (OsString::from(a), OsString::from(b))).collect()
}

/// A 300-character value in which no two windows of 20 characters are alike.
fn long_token() -> String {
    (0..300).map(|i| char::from(b'a' + u8::try_from((i * 7 + i / 26) % 26).unwrap())).collect::<String>() + "-end"
}

fn request(dir: &Path) -> WorkRequest {
    WorkRequest {
        run: RunId::from("run_test"),
        phase: PhaseId::from("plan"),
        attempt: 1,
        workdir: dir.to_path_buf(),
        prompt: "do it".into(),
        runtime: Runtime::Claude,
        model: String::new(),
        tier: Tier::Quick,
        timeout: Duration::from_secs(20),
        may_write: true,
        resume_session: None,
        skills: Vec::new(),
    }
}

fn unwalled() -> WorkerConfig {
    WorkerConfig { discover_tool_caches: false, unreadable_paths: Vec::new(), claude_write_sandbox: ClaudeWriteSandbox::Off, ..WorkerConfig::default() }
}

/// A fake `claude` that prints `lines` (one JSON object each) and exits with `code`.
fn fake_claude(dir: &Path, lines: &[String], code: i32) -> PathBuf {
    let path = dir.join("claude");
    let printed: String = lines.iter().map(|l| format!("printf '%s\\n' '{l}'\n")).collect();
    fs::write(&path, format!("#!/bin/sh\ncat > /dev/null\n{printed}exit {code}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Whether any window of `needle`'s first `width` characters, taken at the start, is in `haystack`.
fn shows_the_start_of(haystack: &str, needle: &str, width: usize) -> bool {
    haystack.contains(&needle[..width])
}

// ------------------------------------------------------------------ cleaned before cut short

#[test]
fn a_long_value_in_a_tool_call_is_taken_out_before_the_summary_is_cut_short() {
    let token = long_token();
    in_clean_child("a_long_value_in_a_tool_call_is_taken_out_before_the_summary_is_cut_short", &[("DEPLOY_TOKEN", &token)], || {
        let dir = tempfile::tempdir().unwrap();
        let command = format!("echo {} {token}", "A".repeat(150));
        let lines = [
            r#"{"type":"system","subtype":"init","claude_code_version":"2.1.322"}"#.to_string(),
            format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"{command}"}}}}]}}}}"#),
            format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{} {token}"}}]}}}}"#, "B".repeat(1990)),
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#.to_string(),
        ];
        let worker = ProcessWorker::new(WorkerConfig { claude_program: fake_claude(dir.path(), &lines, 0), ..unwalled() });
        let sink = Collect(Mutex::new(Vec::new()));
        let result = worker.run(&request(dir.path()), &sink, &CancelToken::new()).unwrap();
        let log = serde_json::to_string(&sink.0.lock().unwrap().clone()).unwrap();
        assert!(!shows_the_start_of(&log, &token, 20), "a piece of the token reached the log: {log}");
        assert!(!shows_the_start_of(&result.final_text, &token, 20));
        assert!(log.contains("[redacted]"), "{log}");
    });
}

#[test]
fn a_providers_failure_words_are_cleaned_in_the_attempts_result() {
    let token = long_token();
    in_clean_child("a_providers_failure_words_are_cleaned_in_the_attempts_result", &[("DEPLOY_TOKEN", &token)], || {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            r#"{"type":"system","subtype":"init","claude_code_version":"2.1.322"}"#.to_string(),
            format!(r#"{{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["the key {token} was refused"]}}"#),
        ];
        let worker = ProcessWorker::new(WorkerConfig { claude_program: fake_claude(dir.path(), &lines, 1), ..unwalled() });
        let sink = Collect(Mutex::new(Vec::new()));
        let result = worker.run(&request(dir.path()), &sink, &CancelToken::new()).unwrap();
        match result.exit {
            WorkerExit::Crashed { detail, .. } => {
                assert!(detail.contains("was refused"), "the reason is still given: {detail}");
                assert!(!shows_the_start_of(&detail, &token, 20), "the value is in the crash message: {detail}");
            }
            other => panic!("unexpected {other:?}"),
        }
    });
}

// ------------------------------------------------------------------ what is taken out

#[test]
fn a_value_dropped_by_name_is_taken_out_from_eight_characters_and_a_shorter_one_is_left() {
    let vars = os(&[("DEPLOY_TOKEN", "ab12cd34"), ("OTHER_TOKEN", "xy9z123"), ("PATH", "/bin")]);
    let r = Redactor::for_worker(vars, Runtime::Claude, &[]);
    assert_eq!(r.text("a ab12cd34 b xy9z123 c"), "a [redacted] b xy9z123 c");
}

#[test]
fn a_value_dropped_for_holding_an_address_is_taken_out_whole_and_its_password_alone_from_eight_characters() {
    let vars = os(&[("DATABASE_URL", "postgres://app:hunter2pw@db.internal/app"), ("CACHE", "redis://:pw9@cache/0"), ("PATH", "/bin")]);
    let r = Redactor::for_worker(vars, Runtime::Claude, &[]);
    let shown = r.text("url postgres://app:hunter2pw@db.internal/app; the password hunter2pw alone; user app; cache redis://:pw9@cache/0; pw9 alone");
    assert!(!shown.contains("hunter2pw") && !shown.contains("db.internal") && !shown.contains("cache/0"), "{shown}");
    assert!(shown.contains("user app"), "an ordinary word that is part of the address stays: {shown}");
    assert!(shown.contains("pw9 alone"), "a password shorter than eight characters that stands alone is left: {shown}");
}

#[test]
fn a_printed_address_with_a_secret_query_name_has_its_value_masked_whether_or_not_a_variable_held_it() {
    let r = Redactor::for_worker(os(&[("PATH", "/bin")]), Runtime::Claude, &[]);
    let shown = r.text("GET https://api.example/v1?page=2&api_key=abc123xyz&x=1 and https://h/p?token=t0k3n#top");
    assert_eq!(shown, "GET https://api.example/v1?page=2&api_key=[redacted]&x=1 and https://h/p?token=[redacted]#top");
    assert_eq!(r.text("https://h/x?sort=up&page=3"), "https://h/x?sort=up&page=3", "an ordinary query is left");
}

// ------------------------------------------------------------------ a hidden path not there yet

fn home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

fn walled(home: &Path, hidden: Vec<PathBuf>) -> WorkerConfig {
    WorkerConfig { hidden_home: Some(home.to_path_buf()), unreadable_paths: hidden, discover_tool_caches: false, ..WorkerConfig::default() }
}

#[test]
fn a_hidden_file_that_is_not_there_yet_under_a_link_is_hidden_under_both_spellings() {
    let (_keep, h) = home();
    fs::create_dir_all(h.join("project/data")).unwrap();
    std::os::unix::fs::symlink(h.join("project/data"), h.join("project/link")).unwrap();
    let wanted = h.join("project/link/new-token");
    let list = walled(&h, vec![wanted.clone()]).hidden_for(None).unwrap();
    assert!(list.contains(&wanted), "{list:?}");
    assert!(list.contains(&h.join("project/data/new-token")), "the real spelling is hidden too, before the file exists: {list:?}");
    // The file appears during an attempt: the list made for it is the same two spellings.
    fs::write(h.join("project/data/new-token"), "x").unwrap();
    let later = walled(&h, vec![wanted.clone()]).hidden_for(None).unwrap();
    assert!(later.contains(&wanted) && later.contains(&h.join("project/data/new-token")), "{later:?}");
}

#[test]
fn a_hidden_path_with_nothing_of_it_there_is_written_as_given_only() {
    let (_keep, h) = home();
    let wanted = h.join("nothing/here/yet");
    let list = walled(&h, vec![wanted.clone()]).hidden_for(None).unwrap();
    assert!(list.contains(&wanted));
    assert_eq!(list.iter().filter(|p| p.ends_with("nothing/here/yet")).count(), 1, "{list:?}");
}
