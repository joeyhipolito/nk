//! A question names its work. The plan's question is titled `Run the plan for "{name}"?`, where
//! the name is the plan's own title; a question that was put before names were added (under `Run this plan?`) is found
//! again and never asked a second time; and the engine's own words stay the engine's. Same fake `nika`, planner
//! and runner as the parent.

use super::*;

/// The questions about plans that were put, with the title Nanika was given.
fn plan_titles(world: &World) -> Vec<String> {
    world.calls_of("ask").iter().filter_map(|call| call.get(1).cloned()).collect()
}

/// A loop that died after it said the plan and started the question: the marker says it may exist, and the id is not written.
fn seed_put_not_written(world: &World, plan: SavedPlan) {
    world.seed(1, Carry { plan: Some(plan), asked: Some(PlanQuestion { approval: String::new(), put: true, cancelled: 0 }), ..Carry::default() });
}

#[test]
fn the_plan_question_is_titled_with_the_plans_name_and_nothing_else_of_it_changes() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| open_question(w, 1).is_some());
    let asks = world.calls_of("ask");
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(asks[0][1], "Run the plan for \"mission for Do 1\"?");
    assert_eq!(arg_after(&asks[0], "--options").as_deref(), Some("run,stop"));
    assert_eq!(arg_after(&asks[0], "--thread").as_deref(), Some("msg_t1"));
    assert!(asks[0].iter().any(|arg| arg == "--text"), "feedback is still invited: {:?}", asks[0]);
    assert!(!asks[0].iter().any(|arg| arg == "--wait"), "and it is not waited for: {:?}", asks[0]);
}

#[test]
fn two_plans_are_told_apart_by_their_titles() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| all_asked(w, 2));
    assert_eq!(plan_titles(&world), ["Run the plan for \"mission for Do 1\"?", "Run the plan for \"mission for Do 2\"?"]);
}

#[test]
fn a_plan_with_a_long_name_is_asked_about_under_the_name_cut_at_sixty_characters() {
    let world = World::new(1);
    let mut plan = World::saved_plan(1, true);
    plan.spec.title = format!("Add a parser\nfor {}", "very ".repeat(30));
    world.seed(1, Carry { plan: Some(plan), asked: Some(PlanQuestion::default()), ..Carry::default() });
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| open_question(w, 1).is_some());
    let titles = plan_titles(&world);
    assert_eq!(titles.len(), 1, "{titles:?}");
    let name: String = format!("Add a parser for {}", "very ".repeat(30)).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(59).collect();
    assert_eq!(titles[0], format!("Run the plan for \"{name}…\"?"), "one line, sixty characters, the rest of the title whole");
    assert!(titles[0].chars().count() <= 200);
}

#[test]
fn a_question_put_before_names_is_found_under_its_old_title_and_not_asked_again() {
    let world = World::new(1);
    seed_put_not_written(&world, World::saved_plan(1, true));
    world.set("q-1.json", r#"{"id":"apr_1","status":"pending","title":"Run this plan?","thread_root":"msg_t1","answer":null,"answered_by":null}"#);
    world.set("qn", "1");
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| open_question(w, 1).is_some());
    assert!(plan_titles(&world).is_empty(), "the question that was there is taken up, never asked again: {:?}", plan_titles(&world));
    assert_eq!(open_question(&world, 1).as_deref(), Some("apr_1"));
}

#[test]
fn a_question_put_under_the_new_title_is_found_too() {
    let world = World::new(1);
    seed_put_not_written(&world, World::saved_plan(1, true));
    world.set("q-1.json", r#"{"id":"apr_1","status":"pending","title":"Run the plan for \"mission for Do 1\"?","thread_root":"msg_t1","answer":null,"answered_by":null}"#);
    world.set("qn", "1");
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| open_question(w, 1).is_some());
    assert!(plan_titles(&world).is_empty(), "{:?}", plan_titles(&world));
    assert_eq!(open_question(&world, 1).as_deref(), Some("apr_1"));
}

#[test]
fn a_question_with_another_title_in_the_thread_is_not_taken_for_the_plans() {
    let world = World::new(1);
    seed_put_not_written(&world, World::saved_plan(1, true));
    world.set("q-1.json", r#"{"id":"apr_1","status":"pending","title":"\"mission for Do 1\": Phase build has reached the budget","thread_root":"msg_t1","answer":null,"answered_by":null}"#);
    world.set("qn", "1");
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| open_question(w, 1).is_some_and(|id| id == "apr_2"));
    assert_eq!(plan_titles(&world), ["Run the plan for \"mission for Do 1\"?"], "a run's question is not the plan's");
}

#[test]
fn a_plan_whose_question_was_answered_under_the_old_title_is_used() {
    // The answer to a question asked before names were added is taken by its id, whatever its title was.
    let world = World::new(1);
    let saved = World::saved_plan(1, true);
    world.seed(1, Carry { plan: Some(saved), asked: Some(PlanQuestion { approval: "apr_1".into(), put: true, cancelled: 0 }), ..Carry::default() });
    world.set("q-1.json", r#"{"id":"apr_1","status":"answered","title":"Run this plan?","thread_root":"msg_t1","answer":"run","answered_by":"mem_joan","answered_at":5}"#);
    world.set("qn", "1");
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| w.closed(1).is_some());
    assert_eq!(*ran.lock().unwrap(), ["mission for Do 1"], "it ran on the answer that was given");
    assert!(plan_titles(&world).is_empty(), "and nothing was asked");
}
