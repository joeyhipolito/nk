//! Round 7 (the sixth outside review): no raw piece of a line that was cut before it was cleaned,
//! a value split across two pieces of what the worker said, a short value left alone, and `..` in
//! a hidden path.
//!
//! The tests that need a variable in the worker's own environment run in a copy of this test program
//! whose environment the test controls (as round 3's and round 6's do), because the redactor reads
//! the process's own variables. The fake program is written with the text inside its script.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::{ClaudeWriteSandbox, ProcessWorker, WorkerConfig};
use nk_core::{CancelToken, Event, EventKind, EventSink, Outcome, PhaseId, RunId, Runtime, Tier, WorkRequest, Worker};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

/// The marker the copy of this program is given so it knows to run the body. Its name starts with
/// `NK_`, so the environment rule drops it.
const MARKER: &str = "NK_ROUND7_INNER";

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

impl Collect {
    /// Everything the attempt wrote, as one piece of text.
    fn written(&self) -> String {
        serde_json::to_string(&self.0.lock().unwrap().clone()).unwrap()
    }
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
        timeout: Duration::from_secs(60),
        may_write: true,
        resume_session: None,
        skills: Vec::new(),
    }
}

fn unwalled() -> WorkerConfig {
    WorkerConfig { discover_tool_caches: false, unreadable_paths: Vec::new(), claude_write_sandbox: ClaudeWriteSandbox::Off, ..WorkerConfig::default() }
}

fn write_program(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("claude");
    fs::write(&path, format!("#!/bin/sh\ncat > /dev/null\n{body}")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A fake `claude` that prints `lines` (one JSON object each) and exits 0.
fn fake_claude(dir: &Path, lines: &[String]) -> PathBuf {
    let printed: String = lines.iter().map(|l| format!("printf '%s\\n' '{l}'\n")).collect();
    write_program(dir, &format!("{printed}exit 0\n"))
}

fn text_block(text: &str) -> String {
    format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}}]}}}}"#)
}

const INIT: &str = r#"{"type":"system","subtype":"init","claude_code_version":"2.1.322"}"#;
const DONE: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;

// ------------------------------------------------- no raw piece of a line that was cut short

#[test]
fn an_oversized_line_of_the_providers_output_leaves_none_of_its_text_in_the_log_only_its_length() {
    let dir = tempfile::tempdir().unwrap();
    // One line of 4.3 million bytes (over the 4 MiB the reader keeps) that starts with words a
    // redactor could have to take out, then the next line, which is read as usual.
    let body = format!(
        "printf '%s\\n' '{INIT}'\nprintf '%s' 'THE-START-OF-A-LONG-LINE-with-a-dropped-value-0123456789 '\nhead -c 4300000 /dev/zero | tr '\\0' 'q'\nprintf '\\n'\nprintf '%s\\n' '{DONE}'\nexit 0\n"
    );
    let worker = ProcessWorker::new(WorkerConfig { claude_program: write_program(dir.path(), &body), ..unwalled() });
    let sink = Collect(Mutex::new(Vec::new()));
    worker.run(&request(dir.path()), &sink, &CancelToken::new()).unwrap();
    let log = sink.written();
    assert!(!log.contains("THE-START") && !log.contains("dropped-value") && !log.contains("qqqq"), "a piece of the line is in the log: {}", &log[..log.len().min(400)]);
    assert!(log.contains("a line of 4300") && log.contains("too long to keep"), "the log says how long the line was: {}", &log[..log.len().min(400)]);
}

// --------------------------------------------------------- a value split across two pieces

#[test]
fn a_value_the_worker_said_in_two_text_blocks_is_taken_out_of_both() {
    let secret = "tok-0123456789abcdef0123";
    in_clean_child("a_value_the_worker_said_in_two_text_blocks_is_taken_out_of_both", &[("DEPLOY_TOKEN", secret)], || {
        let dir = tempfile::tempdir().unwrap();
        let lines = [INIT.to_string(), text_block("The key is tok-0123456789ab"), text_block("cdef0123, as promised"), DONE.to_string()];
        let worker = ProcessWorker::new(WorkerConfig { claude_program: fake_claude(dir.path(), &lines), ..unwalled() });
        let sink = Collect(Mutex::new(Vec::new()));
        worker.run(&request(dir.path()), &sink, &CancelToken::new()).unwrap();
        let log = sink.written();
        assert!(!log.contains("cdef0123") && !log.contains("tok-0123"), "a piece of the value is in the log: {log}");
        assert!(log.contains("The key is [redacted]") && log.contains("[redacted], as promised"), "{log}");
    });
}

