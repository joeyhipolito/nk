//! Reporting into an existing thread, questions aimed at a thread, withdrawing a question
//! when the run is cancelled, and the plain `NikaCli`. Uses a fake `nika` script that
//! records its arguments, prints canned JSON, and prints an approval id on standard error
//! the way the real `nika ask` does. Its link has uploading switched off (`without_upload`)
//! because these tests read the exact calls; the upload has its own tests.

use super::*;
use nk_core::env::clean;
use nk_core::{HumanAnswer, MissionSpec, PhaseId, PhaseOutcome, RunOutcome};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; } >> "$dir/calls.log"
case "$1" in
  send) echo '{"id":"msg_new"}' ;;
  members) echo '[{"id":"mem_joan","username":"joan"}]' ;;
  ask)
    echo apr_77 >&2
    if [ -f "$dir/hang" ]; then echo $$ > "$dir/pid"; exec sleep 30; fi
    cat "$dir/ask-reply" ;;
  approvals)
    if [ -f "$dir/withdraw-fails" ]; then echo "cannot withdraw" >&2; exit 1; fi
    echo '{"id":"apr_77","status":"withdrawn"}' ;;
  tasks) echo '[{"id":"task_1"}]' ;;
  *) echo '{}' ;;
esac
"#;

struct Fake {
    dir: TempDir,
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

    fn set(&self, flag: &str, contents: &str) {
        std::fs::write(self.dir.path().join(flag), contents).unwrap_or_else(|e| panic!("{e}"));
    }

    /// Every recorded call, as its arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        raw.split('\x1e')
            .filter(|record| !record.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop(); // every argument ends with the separator, so the last piece is empty
                args
            })
            .collect()
    }

    /// The text of every `send`, with the `--thread` value it carried.
    fn sends(&self) -> Vec<(String, Option<String>)> {
        self.calls()
            .into_iter()
            .filter(|c| c.first().map(String::as_str) == Some("send"))
            .map(|c| {
                let thread = c.iter().position(|a| a == "--thread").and_then(|i| c.get(i + 1)).cloned();
                (c[2].clone(), thread)
            })
            .collect()
    }
}

fn ev(seq: u64, phase: Option<&str>, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 * seq, run: RunId::from("run_t"), phase: phase.map(PhaseId::from), attempt: None, kind }
}

fn started() -> Event {
    let spec = MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    ev(1, None, EventKind::RunStarted { title: "T".into(), repo: None, phases: vec!["build".into()], spec, effort_recorded: false })
}

fn out_of_attempts() -> HumanAsk {
    HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: String::new(), options: vec!["try again".into(), "stop".into()] }
}

fn question_event() -> Event {
    ev(2, Some("build"), EventKind::HumanAsked { ask: out_of_attempts() })
}

fn finished(seq: u64, outcome: RunOutcome) -> Event {
    ev(seq, None, EventKind::RunFinished { outcome })
}

