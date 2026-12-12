//! `AttemptStarted` records the effort the program was given. A log written before the field existed still reads, and
//! a line written without an effort is byte for byte what it was.

use super::*;
use nk_core::{Event, EventKind, EventSink, RunId, Runtime, Tier};

/// An `attempt_started` line exactly as a log written before the field existed holds it.
const OLD_LINE: &str = r#"{"seq":1,"at_ms":5,"run":"run_a","phase":"build","attempt":1,"type":"attempt_started","runtime":"claude","model":"sonnet","tier":"work"}"#;

#[test]
fn a_log_line_from_before_the_field_reads_as_no_effort() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(EVENTS_FILE);
    std::fs::write(&path, format!("{OLD_LINE}\n")).unwrap();
    let events = read_events(&path).unwrap();
    match &events[0].kind {
        EventKind::AttemptStarted { effort, model, .. } => assert_eq!((effort.as_deref(), model.as_str()), (None, "sonnet")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_line_written_with_no_effort_is_byte_for_byte_the_old_line_and_one_with_an_effort_reads_back() {
    let old: Event = serde_json::from_str(OLD_LINE).unwrap();
    assert_eq!(serde_json::to_string(&old).unwrap(), OLD_LINE, "no effort key is written for None");

    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &RunId::from("run_a")).unwrap();
    let kind = |effort: Option<&str>| EventKind::AttemptStarted {
        runtime: Runtime::Claude,
        model: "sonnet".into(),
        tier: Tier::Work,
        effort: effort.map(str::to_string),
    };
    let phase = nk_core::PhaseId::from("build");
    log.emit(Some(&phase), Some(1), kind(None)).unwrap();
    log.emit(Some(&phase), Some(2), kind(Some("low"))).unwrap();
    let text = std::fs::read_to_string(log.path()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(!lines[0].contains("effort"), "{}", lines[0]);
    assert!(lines[1].contains(r#""effort":"low""#), "{}", lines[1]);
    let back = read_events(log.path()).unwrap();
    let words: Vec<Option<String>> = back
        .into_iter()
        .map(|e| match e.kind {
            EventKind::AttemptStarted { effort, .. } => effort,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(words, [None, Some("low".to_string())]);
}

fn run_started(effort_recorded: bool) -> EventKind {
    let spec = nk_core::MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    EventKind::RunStarted { title: "t".into(), repo: None, phases: vec![], spec, effort_recorded }
}

#[test]
fn a_run_started_line_from_before_the_marker_reads_as_not_recorded_and_a_false_marker_writes_no_key() {
    let old = Event { seq: 1, at_ms: 5, run: RunId::from("run_a"), phase: None, attempt: None, kind: run_started(false) };
    let line = serde_json::to_string(&old).unwrap();
    assert!(!line.contains("effort_recorded"), "no key for false, so the line is what it always was: {line}");
    let back: Event = serde_json::from_str(&line).unwrap();
    assert_eq!(back, old, "a line without the key reads as false");
    // True is written and read back.
    let on = Event { kind: run_started(true), ..old };
    let line = serde_json::to_string(&on).unwrap();
    assert!(line.contains(r#""effort_recorded":true"#), "{line}");
    assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), on);
}
