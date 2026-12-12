//! Tests that run a fake `nika` script: it records its arguments and prints canned JSON.
//!
//! These tests are about the thread messages and agent states, so their fake link has
//! uploading switched off (`without_upload`): they list every `nika` call, and the upload
//! has its own tests in `upload_tests`.

use super::*;
use nk_core::{
    AttemptResult, FailReason, HumanAnswer, MissionSpec, PhaseId, PhaseKind, PhaseOutcome, RunOutcome, Runtime, Tier, Usage, WorkerExit,
};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
{ for a in "$@"; do printf '%s\037' "$a"; done; printf 'ENV=%s|%s\036' "${CREW_SERVER-unset}" "${CREW_TOKEN-unset}"; } >> "$dir/calls.log"
if [ -f "$dir/fail-all" ]; then echo "boom $CREW_TOKEN" >&2; exit 1; fi
case "$1" in
  send)
    if [ -f "$dir/slow-send" ]; then exec sleep 30; fi
    if [ -f "$dir/no-id" ]; then echo '{}'; else echo '{"id":"msg_root"}'; fi ;;
  members) echo '[{"id":"mem_ana","username":"ana"},{"id":"mem_joan","username":"joan"}]' ;;
  ask)
    if [ -f "$dir/hang" ]; then echo $$ > "$dir/pid"; exec sleep 30; fi
    cat "$dir/ask-reply" ;;
  *) echo '{}' ;;
esac
"#;

/// A fake `nika` program in a temp folder.
struct Fake {
    dir: TempDir,
}

/// One recorded call of the fake.
#[derive(Debug)]
struct Call {
    args: Vec<String>,
    env: String,
}

impl Fake {
    fn new() -> Self {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let script = dir.path().join("crew");
        std::fs::write(&script, SCRIPT).unwrap_or_else(|e| panic!("{e}"));
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
        Self { dir }
    }

    fn config(&self) -> NikaConfig {
        NikaConfig::new(self.dir.path().join("crew"), "#runs").without_upload()
    }

    fn link(&self) -> NikaLink {
        NikaLink::new(self.config()).unwrap_or_else(|e| panic!("{e}"))
    }

    fn set(&self, flag: &str, contents: &str) {
        std::fs::write(self.dir.path().join(flag), contents).unwrap_or_else(|e| panic!("{e}"));
    }

    fn calls(&self) -> Vec<Call> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        raw.split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut parts: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                let env = parts.pop().unwrap_or_default();
                Call { args: parts, env }
            })
            .collect()
    }
}

fn run_id() -> RunId {
    RunId::from("run_1")
}

fn ev(seq: u64, phase: Option<&str>, kind: EventKind) -> Event {
    Event { seq, at_ms: 10_000 + seq * 1_000, run: run_id(), phase: phase.map(PhaseId::from), attempt: None, kind }
}

fn attempt_started(seq: u64, phase: &str) -> Event {
    ev(seq, Some(phase), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "sonnet".into(), tier: Tier::Work, effort: None })
}

fn attempt_finished(seq: u64, phase: &str, cost: f64) -> Event {
    let usage = Usage { cost_usd: Some(cost), ..Usage::default() };
    ev(seq, Some(phase), EventKind::AttemptFinished { result: AttemptResult { exit: WorkerExit::Completed, usage, session: None, final_text: "done".into() } })
}

fn check(seq: u64, phase: &str, passed: bool) -> Event {
    ev(
        seq,
        Some(phase),
        EventKind::CheckFinished { check: "tests".into(), passed, exit_code: Some(i32::from(!passed)), duration_ms: 5, output_tail: "log\n1 failed\n".into(), place: None },
    )
}

