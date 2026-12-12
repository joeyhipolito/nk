//! Round 7 (the sixth outside review): every word that goes to Nanika and every failure word that
//! comes back is cleaned at the `nika` program's door, the events the uploader sends are cleaned
//! event by event, and a run carried on after a restart also says where the agent works.
//! Tested against a fake `nika` script that records every call in one step.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::env::clean;
use nk_core::{Level, MissionSpec, Named, PhaseKind, RunOutcome, Runtime, Tier};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
record=""
for a in "$@"; do record="$record$(printf '%s\037' "$a")"; done
printf '%s\036' "$record" >> "$dir/calls.log"
case "$1" in
  send) if [ -f "$dir/fail-send" ]; then echo "fatal: unable to access 'https://deploy:hunter2@proxy.example:8080/': refused" >&2; exit 1; fi; echo '{"id":"msg_new"}' ;;
  run)
    case "$2" in
      create) echo '{"id":"run_r"}' ;;
      append) cat >> "$dir/appended.log"; echo '{}' ;;
      place) echo '{"run":"run_r"}' ;;
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"#;

struct Fake {
    dir: TempDir,
}

impl Fake {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, SCRIPT).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn link(&self, upload: bool) -> NikaLink {
        let mut config = NikaConfig::new(self.dir.path().join("crew"), "#runs");
        config.upload_pause = Duration::from_millis(10);
        config.upload_tries = 2;
        config.upload = upload;
        NikaLink::new(config).unwrap()
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        let mut records: Vec<&str> = raw.split('\x1e').collect();
        records.pop();
        records
            .into_iter()
            .filter(|record| !record.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                args
            })
            .collect()
    }

    fn with_verb(&self, verb: &str) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some(verb)).collect()
    }

    /// Everything the fake was given on standard input by `nika run append`.
    fn appended(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("appended.log")).unwrap_or_default()
    }
}

fn event(seq: u64, phase: Option<&str>, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 + seq, run: RunId::from("run_r"), phase: phase.map(Into::into), attempt: None, kind }
}

fn started() -> Event {
    let spec = MissionSpec { title: "T".into(), repo: Some("/home/example/dev/crew".into()), base: None, allow_unchecked: true, phases: vec![] };
    event(1, None, EventKind::RunStarted { title: "T".into(), repo: spec.repo.clone(), phases: vec!["build".into()], spec, effort_recorded: false })
}

fn workspace(seq: u64) -> Event {
    event(seq, None, EventKind::WorkspaceReady { path: "/wt/run".into(), branch: "nk/run".into(), base_commit: "f00ba4".into() })
}

fn place(seq: u64) -> Event {
    event(
        seq,
        None,
        EventKind::PlaceRecorded {
            repository: Some(Named { id: Some("repo_9".into()), name: "Nanika App".into() }),
            machine: Some(Named { id: Some("mch_2".into()), name: "Mac".into() }),
            base_ref: Some("origin/lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        },
    )
}

fn phase_started(seq: u64) -> Event {
    event(seq, Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work })
}

fn attempt_started(seq: u64) -> Event {
    event(seq, Some("build"), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None })
}

fn finished(seq: u64) -> Event {
    event(seq, None, EventKind::RunFinished { outcome: RunOutcome::Accepted })
}

fn feed(link: &NikaLink, events: &[Event]) {
    for event in events {
        link.on_event(event);
    }
    link.flush();
}

fn working(call: &[String]) -> bool {
    call.get(1).map(String::as_str) == Some("working")
}

// ------------------------------------------------------ a restarted run says where the agent works

#[test]
fn the_first_working_state_after_a_restart_carries_the_folder_the_repository_and_the_branch_the_log_held() {
    for upload in [true, false] {
        let fake = Fake::new();
        let link = fake.link(upload);
        link.catch_up(&[started(), workspace(2), place(3), phase_started(4)]);
        feed(&link, &[attempt_started(5), finished(6)]);
        let states = fake.with_verb("state");
        let first = states.iter().find(|c| working(c)).unwrap_or_else(|| panic!("no working state: {:?}", fake.calls()));
        assert!(first.windows(2).any(|w| w == ["--folder", "/wt/run"]), "upload {upload}: {first:?}");
        assert!(first.windows(2).any(|w| w == ["--repo", "Nanika App"]), "the repository's name as Nanika has it: {first:?}");
        assert!(first.windows(2).any(|w| w == ["--branch", "nk/run"]), "{first:?}");
    }
}

