//! The answer record of the question "Carry on or drop it?" put for a run the hold paused: who answered what, and that the
//! run carried on, or was dropped.

use super::*;

/// The loop plays one paused run to the release question, which `answer` answers (as `mem_joan`). The record it left.
fn record_after(answer: &str) -> crate::state::AnswerRecord {
    let world = World::new("created");
    with_loop(&world, 6, Duration::from_millis(150), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.hold(true, 2, &[]);
        wait_for("nika run pause", || !world.calls_of("run", Some("pause")).is_empty());
        world.hold(false, 3, &[]);
        wait_for("the question's id is in the entry", || world.entry().and_then(|e| e.pause).and_then(|p| p.question).is_some_and(|q| q.approval == "apr_q1"));
        world.set("approval.json", &format!(r#"{{"id":"apr_q1","status":"answered","answer":"{answer}","answered_by":"mem_joan"}}"#));
        wait_for("the task is closed", || world.closing().is_some());
    });
    let state = StateFile::open(&world.dir.path().join("serve-state.json")).unwrap();
    state.answers().unwrap().into_iter().find(|record| record.kind == "hold").expect("a record of the release question")
}

#[test]
fn a_release_question_answered_carry_on_is_recorded_as_carried_on() {
    let record = record_after("carry on");
    assert_eq!((record.question.as_str(), record.task.as_str(), record.run.as_deref()), ("apr_q1", "task_1", Some(RUN)));
    assert_eq!((record.answer.as_deref(), record.by.as_deref()), (Some("carry on"), Some("joan")));
    assert_eq!(record.outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("carried_on"));
}

#[test]
fn a_release_question_answered_drop_it_is_recorded_as_dropped() {
    let record = record_after("drop it");
    assert_eq!(record.answer.as_deref(), Some("drop it"));
    assert_eq!(record.outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("dropped"));
}