fn started() -> Event {
    let spec = MissionSpec { title: "Add parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    ev(1, None, EventKind::RunStarted { title: "Add parser".into(), repo: None, phases: vec!["plan".into(), "build".into()], spec, effort_recorded: false })
}

fn verb(call: &Call) -> &str {
    call.args.first().map(String::as_str).unwrap_or("")
}

#[test]
fn a_link_without_the_agent_state_posts_the_thread_as_ever_and_never_sets_the_agent_state() {
    let events = vec![
        started(),
        ev(2, Some("plan"), EventKind::PhaseStarted { kind: PhaseKind::Work }),
        attempt_started(3, "plan"),
        attempt_finished(4, "plan", 0.25),
        check(5, "plan", true),
        ev(6, Some("plan"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
        ev(7, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }),
    ];
    let (with, without) = (Fake::new(), Fake::new());
    let (a, b) = (with.link(), NikaLink::new(without.config().without_agent_state()).unwrap_or_else(|e| panic!("{e}")));
    for event in &events {
        a.on_event(event);
        b.on_event(event);
    }
    a.flush();
    b.flush();
    let (with_calls, without_calls) = (with.calls(), without.calls());
    assert!(with_calls.iter().any(|call| verb(call) == "state"), "a link sets the agent's state by default");
    assert!(!without_calls.iter().any(|call| verb(call) == "state"), "this one never does: {without_calls:?}");
    // What is posted in the thread is the same either way.
    let posts = |calls: &[Call]| calls.iter().filter(|call| verb(call) == "send").map(|call| call.args.clone()).collect::<Vec<_>>();
    assert_eq!(posts(&with_calls), posts(&without_calls));
}

#[test]
fn a_two_phase_run_becomes_a_thread_and_agent_states() {
    let fake = Fake::new();
    let link = fake.link();
    let events = vec![
        started(),
        ev(2, Some("plan"), EventKind::PhaseStarted { kind: PhaseKind::Work }),
        attempt_started(3, "plan"),
        ev(4, Some("plan"), EventKind::WorkerText { text: "thinking".into() }),
        ev(5, Some("plan"), EventKind::ToolCall { call_id: "c".into(), tool: "Bash".into(), summary: "ls".into() }),
        ev(6, Some("plan"), EventKind::ToolResult { call_id: "c".into(), ok: true, summary: "ok".into() }),
        attempt_finished(7, "plan", 0.25),
        check(8, "plan", true),
        ev(9, Some("plan"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
        ev(10, Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work }),
        attempt_started(11, "build"),
        attempt_finished(12, "build", 0.5),
        check(13, "build", false),
        attempt_started(14, "build"),
        attempt_finished(15, "build", 0.5),
        check(16, "build", true),
        ev(17, Some("build"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
        ev(18, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }),
    ];
    for event in &events {
        link.on_event(event);
    }
    link.flush();

    let calls = fake.calls();
    let shape: Vec<(&str, bool)> = calls.iter().map(|c| (verb(c), c.args.iter().any(|a| a == "--thread"))).collect();
    assert_eq!(
        shape,
        vec![
            ("send", false), // run started: the thread root
            ("state", false),
            ("state", false), // plan attempt 1
            ("send", true),   // plan result
            ("state", false), // build attempt 1
            ("state", false), // build attempt 2
            ("send", true),   // build result
            ("send", true),   // run finished
            ("state", false),
        ]
    );
    assert!(calls[0].args[1] == "#runs" && calls[0].args[2].starts_with("Run started: Add parser"), "{:?}", calls[0].args);
    assert_eq!(calls[3].args[2], "plan passed. Checks: tests ok.");
    assert_eq!(calls[3].args[4], "msg_root");
    assert_eq!(calls[6].args[2], "build passed after 2 attempts. Checks: tests ok.");
    assert_eq!(calls[7].args[2], "Run accepted. Took 17.0s, $1.25.");
    assert_eq!(calls[8].args, ["state", "done", "--note", "run accepted"]);
    assert_eq!(link.last_error(), None);
}

#[test]
fn a_failed_phase_message_says_why_and_the_run_ends_in_error() {
    let fake = Fake::new();
    let link = fake.link();
    link.on_event(&started());
    link.on_event(&ev(2, Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work }));
    link.on_event(&attempt_started(3, "build"));
    link.on_event(&check(4, "build", false));
    let why = FailReason::CheckFailed { check: "tests".into() };
    link.on_event(&ev(5, Some("build"), EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: why.clone() } }));
    link.on_event(&ev(6, Some("ship"), EventKind::PhaseSkipped { why: FailReason::DependencyFailed { phase: "build".into() } }));
    link.on_event(&ev(7, None, EventKind::RunFinished { outcome: RunOutcome::Failed { phase: Some("build".into()), why } }));
    link.flush();

    let calls = fake.calls();
    let texts: Vec<&str> = calls.iter().filter(|c| verb(c) == "send").map(|c| c.args[2].as_str()).collect();
    assert_eq!(texts[1], "build FAILED after 1 attempt: check tests failed. Checks: tests failed, exit 1 (1 failed).");
    assert_eq!(texts[2], "ship skipped: it depends on build, which did not pass.");
    assert!(texts[3].starts_with("Run failed at build: check tests failed."), "{}", texts[3]);
    assert_eq!(calls.last().map(|c| c.args[1].as_str()), Some("error"));
}

#[test]
fn a_human_question_blocks_the_agent_in_nika_and_unblocks_it() {
    let fake = Fake::new();
    let link = fake.link();
    let ask = HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: "build failed 3 times".into(), options: vec!["try again".into(), "stop".into()] };
    link.on_event(&started());
    link.on_event(&ev(2, Some("build"), EventKind::HumanAsked { ask }));
    link.on_event(&ev(3, Some("build"), EventKind::HumanAnswered { answer: HumanAnswer { ask_id: "a1".into(), answer: "try again".into(), by: "joan".into() } }));
    link.flush();

    let calls = fake.calls();
    let blocked = calls.iter().find(|c| c.args.get(1).map(String::as_str) == Some("blocked"));
    assert_eq!(
        blocked.map(|c| c.args.clone()),
        Some(vec!["state".into(), "blocked".into(), "--reason".into(), "question".into(), "--note".into(), "waiting for an answer: Out of attempts".into()])
    );
    let texts: Vec<&str> = calls.iter().filter(|c| verb(c) == "send").map(|c| c.args[2].as_str()).collect();
    assert_eq!(texts[1], "Waiting for an answer: Out of attempts\nOptions: try again, stop");
    assert_eq!(texts[2], "Answered by joan: try again");
    assert_eq!(calls.last().map(|c| c.args[1].as_str()), Some("working"));
}