#[test]
fn a_run_given_an_existing_thread_starts_no_thread_and_posts_every_message_in_it() {
    let fake = Fake::new();
    let link = NikaLink::new(fake.config().in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.on_event(&ev(2, Some("build"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }));
    link.on_event(&finished(3, RunOutcome::Accepted));
    link.flush();

    let sends = fake.sends();
    assert_eq!(sends.len(), 3, "{sends:?}");
    assert!(sends[0].0.starts_with("Run started: T"), "{sends:?}");
    assert!(sends.iter().all(|(_, thread)| thread.as_deref() == Some("msg_task")), "every message belongs in the task thread: {sends:?}");
}

#[test]
fn without_an_existing_thread_the_first_message_is_still_the_root() {
    let fake = Fake::new();
    let link = NikaLink::new(fake.config()).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.on_event(&finished(2, RunOutcome::Accepted));
    link.flush();
    let sends = fake.sends();
    assert_eq!(sends[0].1, None);
    assert_eq!(sends[1].1.as_deref(), Some("msg_new"));
}

#[test]
fn a_question_in_a_run_with_a_thread_is_aimed_at_that_thread() {
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"id":"apr_77","status":"answered","answer":"stop","answered_by":"mem_joan"}"#);
    let link = NikaLink::new(fake.config().in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.on_event(&question_event());
    let answer = link.ask(&RunId::from("run_t"), &out_of_attempts(), &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(answer, HumanAnswer { ask_id: "a1".into(), answer: "stop".into(), by: "joan".into() });

    let asks: Vec<Vec<String>> = fake.calls().into_iter().filter(|c| c[0] == "ask").collect();
    assert_eq!(
        asks[0],
        ["ask", "Out of attempts", "--kind", "question", "--options", "try again,stop", "--channel", "#runs", "--thread", "msg_task", "--wait"]
    );
}

#[test]
fn a_question_in_a_run_that_made_its_own_thread_goes_to_that_thread() {
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"status":"answered","answer":"try again","answered_by":"mem_joan"}"#);
    let link = NikaLink::new(fake.config()).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.ask(&RunId::from("run_t"), &out_of_attempts(), &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    let asks: Vec<Vec<String>> = fake.calls().into_iter().filter(|c| c[0] == "ask").collect();
    assert!(asks[0].windows(2).any(|w| w == ["--thread", "msg_new"]), "{:?}", asks[0]);
}

/// A cancel token that fires once the fake `nika ask` is really waiting.
fn cancel_when_waiting(fake: &Fake) -> (CancelToken, std::thread::JoinHandle<()>) {
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let pid_file = fake.dir.path().join("pid");
    let handle = std::thread::spawn(move || {
        for _ in 0..500 {
            if pid_file.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        trigger.cancel();
    });
    (cancel, handle)
}

#[test]
fn cancelling_during_a_question_withdraws_it_and_the_thread_says_so() {
    let fake = Fake::new();
    fake.set("hang", "");
    let link = NikaLink::new(fake.config().in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.on_event(&question_event());
    let (cancel, canceller) = cancel_when_waiting(&fake);
    let fault = link.ask(&RunId::from("run_t"), &out_of_attempts(), &cancel).err();
    let _ = canceller.join();
    link.on_event(&finished(3, RunOutcome::Cancelled));
    link.flush();

    assert_eq!(fault.map(|f| f.kind), Some(FaultKind::Cancelled));
    assert!(fake.calls().iter().any(|c| c == &["approvals", "withdraw", "apr_77"]), "{:?}", fake.calls());
    let texts: Vec<String> = fake.sends().into_iter().map(|(t, _)| t).collect();
    assert!(texts.iter().any(|t| t.starts_with("The question \"Out of attempts\" was withdrawn")), "{texts:?}");
    assert!(!texts.iter().any(|t| t.contains("answering it in Nanika now has no effect")), "{texts:?}");
}

#[test]
fn when_withdrawing_fails_the_thread_still_says_answering_has_no_effect() {
    let fake = Fake::new();
    fake.set("hang", "");
    fake.set("withdraw-fails", "");
    let link = NikaLink::new(fake.config().in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.on_event(&question_event());
    let (cancel, canceller) = cancel_when_waiting(&fake);
    let _ = link.ask(&RunId::from("run_t"), &out_of_attempts(), &cancel);
    let _ = canceller.join();
    link.on_event(&finished(3, RunOutcome::Cancelled));
    link.flush();

    let texts: Vec<String> = fake.sends().into_iter().map(|(t, _)| t).collect();
    assert!(texts.iter().any(|t| t.contains("answering it in Nanika now has no effect")), "{texts:?}");
    assert!(!texts.iter().any(|t| t.contains("was withdrawn")), "{texts:?}");
}

#[test]
fn nika_cli_runs_any_command_and_returns_its_output() {
    let fake = Fake::new();
    let cli = NikaCli::new(fake.dir.path().join("crew"), Some("http://x".into()), Some("tok-9".into()), Duration::from_secs(5));
    let out = cli.run(&[Arg::literal("tasks"), Arg::literal("--open")], None).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(out.trim(), r#"[{"id":"task_1"}]"#);
    assert_eq!(cli.redact("a tok-9 b"), "a *** b");
}

#[test]
fn nika_cli_asks_a_question_with_buttons_and_free_text() {
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"status":"answered","answer":"make it smaller","answered_by":"mem_joan"}"#);
    let cli = NikaCli::new(fake.dir.path().join("crew"), None, None, Duration::from_secs(5));
    let question = Question {
        title: clean("Run this plan?"),
        detail: Clean::empty(),
        options: vec![clean("run"), clean("stop")],
        allow_text: true,
        channel: Some("chan_1".into()),
        thread: Some("msg_9".into()),
    };
    let reply = cli.ask(&question, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(reply, Reply { answer: "make it smaller".into(), by: "joan".into() });
    let asks: Vec<Vec<String>> = fake.calls().into_iter().filter(|c| c[0] == "ask").collect();
    assert_eq!(
        asks[0],
        ["ask", "Run this plan?", "--kind", "question", "--options", "run,stop", "--text", "--channel", "chan_1", "--thread", "msg_9", "--wait"]
    );
}

#[test]
fn nika_cli_withdraws_a_question_when_cancelled() {
    let fake = Fake::new();
    fake.set("hang", "");
    let cli = NikaCli::new(fake.dir.path().join("crew"), None, None, Duration::from_secs(5));
    let (cancel, canceller) = cancel_when_waiting(&fake);
    let question = Question { title: clean("q"), detail: Clean::empty(), options: vec![clean("a")], allow_text: false, channel: None, thread: None };
    let fault = cli.ask(&question, &cancel).err();
    let _ = canceller.join();
    assert_eq!(fault.map(|f| f.kind), Some(FaultKind::Cancelled));
    assert!(fake.calls().iter().any(|c| c == &["approvals", "withdraw", "apr_77"]), "{:?}", fake.calls());
}

#[test]
fn a_run_carried_on_in_an_existing_thread_posts_its_later_lines_and_asks_its_questions_in_that_thread() {
    // A link made for a run that is carried on after a restart never posts the run's first message, so the
    // run has no thread of its own in the link's map: the thread the link was made in is the run's.
    let fake = Fake::new();
    fake.set("ask-reply", r#"{"status":"answered","answer":"stop","answered_by":"mem_joan"}"#);
    let link = NikaLink::new(fake.config().in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    link.catch_up(&[started(), ev(2, Some("build"), EventKind::PhaseStarted { kind: nk_core::PhaseKind::Work })]);
    link.on_event(&ev(3, Some("build"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }));
    link.flush();
    let sends = fake.sends();
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0].1.as_deref(), Some("msg_task"), "the phase line goes in the thread, not the channel: {sends:?}");

    link.ask(&RunId::from("run_t"), &out_of_attempts(), &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    let asks: Vec<Vec<String>> = fake.calls().into_iter().filter(|c| c[0] == "ask").collect();
    assert_eq!(
        asks[0],
        ["ask", "Out of attempts", "--kind", "question", "--options", "try again,stop", "--channel", "#runs", "--thread", "msg_task", "--wait"]
    );
}
