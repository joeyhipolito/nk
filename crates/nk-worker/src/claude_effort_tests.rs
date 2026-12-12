//! The reasoning effort of a Claude worker (`--effort`).
//!
//! The installed Claude Code (2.1.328) says in `--help`: `--effort <level>  Effort level for the current
//! session (low, medium, high, xhigh, max)`. It works the same in a headless run (`-p`); an unknown value is
//! not an error, the program warns "Unknown --effort value ... ignoring it and using the default effort" and
//! goes on, so nk must refuse a bad value itself, before anything starts. `xhigh` and `max` are known to the
//! program and are never accepted here: work that ships does not run above high.

use crate::command::invocation;
use crate::confine::Plan;
use crate::{ClaudeWriteSandbox, WorkerConfig};
use nk_core::{Runtime, Tier, WorkRequest};
use std::time::Duration;

fn request(runtime: Runtime, may_write: bool, resume: Option<&str>) -> WorkRequest {
    WorkRequest {
        run: nk_core::RunId::from("run_1"),
        phase: "build".into(),
        attempt: 1,
        workdir: "/work/space".into(),
        prompt: "do the thing".into(),
        runtime,
        model: String::new(),
        tier: Tier::Work,
        timeout: Duration::from_secs(5),
        may_write,
        resume_session: resume.map(str::to_string),
        skills: Vec::new(),
    }
}

/// A config that needs nothing from this computer, and Claude's write sandbox off so the arguments are short.
fn plain() -> WorkerConfig {
    WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Off, unreadable_paths: Vec::new(), discover_tool_caches: false, ..WorkerConfig::default() }
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|w| w.to_string()).collect()
}

fn args_of(cfg: &WorkerConfig, req: &WorkRequest, model: &str) -> Vec<String> {
    invocation(cfg, req, model, None, &[], &Plan::default()).args
}

#[test]
fn with_the_effort_at_its_default_the_claude_arguments_are_what_they_were() {
    let write = args_of(&plain(), &request(Runtime::Claude, true, None), "sonnet");
    assert_eq!(
        write,
        words(&[
            "-p", "--output-format", "stream-json", "--verbose", "--model", "sonnet", "--setting-sources", "project", "--tools",
            "Bash,Read,Edit,Write,Glob,Grep,WebSearch,WebFetch", "--permission-mode", "bypassPermissions",
        ])
    );
    let resumed = args_of(&plain(), &request(Runtime::Claude, true, Some("s1")), "sonnet");
    assert_eq!(&resumed[4..8], ["--model", "sonnet", "--resume", "s1"]);
    let read_only = args_of(&plain(), &request(Runtime::Claude, false, None), "");
    assert_eq!(
        read_only,
        words(&[
            "-p", "--output-format", "stream-json", "--verbose", "--setting-sources", "project", "--tools",
            "Bash,Read,Glob,Grep,WebSearch,WebFetch", "--permission-mode", "dontAsk", "--allowedTools", "Read", "Glob", "Grep",
            "WebSearch", "WebFetch", "Bash(ls)", "Bash(ls *)", "Bash(git status)", "Bash(git status *)", "Bash(git diff)",
            "Bash(git diff *)", "Bash(git log *)", "Bash(git show *)",
        ])
    );
}

// ---------------------------------------------------------------- the effort argument

use crate::{Effort, ProcessWorker};
use nk_core::{CancelToken, Event, EventKind, EventSink, Fault, Level, Outcome, PhaseId, RunId, Worker};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Mutex;

fn with_effort(effort: Effort) -> WorkerConfig {
    WorkerConfig { claude_effort: Some(effort), ..plain() }
}