#[test]
fn asking_returns_the_chosen_option_and_who_answered() {
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"id":"apr_1","status":"answered","answer":"try again","answered_by":"mem_joan"}"#);
    let link = fake.link();
    let ask = HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: "d".into(), options: vec!["try again".into(), "stop".into()] };
    let answer = link.ask(&run_id(), &ask, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(answer, HumanAnswer { ask_id: "a1".into(), answer: "try again".into(), by: "joan".into() });

    let calls = fake.calls();
    assert_eq!(calls[0].args, ["ask", "Out of attempts", "--kind", "question", "--detail", "d", "--options", "try again,stop", "--wait"]);
    assert_eq!(verb(&calls[1]), "members");
}

#[test]
fn a_question_asked_for_a_named_work_is_titled_with_its_name_and_the_thread_keeps_the_engines_title() {
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"id":"apr_1","status":"answered","answer":"try again","answered_by":"mem_joan"}"#);
    let link = NikaLink::new(fake.config().with_question_name("Add the parser")).unwrap_or_else(|e| panic!("{e}"));
    let ask = HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: "d".into(), options: vec!["try again".into(), "stop".into()] };
    // The engine records the question in its log and the link says it in the thread; the link also puts it to Nanika.
    link.on_event(&Event { seq: 1, at_ms: 1, run: run_id(), phase: None, attempt: None, kind: EventKind::HumanAsked { ask: ask.clone() } });
    link.ask(&run_id(), &ask, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    link.flush();

    let calls = fake.calls();
    let asked = calls.iter().find(|c| verb(c) == "ask").map(|c| c.args.clone());
    assert_eq!(
        asked,
        Some(vec![
            "ask".into(), "\"Add the parser\": Out of attempts".into(), "--kind".into(), "question".into(), "--detail".into(), "d".into(), "--options".into(),
            "try again,stop".into(), "--wait".into()
        ]),
        "Nanika is given the name in front of the engine's title"
    );
    let said: Vec<&str> = calls.iter().filter(|c| verb(c) == "send").map(|c| c.args[2].as_str()).collect();
    assert!(said.iter().any(|text| text.starts_with("Waiting for an answer: Out of attempts\n")), "the thread's own line keeps the engine's title: {said:?}");
    assert!(said.iter().all(|text| !text.contains("\"Add the parser\"")), "the thread's lines need no name: {said:?}");
}

