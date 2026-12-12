//! A run's place told to Nanika (`nika run place`) and the agent's state carrying where it works,
//! tested against a fake `nika` script that records every call. Flags are files in the
//! script's folder: `no-place` (`run place` is an unknown command) and `no-state-flags`
//! (`state` refuses `--folder`).
//!
//! Round 6 (item 6), the cause of the test that failed by chance
//! (`a_nika_without_run_place_is_said_once_and_never_called_again_in_this_process`, 4 runs of 100
//! when four copies of the module ran at the same time): it asserted that the run's events were
//! sent in exactly one `nika run append` call. The link sends what it has whenever it is told, so
//! under load it makes one call for the first events and another for the rest: the number of
//! calls is not a property of the link, the events being stored is. The fake now keeps what each
//! `append` was given and the test counts the events stored. The fake also writes each call's
//! record under a lock, so two calls made at the same moment can never run into each other,
//! whatever the size of a record.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::{MissionSpec, Named, PhaseKind, RunOutcome, Runtime, Tier};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
# One record per call, written whole: the append is done holding a lock (a folder made with `mkdir`,
# which only one process at a time can do).
us=$(printf '\037'); rs=$(printf '\036'); rec=""
for a in "$@"; do rec="$rec$a$us"; done
until mkdir "$dir/.lock" 2>/dev/null; do :; done
printf '%s' "$rec$rs" >> "$dir/calls.log"
rmdir "$dir/.lock"
case "$1" in
  send) echo '{"id":"msg_new"}' ;;
  state)
    if [ -f "$dir/no-state-flags" ]; then
      for a in "$@"; do
        if [ "$a" = "--folder" ]; then echo 'crew: unknown flag: --folder' >&2; exit 2; fi
      done
    fi
    echo '{}' ;;
  run)
    case "$2" in
      create) echo '{"id":"run_t"}' ;;
      append) cat >> "$dir/appended.jsonl"; echo '{}' ;;
      place)
        if [ -f "$dir/no-place" ]; then echo 'crew: unknown run command "place"; use create, append, show or events' >&2; exit 1; fi
        echo '{"run":"run_t"}' ;;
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

    fn link(&self) -> NikaLink {
        let mut config = NikaConfig::new(self.dir.path().join("crew"), "#runs");
        config.upload_pause = Duration::from_millis(10);
        config.upload_tries = 2;
        NikaLink::new(config).unwrap()
    }

    fn set(&self, flag: &str) {
        std::fs::write(self.dir.path().join(flag), "1").unwrap();
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        raw.split('\x1e')
            .filter(|record| !record.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                args
            })
            .collect()
    }

    fn with_verb(&self, verb: &str, second: Option<&str>) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|c| c.first().map(String::as_str) == Some(verb) && second.is_none_or(|s| c.get(1).map(String::as_str) == Some(s)))
            .collect()
    }

    /// How many events the fake was given by every `nika run append` together, however many calls
    /// it took.
    fn events_stored(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("appended.jsonl")).unwrap_or_default().lines().filter(|line| !line.trim().is_empty()).count()
    }
}

fn event(run: &str, seq: u64, phase: Option<&str>, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 + seq, run: RunId::from(run), phase: phase.map(Into::into), attempt: None, kind }
}

/// The events of a run that works in a workspace and records its place, up to the end.
fn run_events(run: &str, with_place: bool) -> Vec<Event> {
    let spec = MissionSpec { title: "T".into(), repo: Some("/home/example/dev/crew".into()), base: None, allow_unchecked: true, phases: vec![] };
    let mut events = vec![
        event(run, 1, None, EventKind::RunStarted { title: "T".into(), repo: spec.repo.clone(), phases: vec!["build".into()], spec, effort_recorded: false }),
        event(run, 2, None, EventKind::WorkspaceReady { path: "/wt/run".into(), branch: "nk/run".into(), base_commit: "f00ba4".into() }),
    ];
    if with_place {
        events.push(event(
            run,
            3,
            None,
            EventKind::PlaceRecorded {
                repository: Some(Named { id: Some("repo_9".into()), name: "crew".into() }),
                machine: Some(Named { id: Some("mch_2".into()), name: "Mac".into() }),
                base_ref: Some("origin/lead/trunk".into()),
                target: Some("lead/trunk".into()),
                target_commit: Some("a1b2c3d".into()),
            },
        ));
    }
    let next = events.len() as u64 + 1;
    events.push(event(run, next, Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work }));
    events.push(event(
        run,
        next + 1,
        Some("build"),
        EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None },
    ));
    events.push(event(run, next + 2, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }));
    events
}