#[test]
fn a_run_that_already_ended_in_the_log_gives_no_folder_to_a_later_state_and_nothing_is_cleared_that_was_never_set() {
    let fake = Fake::new();
    let link = fake.link(true);
    link.catch_up(&[started(), workspace(2), place(3), finished(4)]);
    link.flush();
    assert!(fake.with_verb("state").is_empty(), "catching up says nothing in Nanika: {:?}", fake.calls());
}

#[test]
fn without_a_restart_nothing_about_where_the_agent_works_changes() {
    let fake = Fake::new();
    let link = fake.link(true);
    feed(&link, &[started(), workspace(2), place(3), attempt_started(4), finished(5)]);
    let states = fake.with_verb("state");
    let first = states.iter().find(|c| c.windows(2).any(|w| w == ["--folder", "/wt/run"])).unwrap_or_else(|| panic!("{states:?}"));
    assert!(working(first));
}

// ------------------------------------------------------------------ the words are cleaned

#[test]
fn a_line_said_in_a_thread_loses_the_password_of_an_address_in_it_and_the_rest_is_said_as_it_was() {
    let fake = Fake::new();
    let link = fake.link(false);
    link.say(&clean("could not fetch https://deploy:hunter2@git.example/crew.git for lead/trunk in ~/code/crew"));
    link.flush();
    let said = &fake.with_verb("send")[0];
    assert_eq!(said[2], "could not fetch https://deploy:[redacted]@git.example/crew.git for lead/trunk in ~/code/crew");
}

#[test]
fn a_nikas_own_failure_words_with_a_credentialed_address_come_back_cleaned_through_every_door() {
    let fake = Fake::new();
    std::fs::write(fake.dir.path().join("fail-send"), "x").unwrap();
    let cli = NikaCli::new(fake.dir.path().join("crew"), None, Some("tok-123".into()), Duration::from_secs(10));
    let fault = cli.run(&[Arg::literal("send"), Arg::exact("c1"), Arg::words(&clean("hi"))], None).unwrap_err();
    assert!(!fault.message.contains("hunter2"), "{}", fault.message);
    assert!(fault.message.contains("https://deploy:[redacted]@proxy.example:8080/"), "{}", fault.message);
    // What a caller asks the cli to clean before it shows it.
    assert_eq!(cli.redact("see https://deploy:hunter2@proxy.example/ and tok-123"), "see https://deploy:[redacted]@proxy.example/ and ***");
    // The link remembers a failure of its own posts the same way.
    let link = fake.link(false);
    link.say(&clean("anything"));
    link.flush();
    let remembered = link.last_error().unwrap_or_default();
    assert!(!remembered.contains("hunter2") && remembered.contains("[redacted]"), "{remembered}");
}

#[test]
fn the_events_the_uploader_sends_are_cleaned_even_when_the_log_they_came_from_was_not() {
    let fake = Fake::new();
    let link = fake.link(true);
    feed(
        &link,
        &[
            started(),
            event(2, None, EventKind::Note { level: Level::Warn, message: "git fetch failed: fatal: unable to access 'https://deploy:hunter2@git.example/x.git/'".into() }),
            event(3, Some("build"), EventKind::ToolResult { call_id: "t1".into(), ok: false, summary: "GET https://h.example/x?token=abcd&page=2".into() }),
            workspace(4),
            finished(5),
        ],
    );
    let sent = fake.appended();
    assert!(sent.contains("run_r") && sent.contains("\"seq\":2"), "the events went: {sent}");
    assert!(!sent.contains("hunter2") && !sent.contains("token=abcd"), "{sent}");
    assert!(sent.contains("https://deploy:[redacted]@git.example/x.git/") && sent.contains("token=[redacted]&page=2"), "{sent}");
    assert!(sent.contains("/wt/run") && sent.contains("nk/run"), "a path and a branch are sent as they are: {sent}");
}
