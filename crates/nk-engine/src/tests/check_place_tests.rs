//! A check that did not run on this Mac says where it ran, and the checker's notes are written on the phase.
//!
//! The engine runs nothing itself: these tests use a checker that answers as `nk-remote`'s does, with a `place` and some notes, and read
//! what the engine wrote. A checker with nothing to say leaves the log exactly as it was.

use super::*;

/// A checker that answers every check with the same place and notes.
struct Placed {
    passed: bool,
    place: Option<String>,
    notes: Vec<(Level, String)>,
}

impl Checker for Placed {
    fn run(&self, _: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
        let mut result = if self.passed { passing() } else { failing("it failed there") };
        result.place = self.place.clone();
        result.notes = self.notes.clone();
        Ok(result)
    }
}

/// Runs a one-phase mission with `checker` (and the baseline `baseline`); returns the run's outcome and its events.
fn run_with(checker: Placed, baseline: Baseline) -> (RunOutcome, Vec<Event>) {
    let mut h = Harness::new();
    h.policy.baseline = baseline;
    let sink: Arc<dyn EventSink> = h.sink.clone();
    let log = h.dir.path().join("events.jsonl");
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker: Arc::new(checker),
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    let mut one = work("build", &[]);
    one.max_attempts = Some(1);
    let outcome = engine.run(&mission(vec![one]), &CancelToken::new()).unwrap().outcome;
    (outcome, h.events())
}

fn index(events: &[Event], wanted: impl Fn(&EventKind) -> bool) -> usize {
    events.iter().position(|e| wanted(&e.kind)).expect("the event is in the log")
}

fn note_texts(events: &[Event]) -> Vec<(Level, String, Option<u32>)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Note { level, message } => Some((*level, message.clone(), e.attempt)),
            _ => None,
        })
        .collect()
}

#[test]
fn the_place_is_copied_to_the_finished_event_and_the_notes_are_written_just_before_it_in_order() {
    let notes = vec![(Level::Info, "sent 3 file(s), 1.2 KB to nk-checks in 0.4 s".to_string()), (Level::Warn, "check x: a second thing".to_string())];
    let (outcome, events) = run_with(Placed { passed: true, place: Some("nk-checks".into()), notes: notes.clone() }, Baseline::Off);
    assert_eq!(outcome, RunOutcome::Accepted);
    let finished = index(&events, |k| matches!(k, EventKind::CheckFinished { .. }));
    let EventKind::CheckFinished { place, passed, .. } = &events[finished].kind else { unreachable!() };
    assert_eq!((place.as_deref(), *passed), (Some("nk-checks"), true));
    assert_eq!(
        note_texts(&events),
        [(Level::Info, notes[0].1.clone(), Some(1)), (Level::Warn, notes[1].1.clone(), Some(1))],
        "each note is a Note on the phase's attempt, in the order the checker gave them"
    );
    assert!(matches!(events[finished - 1].kind, EventKind::Note { .. }) && matches!(events[finished - 2].kind, EventKind::Note { .. }), "the notes come just before the finished event");
    assert!(index(&events, |k| matches!(k, EventKind::CheckStarted { .. })) < finished - 2);
    assert_eq!(events[finished - 1].phase.as_ref().map(ToString::to_string).as_deref(), Some("build"));
}

#[test]
fn a_checker_with_nothing_to_say_leaves_the_log_as_it_was_and_the_line_has_no_place() {
    let (outcome, events) = run_with(Placed { passed: true, place: None, notes: Vec::new() }, Baseline::Off);
    assert_eq!(outcome, RunOutcome::Accepted);
    assert!(note_texts(&events).is_empty(), "no notes");
    let finished = events.iter().find(|e| matches!(e.kind, EventKind::CheckFinished { .. })).unwrap();
    let line = serde_json::to_string(finished).unwrap();
    assert!(!line.contains("\"place\""), "no place on the line: {line}");
}

#[test]
fn a_failed_check_there_keeps_its_place_and_notes_and_fails_the_phase() {
    let (outcome, events) = run_with(Placed { passed: false, place: Some("nk-checks".into()), notes: vec![(Level::Info, "it failed there".to_string())] }, Baseline::Off);
    assert!(matches!(outcome, RunOutcome::Failed { .. }), "{outcome:?}");
    let EventKind::CheckFinished { place, passed, .. } = &events[index(&events, |k| matches!(k, EventKind::CheckFinished { .. }))].kind else { unreachable!() };
    assert_eq!((place.as_deref(), *passed), (Some("nk-checks"), false));
    assert_eq!(note_texts(&events).len(), 1);
}

#[test]
fn a_baseline_check_copies_its_place_and_writes_its_notes_without_an_attempt() {
    let (_, events) = run_with(Placed { passed: false, place: Some("nk-checks".into()), notes: vec![(Level::Warn, "before the work".to_string())] }, Baseline::Record);
    let baseline = index(&events, |k| matches!(k, EventKind::BaselineFinished { .. }));
    let EventKind::BaselineFinished { place, .. } = &events[baseline].kind else { unreachable!() };
    assert_eq!(place.as_deref(), Some("nk-checks"));
    let note = &events[baseline - 1];
    assert!(matches!(&note.kind, EventKind::Note { level: Level::Warn, message } if message == "before the work"), "{note:?}");
    assert_eq!(note.attempt, None, "a baseline check belongs to no attempt");
    assert!(index(&events, |k| matches!(k, EventKind::AttemptStarted { .. })) > baseline, "the baseline ran before the first attempt");
}
