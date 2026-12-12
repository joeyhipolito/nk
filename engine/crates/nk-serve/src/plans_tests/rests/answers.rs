//! The answer records of the question a run rests on: the answer, who gave it, the run, and what came of it.

use super::super::beside::{ONE, say_run};
use super::*;

#[test]
fn the_question_a_run_rests_on_is_recorded_with_its_run_its_answer_and_that_the_run_carried_on() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let answered = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut answered = answered.lock().unwrap();
        if rests_on_a_question(w) && !*answered {
            *answered = true;
            w.answer(rest_question(w, 1), "keep going", "mem_joan", 300);
        }
        w.closed(1).is_some()
    });
    let all = world.state().answers().unwrap();
    let asked: Vec<&crate::state::AnswerRecord> = all.iter().filter(|record| record.kind == "rest").collect();
    assert_eq!(asked.len(), 1, "{all:#?}");
    let record = asked[0];
    assert_eq!((record.task.as_str(), record.run.as_deref()), ("task_1", Some("run_r1")));
    assert_eq!((record.answer.as_deref(), record.by.as_deref(), record.answered_at), (Some("keep going"), Some("joan"), Some(300)));
    assert_eq!(record.outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("carried_on"));
    assert!(all.iter().any(|record| record.kind == "plan"), "and the plan's own question has its record");
}

#[test]
fn a_run_stopped_by_a_person_while_it_rests_is_recorded_as_stopped_by_that_person_and_its_question_as_withdrawn() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let stopped = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut stopped = stopped.lock().unwrap();
        if rests_on_a_question(w) && !*stopped {
            *stopped = true;
            let hold = serde_json::json!({ "seq": 1, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
            let stop = serde_json::json!({ "run_id": "run_r1", "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 7 });
            w.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
        }
        w.closed(1).is_some()
    });
    let all = world.state().answers().unwrap();
    let rested = all.iter().find(|record| record.kind == "rest").unwrap();
    assert_eq!(rested.answer, None);
    assert_eq!(rested.outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("withdrawn"));
    let plan = all.iter().find(|record| record.kind == "plan").unwrap();
    let ended = plan.outcome.as_ref().and_then(|outcome| outcome.ended.clone()).unwrap();
    assert_eq!((ended.how.as_str(), ended.by.as_deref()), ("stopped", Some("joan")), "{plan:#?}");
}
