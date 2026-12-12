//! Round 8 (the seventh outside review): when the cleaner changes the mission text or a check as it
//! stores them, the run's first line says so, so a resume can refuse a run whose log does not hold
//! the exact mission. A mission the cleaner did not touch has a plain first line.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::env::Cleaner;
use nk_core::{CheckSpec, Level, MissionSpec, PhaseKind, PhaseSpec};
use std::ffi::OsString;

const SECRET: &str = "ghp_0123456789abcdef";

fn door() -> Door {
    Door::new(Cleaner::from_vars([(OsString::from("GH_TOKEN"), OsString::from(SECRET)), (OsString::from("AWS_REGION"), OsString::from("eu-central-1"))]))
}

fn rid() -> RunId {
    RunId::new(1_700_000_000_000, 8)
}

fn spec(objective: &str, check: &str) -> MissionSpec {
    MissionSpec {
        title: "deploy".into(),
        repo: None,
        base: None,
        allow_unchecked: false,
        phases: vec![PhaseSpec {
            id: "ship".into(),
            kind: PhaseKind::Work,
            objective: objective.into(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![CheckSpec { name: "up".into(), argv: vec!["curl".into(), check.into()], timeout_secs: 5 }],
            max_attempts: None,
            timeout_secs: None,
        }],
    }
}

fn started(spec: MissionSpec) -> EventKind {
    EventKind::RunStarted { title: spec.title.clone(), repo: None, phases: vec!["ship".into()], spec, effort_recorded: false }
}

fn first_line(log: &RunLog) -> String {
    fs::read_to_string(log.path()).unwrap().lines().next().unwrap().to_string()
}

fn altered(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).unwrap().get(MISSION_ALTERED_FIELD) == Some(&serde_json::Value::Bool(true))
}

#[test]
fn a_dropped_value_in_the_mission_text_is_said_in_the_first_line_and_the_log_still_reads() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &rid()).unwrap().with_door(door());
    log.emit(None, None, started(spec("deploy to eu-central-1", "https://h/health"))).unwrap();
    let line = first_line(&log);
    assert!(altered(&line), "the first line says the stored mission is not the exact one: {line}");
    assert!(line.contains("deploy to [redacted]") && !line.contains("eu-central-1"), "{line}");
    let events = read_events(log.path()).unwrap();
    assert_eq!(events.len(), 1, "a reader that reads events ignores the field");
    assert!(matches!(&events[0].kind, EventKind::RunStarted { spec, .. } if spec.phases[0].objective == "deploy to [redacted]"));
    // Reopened, the log carries on and keeps its first line.
    drop(log);
    let again = RunLog::open(dir.path().join(rid().as_str()).join(EVENTS_FILE)).unwrap().with_door(door());
    again.emit(None, None, EventKind::Note { level: Level::Info, message: "later".into() }).unwrap();
    assert!(altered(&first_line(&again)));
    assert_eq!(read_events(again.path()).unwrap().len(), 2);
}

#[test]
fn a_password_in_a_checks_command_is_said_in_the_first_line_too() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &rid()).unwrap().with_door(door());
    log.emit(None, None, started(spec("make the build pass", "https://u:hunter2@h/health"))).unwrap();
    let line = first_line(&log);
    assert!(altered(&line), "{line}");
    assert!(!line.contains("hunter2"), "{line}");
}

#[test]
fn a_mission_the_cleaner_did_not_touch_has_a_plain_first_line() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &rid()).unwrap().with_door(door());
    log.emit(None, None, started(spec("make the build pass", "https://h/health"))).unwrap();
    let line = first_line(&log);
    assert!(!line.contains(MISSION_ALTERED_FIELD), "nothing to say: {line}");
    let plain = serde_json::to_string(&read_events(log.path()).unwrap()[0]).unwrap();
    assert_eq!(line, plain, "the line is exactly what an event is");
}

#[test]
fn only_the_start_of_a_run_carries_the_field_and_a_secret_in_another_event_does_not_make_one() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &rid()).unwrap().with_door(door());
    log.emit(None, None, started(spec("make the build pass", "https://h/health"))).unwrap();
    log.emit(None, None, EventKind::Note { level: Level::Warn, message: format!("deploy to eu-central-1 with {SECRET}") }).unwrap();
    let text = fs::read_to_string(log.path()).unwrap();
    assert!(!text.contains(MISSION_ALTERED_FIELD), "{text}");
    assert!(!text.contains(SECRET) && !text.contains("eu-central-1"), "{text}");
}