#[test]
fn each_effort_reaches_claude_as_its_own_argument_right_after_the_model_for_a_request_that_writes_and_one_that_does_not() {
    // What this says changed: the argument follows the worker's configuration, never the request. A reviewer gets its
    // own effort because it is run by a worker of its own (`WorkerConfig::for_reviewers`, tested in `reviewer_effort_tests`), so a
    // writer's effort does not reach it.
    for (effort, word) in [(Effort::Low, "low"), (Effort::Medium, "medium"), (Effort::High, "high")] {
        for may_write in [true, false] {
            let args = args_of(&with_effort(effort), &request(Runtime::Claude, may_write, None), "sonnet");
            let at = args.iter().position(|a| a == "--effort").unwrap_or_else(|| panic!("{word}: no --effort in {args:?}"));
            assert_eq!(args[at + 1], word);
            assert_eq!(args[at - 2], "--model", "right after the model: {args:?}");
            assert_eq!(args.iter().filter(|a| *a == "--effort").count(), 1, "{args:?}");
            // Nothing else moved: take the pair out and the arguments are the default ones.
            let mut rest = args.clone();
            rest.drain(at..at + 2);
            assert_eq!(rest, args_of(&plain(), &request(Runtime::Claude, may_write, None), "sonnet"), "{word}, may_write {may_write}");
        }
    }
    let resumed = args_of(&with_effort(Effort::High), &request(Runtime::Claude, true, Some("s1")), "sonnet");
    assert!(resumed.windows(2).any(|w| w == ["--effort", "high"]) && resumed.windows(2).any(|w| w == ["--resume", "s1"]), "{resumed:?}");
}

#[test]
fn a_codex_worker_is_started_with_no_effort_argument_whatever_is_set() {
    for effort in [Effort::Low, Effort::Medium, Effort::High] {
        for may_write in [true, false] {
            let with = args_of(&with_effort(effort), &request(Runtime::Codex, may_write, None), "");
            let without = args_of(&plain(), &request(Runtime::Codex, may_write, None), "");
            assert_eq!(with, without);
            assert!(!with.iter().any(|a| a.contains("effort")), "{with:?}");
        }
    }
}

#[test]
fn the_values_are_default_low_medium_and_high_and_nothing_above_high_is_ever_accepted() {
    assert_eq!(Effort::parse("default"), Ok(None));
    assert_eq!(Effort::parse(" Low "), Ok(Some(Effort::Low)));
    assert_eq!(Effort::parse("MEDIUM"), Ok(Some(Effort::Medium)));
    assert_eq!(Effort::parse("high"), Ok(Some(Effort::High)));
    for above in ["xhigh", "max", "XHIGH", "Max"] {
        let why = Effort::parse(above).err().unwrap_or_default();
        assert!(why.contains(&format!("`{}`", above.trim())) && why.contains("default, low, medium or high"), "{why}");
        assert!(why.contains("above high"), "the reason is said: {why}");
    }
    for other in ["", "ultra", "on", "4"] {
        let why = Effort::parse(other).err().unwrap_or_default();
        assert!(why.contains("must be default, low, medium or high") && why.contains(&format!("`{other}`")), "{why}");
    }
    for effort in [Effort::Low, Effort::Medium, Effort::High] {
        assert!(!["xhigh", "max"].contains(&effort.as_str()), "no value above high exists");
    }
}

// ---- the note a Codex worker leaves, once a run

struct Recorder(Mutex<Vec<Event>>);

impl EventSink for Recorder {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut events = self.0.lock().map_err(|_| Fault::internal("poisoned"))?;
        let event = Event { seq: events.len() as u64 + 1, at_ms: 0, run: RunId::from("run_test"), phase: phase.cloned(), attempt, kind };
        events.push(event.clone());
        Ok(event)
    }
}

const CODEX_DONE: &str = r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#;
const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;

fn fake_program(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("agent");
    fs::write(&path, format!("#!/bin/sh\ncat > /dev/null\necho '{CODEX_DONE}'\necho '{RESULT}'\n")).unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
    path
}