fn feed(link: &NikaLink, events: &[Event]) {
    for event in events {
        link.on_event(event);
    }
    link.flush();
}

#[test]
fn the_place_goes_to_nika_after_the_run_is_made_with_a_flag_for_each_thing_that_is_known() {
    let fake = Fake::new();
    let link = fake.link();
    feed(&link, &run_events("run_a", true));

    let places = fake.with_verb("run", Some("place"));
    assert_eq!(
        places,
        vec![vec![
            "run", "place", "run_a", "--repository", "repo_9", "--machine", "mch_2", "--base-commit", "f00ba4", "--base-ref", "origin/lead/trunk",
            "--target", "lead/trunk", "--target-commit", "a1b2c3d"
        ]]
    );
    let order: Vec<String> = fake.with_verb("run", None).iter().filter_map(|c| c.get(1).cloned()).collect();
    let create = order.iter().position(|v| v == "create").unwrap();
    let place = order.iter().position(|v| v == "place").unwrap();
    assert!(create < place, "the run exists before its place is sent: {order:?}");
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());
}

#[test]
fn only_the_known_flags_are_sent() {
    let fake = Fake::new();
    let link = fake.link();
    let mut events = run_events("run_a", false);
    // A place that knows only the branch the work lands in, and names with no ids.
    events.insert(
        2,
        event(
            "run_a",
            3,
            None,
            EventKind::PlaceRecorded {
                repository: Some(Named { id: None, name: "crew".into() }),
                machine: Some(Named { id: None, name: "Mac".into() }),
                base_ref: None,
                target: Some("main".into()),
                target_commit: None,
            },
        ),
    );
    for (i, e) in events.iter_mut().enumerate() {
        e.seq = i as u64 + 1;
    }
    feed(&link, &events);
    assert_eq!(fake.with_verb("run", Some("place")), vec![vec!["run", "place", "run_a", "--base-commit", "f00ba4", "--target", "main"]]);
}

#[test]
fn a_run_that_recorded_no_place_sends_none() {
    let fake = Fake::new();
    let link = fake.link();
    feed(&link, &run_events("run_a", false));
    assert!(fake.with_verb("run", Some("place")).is_empty());
}

#[test]
fn a_nika_without_run_place_is_said_once_and_never_called_again_in_this_process() {
    let fake = Fake::new();
    fake.set("no-place");
    let link = fake.link();
    let first = run_events("run_a", true);
    feed(&link, &first);
    assert_eq!(fake.with_verb("run", Some("place")).len(), 1);
    let warnings = link.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("no `run place` command"), "{warnings:?}");
    // The run's events were still stored, in however many calls the link made.
    assert!(!fake.with_verb("run", Some("append")).is_empty());
    assert_eq!(fake.events_stored(), first.len());

    // Another run, on a link made later, does not ask again.
    let second = fake.link();
    feed(&second, &run_events("run_b", true));
    assert_eq!(fake.with_verb("run", Some("place")).len(), 1, "no more calls");
    assert!(second.warnings().is_empty(), "{:?}", second.warnings());
}

#[test]
fn while_a_run_works_the_agents_state_says_where_and_when_it_ends_that_is_cleared() {
    let fake = Fake::new();
    let link = fake.link();
    feed(&link, &run_events("run_a", true));

    let states = fake.with_verb("state", None);
    // RunStarted: no workspace yet, so no flags.
    assert_eq!(states[0], ["state", "working", "--note", "starting T"]);
    // The attempt: where the agent works. The repository is Nanika's name for it.
    assert_eq!(
        states[1],
        ["state", "working", "--note", "working on build, attempt 1 on m", "--folder", "/wt/run", "--repo", "crew", "--branch", "nk/run"]
    );
    // The end: cleared with empty values.
    assert_eq!(states[2], ["state", "done", "--note", "run accepted", "--folder", "", "--repo", "", "--branch", ""]);
}

#[test]
fn with_no_name_from_nika_the_repository_is_named_by_its_folder() {
    let fake = Fake::new();
    let link = fake.link();
    feed(&link, &run_events("run_a", false));
    let states = fake.with_verb("state", None);
    assert_eq!(
        states[1],
        ["state", "working", "--note", "working on build, attempt 1 on m", "--folder", "/wt/run", "--repo", "crew", "--branch", "nk/run"]
    );
}

