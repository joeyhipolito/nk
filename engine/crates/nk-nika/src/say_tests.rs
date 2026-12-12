//! `NikaLink::say`: a line of the caller's own goes in the run's thread, in order with the run's
//! messages, and `flush` waits for it. A fake `nika` writes each call in one step. What is said is
//! cleaned text (round 8): only text that has been through the cleaner can be said.

use super::*;
use nk_core::env::clean;
use nk_core::{MissionSpec, PhaseId, PhaseOutcome, RunOutcome};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
rec=$({ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; }); printf '%s' "$rec" >> "$dir/calls.log"
case "$1" in
  send)
    if [ -f "$dir/slow" ] && [ "$3" = "said later" ]; then sleep 1; fi
    echo '{"id":"msg_new"}' ;;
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
        NikaConfig::new(self.dir.path().join("crew"), "chan_1").without_upload()
    }

    /// Every whole call, as its arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        raw.rsplit_once('\x1e')
            .map_or("", |(whole, _)| whole)
            .split('\x1e')
            .filter(|record| !record.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                args
            })
            .collect()
    }

    /// The text of every `send`, with the `--thread` it carried.
    fn sends(&self) -> Vec<(String, Option<String>)> {
        self.calls()
            .into_iter()
            .filter(|c| c.first().map(String::as_str) == Some("send"))
            .filter_map(|c| {
                let thread = c.iter().position(|a| a == "--thread").and_then(|i| c.get(i + 1)).cloned();
                Some((c.get(2)?.clone(), thread))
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

#[test]
fn a_line_said_goes_in_the_thread_between_the_messages_before_it_and_after_it() {
    let fake = Fake::new();
    let link = NikaLink::new(fake.config().in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    link.on_event(&started());
    link.say(&clean("said in between"));
    link.on_event(&ev(2, Some("build"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }));
    link.flush();

    let sends = fake.sends();
    let texts: Vec<&str> = sends.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert!(texts[0].starts_with("Run started: T"), "{texts:?}");
    assert_eq!(texts[1], "said in between", "{texts:?}");
    assert!(sends.iter().all(|(_, thread)| thread.as_deref() == Some("msg_task")), "{sends:?}");
}

#[test]
fn flush_waits_for_a_line_that_is_slow_to_send() {
    let fake = Fake::new();
    std::fs::write(fake.dir.path().join("slow"), "1").unwrap_or_else(|e| panic!("{e}"));
    let link = NikaLink::new(fake.config().in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    link.say(&clean("said later"));
    link.flush();
    assert_eq!(fake.sends().len(), 1, "the line was sent before flush returned");
}

#[test]
fn a_line_said_without_a_thread_goes_to_the_channel() {
    let fake = Fake::new();
    let link = NikaLink::new(fake.config()).unwrap_or_else(|e| panic!("{e}"));
    link.say(&clean("just a line"));
    link.flush();
    assert_eq!(fake.sends(), vec![("just a line".to_string(), None)]);
}

#[test]
fn a_line_that_cannot_be_posted_is_remembered_and_never_raised() {
    let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
    let link = NikaLink::new(NikaConfig::new(dir.path().join("no-such-crew"), "chan_1").without_upload()).unwrap_or_else(|e| panic!("{e}"));
    link.say(&clean("into the void"));
    link.on_event(&ev(2, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }));
    link.flush();
    assert!(link.last_error().is_some());
}

#[test]
fn a_very_long_line_is_cut_like_any_message() {
    let fake = Fake::new();
    let link = NikaLink::new(fake.config().in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    link.say(&clean(&"x".repeat(25_000)));
    link.flush();
    let sends = fake.sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].0.chars().count() <= POST_MAX, "{}", sends[0].0.chars().count());
}
