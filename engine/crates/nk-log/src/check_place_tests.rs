//! A check that ran on another machine says where on its finished line. A log written before the field existed still reads (as
//! "ran here"), a line for a check that ran here is byte for byte what it was, and the run's state keeps the place for each check.

use super::*;
use nk_core::{Event, EventKind, EventSink, RunId};

/// A `check_finished` line exactly as a log written before the field existed holds it.
const OLD_LINE: &str = r#"{"seq":1,"at_ms":5,"run":"run_a","phase":"build","attempt":1,"type":"check_finished","check":"tests","passed":true,"exit_code":0,"duration_ms":9,"output_tail":"ok"}"#;
const OLD_BASELINE: &str = r#"{"seq":1,"at_ms":5,"run":"run_a","phase":"build","attempt":null,"type":"baseline_finished","check":"tests","passed":false,"exit_code":1,"duration_ms":9,"output_tail":"no"}"#;

#[test]
fn a_log_line_from_before_the_field_reads_as_ran_here_and_is_written_back_unchanged() {
    for line in [OLD_LINE, OLD_BASELINE] {
        let event: Event = serde_json::from_str(line).unwrap();
        match &event.kind {
            EventKind::CheckFinished { place, .. } | EventKind::BaselineFinished { place, .. } => assert_eq!(place, &None),
            other => panic!("{other:?}"),
        }
        assert_eq!(serde_json::to_string(&event).unwrap(), line, "no place key is written for None");
    }
}

#[test]
fn a_line_with_a_place_reads_back_through_the_log_and_is_kept_by_the_state_of_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &RunId::from("run_a")).unwrap();
    let phase = nk_core::PhaseId::from("build");
    let finished = |check: &str, place: Option<&str>| EventKind::CheckFinished {
        check: check.into(),
        passed: true,
        exit_code: Some(0),
        duration_ms: 3,
        output_tail: "ok".into(),
        place: place.map(str::to_string),
    };
    log.emit(Some(&phase), Some(1), finished("tests", Some("nk-checks"))).unwrap();
    log.emit(Some(&phase), Some(1), finished("lint", None)).unwrap();
    let text = std::fs::read_to_string(log.path()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].contains("\"place\":\"nk-checks\""), "{}", lines[0]);
    assert!(!lines[1].contains("place"), "{}", lines[1]);
    let events = read_events(log.path()).unwrap();
    let state = RunState::fold(&events);
    let checks = &state.phases.iter().find(|p| p.id.as_str() == "build").unwrap().last_checks;
    let place_of = |name: &str| checks.iter().find(|c| c.name == name).unwrap().place.clone();
    assert_eq!((place_of("tests").as_deref(), place_of("lint")), (Some("nk-checks"), None));
    let json = serde_json::to_string(&state).unwrap();
    assert_eq!(serde_json::from_str::<RunState>(&json).unwrap(), state, "the state round-trips with the place");
    // The state of a check that ran here has no `place` key of its own (the run's `place` is another thing).
    let here = serde_json::to_value(RunState::fold(&events[1..])).unwrap();
    assert!(here["phases"][0]["last_checks"][0].get("place").is_none(), "{here}");
}