#[test]
fn a_question_asked_for_a_work_with_no_name_keeps_the_engines_title() {
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"id":"apr_1","status":"answered","answer":"stop","answered_by":"mem_joan"}"#);
    let link = NikaLink::new(fake.config().with_question_name("  \n ")).unwrap_or_else(|e| panic!("{e}"));
    let ask = HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: String::new(), options: vec!["stop".into()] };
    link.ask(&run_id(), &ask, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(fake.calls()[0].args[1], "Out of attempts");
}

#[test]
fn an_option_with_a_comma_comes_back_in_its_original_wording() {
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"status":"answered","answer":"accept; ship it","answered_by":"mem_unknown"}"#);
    let link = fake.link();
    let ask = HumanAsk { ask_id: "a2".into(), title: "t".into(), detail: String::new(), options: vec!["accept, ship it".into()] };
    let answer = link.ask(&run_id(), &ask, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(answer.answer, "accept, ship it");
    assert_eq!(answer.by, "mem_unknown", "an id that is not a known member is returned as it is");
}

#[test]
fn a_question_cancelled_in_nika_is_an_error_not_an_answer() {
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"status":"cancelled","answer":null,"answered_by":null}"#);
    let link = fake.link();
    let ask = HumanAsk { ask_id: "a3".into(), title: "t".into(), detail: String::new(), options: vec!["ok".into()] };
    let fault = link.ask(&run_id(), &ask, &CancelToken::new()).err().map(|f| f.message);
    assert_eq!(fault.as_deref(), Some("the question was not answered: it is cancelled in Nanika"));
}

#[test]
fn cancelling_during_a_question_kills_the_nika_program() {
    let fake = Fake::new();
    fake.set("hang", "");
    let link = fake.link();
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let pid_file = fake.dir.path().join("pid");
    let canceller = std::thread::spawn({
        let pid_file = pid_file.clone();
        move || {
            // Cancel only once the fake is really running, however slow the machine is.
            for _ in 0..500 {
                if pid_file.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(100));
            trigger.cancel();
        }
    });
    let ask = HumanAsk { ask_id: "a4".into(), title: "t".into(), detail: String::new(), options: vec!["ok".into()] };
    let began = Instant::now();
    let fault = link.ask(&run_id(), &ask, &cancel).err();
    let _ = canceller.join();

    assert_eq!(fault.as_ref().map(|f| f.kind), Some(FaultKind::Cancelled));
    assert!(began.elapsed() < Duration::from_secs(20), "cancel must not wait for the 30 s sleep");
    let pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
    assert!(!pid.trim().is_empty(), "the fake should have recorded its pid");
    assert!(!process_alive(pid.trim()), "the nika program must be gone after a cancel");
}

