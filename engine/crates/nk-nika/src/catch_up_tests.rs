//! `NikaLink::catch_up`: a run that is resumed tells Nanika its place whole, whatever the log held
//! before the link came. Tested against a fake `nika` script that records every call.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::{MissionSpec, Named, PhaseKind, RunOutcome};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

/// Each call is written in one step (one `printf` of the whole record), so a reader never sees half.
const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
record=""
for a in "$@"; do record="$record$(printf '%s\037' "$a")"; done
printf '%s\036' "$record" >> "$dir/calls.log"
case "$1" in
  send) echo '{"id":"msg_new"}' ;;
  run)
    case "$2" in
      create) echo '{"id":"run_t"}' ;;
      append) cat > /dev/null; echo '{}' ;;
      place) echo '{"run":"run_t"}' ;;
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

    /// Every call, whole records only (a record that is not finished is ignored).
    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        let mut records: Vec<&str> = raw.split('\x1e').collect();
        records.pop(); // whatever follows the last separator is not a whole record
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

    fn with_verb(&self, verb: &str, second: &str) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some(verb) && c.get(1).map(String::as_str) == Some(second)).collect()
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
            repository: Some(Named { id: Some("repo_9".into()), name: "crew".into() }),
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

fn finished(seq: u64) -> Event {
    event(seq, None, EventKind::RunFinished { outcome: RunOutcome::Accepted })
}

fn feed(link: &NikaLink, events: &[Event]) {
    for event in events {
        link.on_event(event);
    }
    link.flush();
}

fn whole() -> Vec<String> {
    [
        "run", "place", "run_r", "--repository", "repo_9", "--machine", "mch_2", "--base-commit", "f00ba4", "--base-ref", "origin/lead/trunk", "--target", "lead/trunk", "--target-commit", "a1b2c3d",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[test]
fn a_resumed_run_whose_log_holds_its_place_tells_nika_the_place_once_with_the_base_commit_and_makes_nothing_again() {
    let fake = Fake::new();
    let link = fake.link(true);
    link.catch_up(&[started(), workspace(2), place(3), phase_started(4)]);
    feed(&link, &[phase_started(5), finished(6)]);
    assert_eq!(fake.with_verb("run", "place"), vec![whole()], "{:?}", fake.calls());
    assert!(fake.with_verb("run", "create").is_empty(), "the run is on the server already: {:?}", fake.calls());
}

#[test]
fn a_resumed_old_log_with_a_workspace_and_no_place_sends_the_place_recovered_now_with_the_base_commit() {
    let fake = Fake::new();
    let link = fake.link(true);
    // The log from before places: a workspace and no place. The engine writes the recovered place
    // when the run is resumed; the uploader never saw the workspace event itself.
    link.catch_up(&[started(), workspace(2), phase_started(3)]);
    feed(&link, &[place(4), finished(5)]);
    let places = fake.with_verb("run", "place");
    assert_eq!(places.len(), 1, "{:?}", fake.calls());
    assert!(places[0].windows(2).any(|w| w == ["--base-commit", "f00ba4"]), "the base commit is known from the log: {:?}", places[0]);
    assert!(places[0].windows(2).any(|w| w == ["--target", "lead/trunk"]), "{:?}", places[0]);
}

#[test]
fn a_place_written_before_the_crash_waits_for_the_workspace_that_comes_after_it() {
    let fake = Fake::new();
    let link = fake.link(true);
    link.catch_up(&[started(), place(2)]);
    feed(&link, &[workspace(3), phase_started(4), finished(5)]);
    assert_eq!(fake.with_verb("run", "place"), vec![whole()], "{:?}", fake.calls());
}

#[test]
fn catching_up_posts_nothing_in_the_thread_and_does_nothing_when_the_link_does_not_upload() {
    let fake = Fake::new();
    let link = fake.link(true);
    link.catch_up(&[started(), workspace(2), place(3)]);
    link.flush();
    assert!(fake.calls().iter().all(|c| c.first().map(String::as_str) != Some("send")), "old events are not posted again: {:?}", fake.calls());

    let quiet = Fake::new();
    let off = quiet.link(false);
    off.catch_up(&[started(), workspace(2), place(3)]);
    feed(&off, &[finished(4)]);
    assert!(quiet.with_verb("run", "place").is_empty(), "{:?}", quiet.calls());
}

fn review_with_open(seq: u64, in_work: &[&str], elsewhere: &[&str]) -> Event {
    event(
        seq,
        Some("review"),
        EventKind::ReviewFinished {
            passed: true,
            blockers: Vec::new(),
            warnings: Vec::new(),
            earlier: Vec::new(),
            open_in_work: in_work.iter().map(|s| s.to_string()).collect(),
            open_elsewhere: elsewhere.iter().map(|s| s.to_string()).collect(),
        },
    )
}

fn sent_texts(fake: &Fake) -> Vec<String> {
    fake.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some("send")).filter_map(|c| c.get(2).cloned()).collect()
}

#[test]
fn a_resumed_run_ends_with_the_open_findings_its_log_already_held_counted_and_catching_up_says_nothing() {
    let fake = Fake::new();
    let link = fake.link(true);
    // The log of the run before it rested: its second review left two open findings. The resumed run's last review adds none.
    link.catch_up(&[started(), workspace(2), phase_started(3), review_with_open(4, &["a.rs:1 one"], &["z.rs:3 far"])]);
    link.flush();
    assert!(sent_texts(&fake).is_empty(), "catching up says nothing: {:?}", fake.calls());
    feed(&link, &[review_with_open(5, &["a.rs:1 one"], &[]), finished(6)]);
    let sent = sent_texts(&fake);
    assert!(
        sent.iter().any(|t| t.starts_with("Run accepted with 2 open findings (1 in this run's work, 1 in code it did not change).")),
        "the findings of the history are counted: {sent:?}"
    );

    // With nothing open in the history the sentence is what it always was.
    let plain = Fake::new();
    let link = plain.link(true);
    link.catch_up(&[started(), workspace(2), phase_started(3), review_with_open(4, &[], &[])]);
    feed(&link, &[finished(5)]);
    let sent = sent_texts(&plain);
    assert!(sent.iter().any(|t| t.starts_with("Run accepted. Took ")), "{sent:?}");
}
