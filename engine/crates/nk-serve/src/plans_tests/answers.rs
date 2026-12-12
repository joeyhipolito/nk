//! The answer records of the plan questions, through the loop with the numbered fake `nika` of this module:
//! a plan answered with words is planned again and names the new question; the one answered `run` gets its run.

use super::*;

#[test]
fn a_plan_answered_with_words_is_planned_again_and_names_the_next_question_and_the_one_answered_run_gets_its_run() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(0u8);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if *step == 0 && all_asked(w, 1) {
            *step = 1;
            w.answer(1, "make it smaller", "mem_joan", 10);
        }
        if *step == 1 && open_question(w, 1).as_deref() == Some("apr_2") {
            *step = 2;
            w.answer(2, "run", "mem_joan", 20);
        }
        w.closed(1).is_some()
    });
    let all = world.state().answers().unwrap();
    assert_eq!(all.len(), 2, "{all:#?}");
    assert_eq!((all[0].question.as_str(), all[0].kind.as_str(), all[0].answer.as_deref(), all[0].by.as_deref()), ("apr_1", "plan", Some("make it smaller"), Some("joan")));
    assert_eq!(all[0].answered_at, Some(10), "the time Nanika gives the answer");
    let again = all[0].outcome.as_ref().unwrap();
    assert_eq!((again.what.as_str(), again.question.as_deref()), ("planned_again", Some("apr_2")), "the new plan's question");
    assert_eq!((all[1].question.as_str(), all[1].answer.as_deref(), all[1].answered_at), ("apr_2", Some("run"), Some(20)));
    let run = all[1].outcome.as_ref().unwrap();
    assert_eq!(run.what, "run");
    assert!(run.run.is_some() && run.ended.is_some(), "the run it started, and how it ended: {run:?}");
}