/// Runs the attempts `(run, runtime)` in order through one worker and returns the notes about the effort.
fn effort_notes(config: WorkerConfig, attempts: &[(&str, Runtime)]) -> Vec<(String, Level)> {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let program = fake_program(dir.path());
    let worker = ProcessWorker::new(WorkerConfig { claude_program: program.clone(), codex_program: program, ..config });
    let sink = Recorder(Mutex::new(Vec::new()));
    for (run, runtime) in attempts {
        let mut req = request(*runtime, true, None);
        req.run = RunId::from(*run);
        req.workdir = dir.path().to_path_buf();
        let _ = worker.run(&req, &sink, &CancelToken::new());
    }
    let events = sink.0.lock().map(|e| e.clone()).unwrap_or_default();
    events
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Note { level, message } if message.contains("effort") => Some((message, level)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_codex_attempt_says_once_in_the_run_that_it_ignores_the_effort() {
    let notes = effort_notes(with_effort(Effort::High), &[("run_a", Runtime::Codex), ("run_a", Runtime::Codex), ("run_a", Runtime::Codex)]);
    assert_eq!(notes.len(), 1, "once, not once an attempt: {notes:?}");
    assert_eq!(notes[0].1, Level::Info);
    assert!(notes[0].0.contains("high") && notes[0].0.contains("Codex") && notes[0].0.contains("ignore"), "{}", notes[0].0);
    // Another run is told again; a Claude attempt and an unset effort say nothing.
    assert_eq!(effort_notes(with_effort(Effort::Low), &[("run_a", Runtime::Codex), ("run_b", Runtime::Codex)]).len(), 2);
    assert!(effort_notes(with_effort(Effort::High), &[("run_a", Runtime::Claude), ("run_a", Runtime::Claude)]).is_empty());
    assert!(effort_notes(plain(), &[("run_a", Runtime::Codex)]).is_empty());
}

// ---------------------------------------------------------------- a session that is gone

/// The line Claude Code 2.1.328 printed on stdout for `claude -p --resume 11111111-2222-4333-8444-555555555555 --output-format
/// stream-json --verbose` when that session does not exist (probed on 2026-11-20 on a scratch folder; no model call was made).
/// The same words, `No conversation found with session ID: ...`, were the first line of the output, not JSON.
const GONE_LINE: &str = r#"{"type":"result","subtype":"error_during_execution","duration_ms":0,"duration_api_ms":0,"is_error":true,"num_turns":0,"stop_reason":null,"session_id":"11111111-2222-4333-8444-555555555555","total_cost_usd":0,"usage":{"output_tokens_details":{"thinking_tokens":0},"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0,"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"service_tier":"standard","cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},"inference_geo":"","iterations":[],"speed":"standard","fallback_credit":null},"modelUsage":{},"permission_denials":[],"uuid":"a180b8aa-e392-4ab6-9e7e-ef4fec9778a1","errors":["No conversation found with session ID: 11111111-2222-4333-8444-555555555555"],"result_index":0}"#;
const GONE_ID: &str = "11111111-2222-4333-8444-555555555555";

#[test]
fn the_line_claude_prints_for_a_session_that_is_gone_comes_out_as_a_crash_with_the_programs_words_no_text_no_tokens_and_a_zero_cost() {
    let mut stream = crate::parse::Stream::new(Runtime::Claude);
    assert!(stream.feed(GONE_LINE).is_empty(), "no event comes of it");
    // What the stream holds: no text (the line has no `result` field), no tokens, the cost the program reported, the id it was given.
    assert_eq!(stream.final_text(), "");
    let u = &stream.usage;
    assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens), (0, 0, 0, 0));
    assert_eq!(u.cost_usd, Some(0.0));
    assert_eq!(stream.session.as_deref(), Some(GONE_ID));
    // What the worker makes of it, as the engine sees it in `AttemptFinished`.
    let exit = crate::classify(&stream.finish, Some(1), "No conversation found with session ID: 11111111-2222-4333-8444-555555555555");
    let redactor = crate::redact::Redactor::for_worker(Vec::<(std::ffi::OsString, std::ffi::OsString)>::new(), Runtime::Claude, &[]);
    let req = request(Runtime::Claude, true, Some(GONE_ID));
    let result = crate::attempt_result(&req, &stream, "sonnet", exit, &redactor, &WorkerConfig::default());
    match &result.exit {
        nk_core::WorkerExit::Crashed { exit_code, detail } => {
            assert_eq!(*exit_code, Some(1));
            assert!(
                detail.starts_with("claude reported error_during_execution: No conversation found with session ID: 11111111-2222-4333-8444-555555555555 (exit code 1)"),
                "{detail}"
            );
        }
        other => panic!("not a crash: {other:?}"),
    }
    assert_eq!(result.final_text, "");
    assert_eq!(result.session.as_deref(), Some(GONE_ID));
    let u = &result.usage;
    assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens, u.cost_usd), (0, 0, 0, 0, Some(0.0)));
}