fn process_alive(pid: &str) -> bool {
    // `kill -0` only checks that the process exists; give a killed one a moment to vanish.
    for _ in 0..50 {
        let alive = std::process::Command::new("kill").args(["-0", pid]).output().map(|o| o.status.success()).unwrap_or(false);
        if !alive {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[test]
fn a_nika_program_that_fails_is_remembered_and_never_breaks_the_run() {
    let fake = Fake::new();
    fake.set("fail-all", "");
    let mut config = fake.config();
    config.token = Some("s3cret-token".into());
    let link = NikaLink::new(config).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.on_event(&ev(2, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }));
    link.flush();

    let error = link.last_error().unwrap_or_default();
    assert!(error.contains("exited with code 1") && error.contains("boom ***"), "{error}");
    assert!(!error.contains("s3cret-token"), "the token must never appear in an error: {error}");
    // Every event was still tried: 1 send + 1 state at the start, then 1 send + 1 state at the end.
    assert_eq!(fake.calls().len(), 4);

    let ask = HumanAsk { ask_id: "a".into(), title: "t".into(), detail: String::new(), options: vec![] };
    let fault = link.ask(&run_id(), &ask, &CancelToken::new()).err().map(|f| f.kind);
    assert_eq!(fault, Some(FaultKind::Io));
}

#[test]
fn a_missing_nika_program_is_reported_without_panicking() {
    let link = NikaLink::new(NikaConfig::new("/nonexistent/dir/crew", "#runs")).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.flush();
    assert!(link.last_error().unwrap_or_default().starts_with("cannot start /nonexistent/dir/crew"));

    let ask = HumanAsk { ask_id: "a".into(), title: "t".into(), detail: String::new(), options: vec!["ok".into()] };
    let fault = link.ask(&run_id(), &ask, &CancelToken::new()).err();
    assert_eq!(fault.map(|f| f.kind), Some(FaultKind::Io));
}

#[test]
fn a_hung_post_is_killed_after_the_command_timeout_and_later_events_still_go_out() {
    let fake = Fake::new();
    fake.set("slow-send", "");
    let mut config = fake.config();
    // Long enough that a slow machine can still start the quick `state` call that follows.
    config.command_timeout = Duration::from_millis(2_000);
    let link = NikaLink::new(config).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.flush();
    assert_eq!(link.last_error().as_deref(), Some("nika send timed out"));
    assert_eq!(fake.calls().iter().filter(|c| verb(c) == "state").count(), 1, "the state call after the hung post still ran");
}

#[test]
fn server_and_token_reach_the_child_environment() {
    let fake = Fake::new();
    let mut config = fake.config();
    config.server = Some("http://127.0.0.1:7400".into());
    config.token = Some("tok".into());
    let link = NikaLink::new(config).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.flush();
    assert_eq!(fake.calls()[0].env, "ENV=http://127.0.0.1:7400|tok");

    let plain = Fake::new();
    let link = plain.link();
    link.on_event(&started());
    link.flush();
    assert_eq!(plain.calls()[0].env, "ENV=unset|unset");
}

#[test]
fn without_a_thread_id_later_posts_go_to_the_channel_and_the_gap_is_remembered() {
    let fake = Fake::new();
    fake.set("no-id", "");
    let link = fake.link();
    link.on_event(&started());
    link.on_event(&ev(2, Some("build"), EventKind::PhaseSkipped { why: FailReason::Cancelled }));
    link.flush();
    let calls = fake.calls();
    assert!(!calls[2].args.iter().any(|a| a == "--thread"), "{:?}", calls[2].args);
    assert!(link.last_error().unwrap_or_default().contains("no message id"));
}

#[test]
fn dropping_the_link_finishes_the_queue_first() {
    let fake = Fake::new();
    {
        let link = fake.link();
        link.on_event(&started());
    }
    assert_eq!(fake.calls().len(), 2);
}

#[test]
fn the_config_debug_output_hides_the_token() {
    let mut config = NikaConfig::new(Path::new("crew"), "#runs");
    config.token = Some("s3cret-token".into());
    let shown = format!("{config:?}");
    assert!(!shown.contains("s3cret-token") && shown.contains("***"), "{shown}");
}
