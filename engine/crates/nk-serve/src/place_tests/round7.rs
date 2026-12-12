//! Round 7 of `nk-context` (the sixth outside review), item 5: when saving a new plan or saving the
//! person's feedback fails, the thread is told before the loop stops, in the way a start that cannot
//! be written down is: what could not be saved, why, and that nothing was run.

use super::*;

type Planner = dyn Fn(&PlanAsk, &CancelToken) -> Outcome<Plan> + Send + Sync;

#[test]
fn a_new_plan_that_cannot_be_saved_is_said_in_the_thread_before_the_loop_stops() {
    let world = World::new();
    let mut config = world.config();
    config.resume = Some(carried_on());
    // The planner is the last thing to run before the new plan is written down: from the moment it
    // answers, the state file cannot be written (its temporary file's place is a folder).
    let broken = world.dir.path().join("serve-state.json.tmp");
    let plan: Box<Planner> = Box::new(move |_ask, _cancel| {
        std::fs::create_dir_all(&broken).unwrap();
        planned()
    });
    let seen = Seen::default();
    let result = drive_with(&world, config, &seen, plan.as_ref(), |world| world.sends().iter().any(|s| s.contains("I could not save the new plan")));
    let sends = world.sends();
    assert!(sends.iter().all(|s| !s.starts_with("The plan for ") && !s.starts_with("The revised plan for ")), "the plan is not shown: {sends:?}");
    let said = sends.iter().find(|s| s.contains("I could not save the new plan")).cloned().unwrap_or_default();
    assert!(said.contains("Nothing was run.") && said.contains("serve-state.json"), "what, why and that nothing ran: {said}");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0, "and nothing ran");
    assert!(result.is_err(), "the state file cannot be trusted any more, so the loop itself ends, as it always did: {result:?}");
}

#[test]
fn feedback_that_cannot_be_saved_is_said_in_the_thread_before_the_loop_stops() {
    let world = World::new();
    // The question is put and stays open (the fake has no answer for it). The person answers with feedback
    // only once the question's id is written down and the state file can no longer be written: the test
    // breaks the state file and lets the fake's listing say the question was answered, and the loop finds
    // that answer on its next look. No timing is left to chance.
    world.set("answers", "");
    let mut config = world.config();
    config.resume = Some(carried_on());
    let broken = world.dir.path().join("serve-state.json.tmp");
    let started = AtomicBool::new(false);
    let seen = Seen::default();
    let result = drive_with(&world, config, &seen, &|_ask, _cancel| planned(), |world| {
        let saved = crate::state::StateFile::open(&world.dir.path().join("serve-state.json")).and_then(|state| state.get("task_1"));
        let asked = saved.ok().flatten().and_then(|entry| entry.carry).and_then(|carry| carry.asked).is_some_and(|question| !question.approval.is_empty());
        if asked && !started.swap(true, Ordering::SeqCst) {
            std::fs::create_dir_all(&broken).unwrap();
            world.set("approvals.json", r#"[{"id":"apr_1","status":"answered","title":"Run this plan?","thread_root":"msg_root","answer":"make it smaller","answered_by":"mem_joan"}]"#);
        }
        world.sends().iter().any(|s| s.contains("I could not save your feedback on the plan"))
    });
    let sends = world.sends();
    let said = sends.iter().find(|s| s.contains("I could not save your feedback on the plan")).cloned().unwrap_or_default();
    assert!(said.contains("Nothing was run.") && said.contains("serve-state.json"), "what, why and that nothing ran: {said}");
    assert!(sends.iter().all(|s| !s.starts_with("The revised plan for ")), "no revised plan was made: {sends:?}");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0, "and nothing ran");
    assert!(result.is_err(), "{result:?}");
}
