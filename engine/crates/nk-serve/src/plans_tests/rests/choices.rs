//! What each answer does, in the questions a loop puts to a `nika` that takes the flags: the plan's question and the question
//! a run asks (its budget). A `nika` whose help does not name `--choices` is given none of it.

use super::*;
use crate::fakenika::{Said, carried};

const HELP_WITH_CHOICES: &str = "Agents: state, tasks, task, ask (--options and/or --text, --run, --choices, --summary, --about), screen put\n";

/// A loop with one task whose run asks the budget question and rests on it; every `ask` the fake `nika` was given.
fn asks_of_a_run_that_asks(help: &str) -> Vec<Vec<String>> {
    let world = World::new(1);
    world.set("help.txt", help);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        rests_on_a_question(w)
    });
    world.calls_of("ask")
}

fn said(label: &str, does: &str, risky: bool) -> Said {
    Said { label: label.into(), does: does.into(), risky }
}

#[test]
fn a_nika_that_takes_choices_is_given_them_with_the_plan_question_and_the_budget_question() {
    let asks = asks_of_a_run_that_asks(HELP_WITH_CHOICES);
    let plan = asks.iter().find(|call| call.get(1).is_some_and(|title| title.starts_with("Run the plan for"))).expect("the plan was asked about");
    let plan = carried(plan);
    assert_eq!(plan.about.as_deref(), Some("plan"));
    assert_eq!(plan.choices, Some(vec![said("Run it", "Starts now, or takes its turn when another run is going.", false), said("Drop it", "Nothing is run.", false)]));
    assert_eq!(plan.summary, None, "only the delivery has a summary");

    let budget = asks.iter().find(|call| call.get(1).is_some_and(|title| title.ends_with(QUESTION))).expect("the run asked its budget question");
    assert_eq!(arg_after(budget, "--options").as_deref(), Some("keep going,stop"), "the options' words are the engine's, as before");
    let budget = carried(budget);
    assert_eq!(budget.about.as_deref(), Some("budget"));
    assert_eq!(
        budget.choices,
        Some(vec![said("Keep going", "The run carries on with phase build.", false), said("Stop", "The run ends. Its finished work stays on its branch.", false)])
    );
    assert_eq!(budget.summary, None);
}

#[test]
fn a_nika_whose_help_has_no_choices_is_given_none_of_the_three_flags() {
    let asks = asks_of_a_run_that_asks(HELP_WITH_RUN);
    assert!(asks.len() >= 2, "the plan and the budget were asked: {asks:?}");
    for call in &asks {
        assert!(!call.iter().any(|arg| arg == "--choices" || arg == "--summary" || arg == "--about"), "{call:?}");
    }
}