#[test]
fn a_short_value_in_the_parents_environment_does_not_change_what_the_worker_says() {
    // A parent variable that holds `plan` must not change every "plan" of a worker's reply, which
    // goes on to the planner.
    in_clean_child("a_short_value_in_the_parents_environment_does_not_change_what_the_worker_says", &[("NK_NOTE", "plan")], || {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            INIT.to_string(),
            text_block("the plan has a plan step"),
            r#"{"type":"result","subtype":"success","is_error":false,"result":"the plan is done"}"#.to_string(),
        ];
        let worker = ProcessWorker::new(WorkerConfig { claude_program: fake_claude(dir.path(), &lines), ..unwalled() });
        let sink = Collect(Mutex::new(Vec::new()));
        let result = worker.run(&request(dir.path()), &sink, &CancelToken::new()).unwrap();
        assert_eq!(result.final_text, "the plan is done");
        assert!(sink.written().contains("the plan has a plan step"), "{}", sink.written());
    });
}

// ------------------------------------------------------------------- `..` in a hidden path

fn home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

fn walled(home: &Path, hidden: Vec<PathBuf>) -> WorkerConfig {
    WorkerConfig { hidden_home: Some(home.to_path_buf()), unreadable_paths: hidden, discover_tool_caches: false, ..WorkerConfig::default() }
}

#[test]
fn a_hidden_path_with_dots_in_it_is_made_whole_first_also_when_the_folder_in_it_is_made_after_the_list() {
    let (_keep, h) = home();
    fs::create_dir_all(h.join("project")).unwrap();
    let wanted = h.join("project/not-yet/../token");
    let list = walled(&h, vec![wanted.clone()]).hidden_for(None).unwrap();
    assert!(list.contains(&h.join("project/token")), "`not-yet/..` is nothing, so the file is project/token: {list:?}");
    assert!(!list.iter().any(|p| p.components().any(|c| c.as_os_str() == "..")), "no path with dots is left on the list: {list:?}");
    assert!(!list.contains(&h.join("project/not-yet")), "{list:?}");
    // `not-yet` and then the file are made after the worker's list was: the list made for the
    // next attempt is the same, and the file is on it.
    fs::create_dir_all(h.join("project/not-yet")).unwrap();
    fs::write(h.join("project/token"), "x").unwrap();
    let later = walled(&h, vec![wanted]).hidden_for(None).unwrap();
    assert!(later.contains(&h.join("project/token")), "{later:?}");
}

#[test]
fn dots_in_a_path_that_exists_and_a_dot_in_the_middle_are_put_right_too() {
    let (_keep, h) = home();
    fs::create_dir_all(h.join("project/data")).unwrap();
    let list = walled(&h, vec![h.join("project/data/../secret"), h.join("project/./other")]).hidden_for(None).unwrap();
    assert!(list.contains(&h.join("project/secret")) && list.contains(&h.join("project/other")), "{list:?}");
}

#[test]
fn a_dotted_path_through_a_link_is_hidden_as_the_real_path_and_as_the_words_say() {
    let (_keep, h) = home();
    fs::create_dir_all(h.join("project/data")).unwrap();
    std::os::unix::fs::symlink(h.join("project/data"), h.join("project/link")).unwrap();
    let list = walled(&h, vec![h.join("project/link/gone/../token")]).hidden_for(None).unwrap();
    assert!(list.contains(&h.join("project/data/token")), "the real spelling: {list:?}");
    assert!(list.contains(&h.join("project/link/token")), "the spelling through the link: {list:?}");
}

#[test]
fn a_path_that_is_not_whole_is_still_a_failure_and_a_clean_path_is_left_as_it_was() {
    let (_keep, h) = home();
    let fault = walled(&h, vec![PathBuf::from("../token")]).hidden_for(None).unwrap_err();
    assert!(fault.message.contains("not a whole path"), "{}", fault.message);
    let plain = h.join("plain/file");
    assert!(walled(&h, vec![plain.clone()]).hidden_for(None).unwrap().contains(&plain));
}
