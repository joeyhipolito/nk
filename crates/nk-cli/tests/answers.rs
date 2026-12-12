//! `nk answers`: the answer records of the state file `nk serve` uses, as JSON lines, oldest first.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::{Command, Output};

const NK: &str = env!("CARGO_BIN_EXE_nk");

/// A settings file naming `state`, in a folder of its own.
fn settings(dir: &Path, state: &Path) -> std::path::PathBuf {
    let file = dir.join("serve.json");
    std::fs::write(&file, format!(r#"{{"agent": "nk", "nika_program": "/bin/true", "state_file": "{}"}}"#, state.display())).unwrap();
    file
}

fn nk(dir: &Path, args: &[&str]) -> Output {
    Command::new(NK).args(args).env("HOME", dir).env_remove("NK_SERVE_CONFIG").output().unwrap()
}

fn record(question: &str, asked_at: u64) -> serde_json::Value {
    serde_json::json!({ "question": question, "task": "task_1", "kind": "delivery", "asked_at": asked_at })
}

#[test]
fn it_prints_the_records_as_json_lines_oldest_first_from_the_state_file_the_settings_name() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state").join("serve-state.json");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    let mut second = record("apr_2", 20);
    second["answer"] = serde_json::json!("merge");
    second["by"] = serde_json::json!("joan");
    second["outcome"] = serde_json::json!({ "what": "merged", "at": 30, "commit": "abc123" });
    std::fs::write(&state, serde_json::json!({ "tasks": {}, "answers": [second, record("apr_1", 10)] }).to_string()).unwrap();

    let out = nk(dir.path(), &["answers", "--config", settings(dir.path(), &state).to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    let parsed: Vec<serde_json::Value> = lines.iter().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!((parsed[0]["question"].as_str(), parsed[1]["question"].as_str()), (Some("apr_1"), Some("apr_2")), "oldest first");
    assert_eq!(parsed[1]["outcome"]["commit"].as_str(), Some("abc123"));
    assert_eq!(parsed[1]["by"].as_str(), Some("joan"));
}

#[test]
fn a_state_file_with_no_records_or_none_at_all_prints_nothing_and_succeeds_without_making_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("none").join("serve-state.json");
    let out = nk(dir.path(), &["answers", "--config", settings(dir.path(), &state).to_str().unwrap()]);
    assert!(out.status.success() && out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!state.parent().unwrap().exists(), "reading made nothing");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(&state, r#"{"tasks":{}}"#).unwrap();
    let out = nk(dir.path(), &["answers", "--config", settings(dir.path(), &state).to_str().unwrap()]);
    assert!(out.status.success() && out.stdout.is_empty());
}

#[test]
fn a_state_file_that_cannot_be_read_and_a_bad_command_line_are_told_apart_from_success() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("serve-state.json");
    std::fs::write(&state, "{not json").unwrap();
    let out = nk(dir.path(), &["answers", "--config", settings(dir.path(), &state).to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot read the answer records"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(nk(dir.path(), &["answers", "extra"]).status.code(), Some(2));
    assert!(nk(dir.path(), &["--help"]).stdout.windows(10).any(|w| w == b"nk answers"));
}
