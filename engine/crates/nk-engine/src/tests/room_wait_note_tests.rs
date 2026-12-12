//! A wait for room on this Mac that a checker left as a note is written on the phase's
//! check, before the command starts; a checker with nothing to say leaves the log as it was.
//!
//! The engine does not wait for room (`nk-check` does). These tests use checkers that behave as
//! `ProcessChecker` does with a room: they leave notes on the calling thread with
//! `nk_room::record_wait_note`, then tell the engine the command is about to start and has started.

use super::*;
use nk_room::WaitNote;

/// Leaves `notes` as `ProcessChecker` does once it has had its room, then starts its "command".
struct AfterAWait {
    notes: Vec<WaitNote>,
}

impl Checker for AfterAWait {
    fn run(&self, _: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
        Ok(passing())
    }
    fn run_with(&self, _: &CheckSpec, _: &Path, _: &CancelToken, _: &[(&str, &str)], started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        for note in &self.notes {
            nk_room::record_wait_note(note.clone());
        }
        started(0, 0, 7)?;
        started(11, 22, 7)?;
        Ok(passing())
    }
}

/// Runs a one-phase mission with `checker` and returns the log.
fn run_with_checker(checker: Arc<dyn Checker>, spec: &MissionSpec) -> Vec<Event> {
    let h = Harness::new();
    let sink: Arc<dyn EventSink> = h.sink.clone();
    let log = h.dir.path().join("events.jsonl");
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker,
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    assert_eq!(engine.run(spec, &CancelToken::new()).unwrap().outcome, RunOutcome::Accepted);
    h.events()
}

fn notes_of(events: &[Event]) -> Vec<(Level, Option<String>, Option<u32>, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Note { level, message } => Some((*level, e.phase.as_ref().map(ToString::to_string), e.attempt, message.clone())),
            _ => None,
        })
        .collect()
}

fn position(events: &[Event], wanted: impl Fn(&EventKind) -> bool) -> usize {
    events.iter().position(|e| wanted(&e.kind)).expect("the event is in the log")
}

#[test]
fn a_long_wait_is_written_on_the_phase_before_the_command_starts() {
    let wait = WaitNote { without_room: false, text: "waited 2m 10s for room on this Mac (held by lane-a)".into() };
    let events = run_with_checker(Arc::new(AfterAWait { notes: vec![wait.clone()] }), &mission(vec![work("build", &[])]));
    assert_eq!(notes_of(&events), [(Level::Info, Some("build".to_string()), Some(1), wait.text.clone())]);
    let note = position(&events, |k| matches!(k, EventKind::Note { .. }));
    let started = position(&events, |k| matches!(k, EventKind::CheckStarted { .. }));
    let process = position(&events, |k| matches!(k, EventKind::ProcessStarted { .. }));
    let finished = position(&events, |k| matches!(k, EventKind::CheckFinished { .. }));
    assert!(started < note && note < process && process < finished, "check started, then the note, then the command, then the end: {started} {note} {process} {finished}");
}

#[test]
fn a_check_that_ran_without_room_is_a_warning() {
    let wait = WaitNote { without_room: true, text: "waited 1h 0m 0s for room on this Mac (held by lane-a), then ran without it".into() };
    let events = run_with_checker(Arc::new(AfterAWait { notes: vec![wait.clone()] }), &mission(vec![work("build", &[])]));
    assert_eq!(notes_of(&events), [(Level::Warn, Some("build".to_string()), Some(1), wait.text)]);
}

#[test]
fn a_checker_with_nothing_to_say_leaves_no_note() {
    let events = run_with_checker(Arc::new(AfterAWait { notes: vec![] }), &mission(vec![work("build", &[])]));
    assert!(notes_of(&events).is_empty(), "{:?}", notes_of(&events));
    // The checks that never had a room (every test of the earlier rounds) write what they wrote.
    let plain = run_with_checker(Arc::new(FakeChecker::default()), &mission(vec![work("build", &[])]));
    assert!(notes_of(&plain).is_empty());
}

/// Leaves a note and ends without ever telling the engine its command started (as a checker does that
/// fails before it starts one); its next call tells and leaves nothing.
struct LeavesOneBehind {
    calls: AtomicUsize,
}

impl Checker for LeavesOneBehind {
    fn run(&self, _: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
        Ok(passing())
    }
    fn run_with(&self, _: &CheckSpec, _: &Path, _: &CancelToken, _: &[(&str, &str)], started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            nk_room::record_wait_note(WaitNote { without_room: false, text: "left behind".into() });
            return Ok(passing());
        }
        started(0, 0, 7)?;
        started(11, 22, 7)?;
        Ok(passing())
    }
}

#[test]
fn a_note_that_was_never_written_is_not_written_as_the_next_checks() {
    let events = run_with_checker(Arc::new(LeavesOneBehind { calls: AtomicUsize::new(0) }), &mission(vec![work("one", &[]), work("two", &["one"])]));
    assert!(notes_of(&events).is_empty(), "{:?}", notes_of(&events));
}