#[test]
fn a_run_that_never_had_a_workspace_leaves_the_state_exactly_as_it_was() {
    let fake = Fake::new();
    let link = fake.link();
    let events: Vec<Event> = run_events("run_a", false).into_iter().filter(|e| !matches!(e.kind, EventKind::WorkspaceReady { .. })).collect();
    feed(&link, &events);
    for state in fake.with_verb("state", None) {
        assert!(!state.contains(&"--folder".to_string()), "{state:?}");
    }
}

#[test]
fn a_nika_that_does_not_take_the_state_flags_gets_the_plain_command_from_then_on() {
    let fake = Fake::new();
    fake.set("no-state-flags");
    let link = fake.link();
    feed(&link, &run_events("run_a", true));
    let states = fake.with_verb("state", None);
    // The refused call, then the same state without flags; later states are plain at once.
    assert_eq!(states[1][..3], ["state", "working", "--note"]);
    assert!(states[1].contains(&"--folder".to_string()), "{:?}", states[1]);
    assert_eq!(states[2], ["state", "working", "--note", "working on build, attempt 1 on m"]);
    assert_eq!(states[3], ["state", "done", "--note", "run accepted"]);
    assert_eq!(states.len(), 4, "{states:?}");
}

fn place_event(run: &str, seq: u64) -> Event {
    event(
        run,
        seq,
        None,
        EventKind::PlaceRecorded {
            repository: Some(Named { id: Some("repo_9".into()), name: "crew".into() }),
            machine: Some(Named { id: Some("mch_2".into()), name: "Mac".into() }),
            base_ref: Some("lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        },
    )
}

/// Round 4, item 1. Since round 3 the engine writes the place right BEFORE the workspace event,
/// so the uploader can look at a place when the base commit is not known yet.
#[test]
fn a_place_that_arrives_before_the_workspace_waits_for_it_and_is_sent_once_with_the_base_commit() {
    let fake = Fake::new();
    let link = fake.link();
    let spec = MissionSpec { title: "T".into(), repo: Some("/home/example/dev/crew".into()), base: None, allow_unchecked: true, phases: vec![] };
    let started = event("run_a", 1, None, EventKind::RunStarted { title: "T".into(), repo: spec.repo.clone(), phases: vec![], spec, effort_recorded: false });
    // Everything up to the place is flushed first, so the uploader certainly looks at the
    // place with no workspace known.
    feed(&link, &[started, place_event("run_a", 2)]);
    assert!(fake.with_verb("run", Some("place")).is_empty(), "sent before the base commit is known: {:?}", fake.calls());
    assert!(link.warnings().is_empty(), "a place waiting for its workspace is not a failure: {:?}", link.warnings());

    feed(&link, &[event("run_a", 3, None, EventKind::WorkspaceReady { path: "/wt/run".into(), branch: "nk/run".into(), base_commit: "f00ba4".into() })]);
    feed(&link, &[event("run_a", 4, None, EventKind::RunFinished { outcome: RunOutcome::Accepted })]);
    assert_eq!(
        fake.with_verb("run", Some("place")),
        vec![vec![
            "run", "place", "run_a", "--repository", "repo_9", "--machine", "mch_2", "--base-commit", "f00ba4", "--base-ref", "lead/trunk", "--target",
            "lead/trunk", "--target-commit", "a1b2c3d"
        ]],
        "once, with the base commit"
    );
}

#[test]
fn a_run_that_ends_with_no_workspace_sends_the_place_it_has() {
    let fake = Fake::new();
    let link = fake.link();
    let spec = MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    let started = event("run_a", 1, None, EventKind::RunStarted { title: "T".into(), repo: None, phases: vec![], spec, effort_recorded: false });
    feed(&link, &[started, place_event("run_a", 2)]);
    assert!(fake.with_verb("run", Some("place")).is_empty(), "not yet: the run may still get a workspace");
    feed(&link, &[event("run_a", 3, None, EventKind::RunFinished { outcome: RunOutcome::Accepted })]);
    assert_eq!(
        fake.with_verb("run", Some("place")),
        vec![vec![
            "run", "place", "run_a", "--repository", "repo_9", "--machine", "mch_2", "--base-ref", "lead/trunk", "--target", "lead/trunk", "--target-commit",
            "a1b2c3d"
        ]]
    );
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());
}
