//! For the hold's question: Nanika is given `"{name}": Carry on or drop it?`, where the name is the title
//! of the paused run's plan. A release question asked before names were added (under `Carry on or drop it?` alone) is found again
//! and never asked twice, and so is one asked after it.

use super::*;

const TITLE: &str = "Carry on or drop it?";

fn release_asks(world: &World) -> Vec<Vec<String>> {
    world.calls_of("ask", None).into_iter().filter(|call| call.get(1).is_some_and(|title| title.ends_with(TITLE))).collect()
}

/// A paused run whose task has the plan the loop saved for it, so that the run's name is known.
fn paused_with_a_plan(world: &World, question: Option<&str>) {
    world.hold(false, 3, &[]);
    world.left_working(|entry| {
        entry.pause = Some(world.pause_of(2, 1, question));
        let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        let plan = SavedPlan { spec, text: "PHASE: build | OBJECTIVE: x".into(), concerns: vec![], free_text: true, said: true };
        entry.carry = Some(Carry { goal: "Add the parser".into(), phase: Some("build".into()), plan: Some(plan), approved: true, plan_no: 1, ..Carry::default() });
    });
}

#[test]
fn the_release_question_is_titled_with_the_works_name_and_nothing_else_of_it_changes() {
    let world = World::new("created");
    with_loop(&world, 6, Duration::from_millis(150), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.hold(true, 2, &[]);
        wait_for("nika run pause", || !world.calls_of("run", Some("pause")).is_empty());
        world.hold(false, 3, &[]);
        wait_for("the question", || !release_asks(&world).is_empty());
        let asked = release_asks(&world).remove(0);
        assert_eq!(asked[1], "\"Add the parser\": Carry on or drop it?");
        assert_eq!((arg_at(&asked, "--options").as_deref(), arg_at(&asked, "--thread").as_deref()), (Some("carry on,drop it"), Some("msg_root")));
        assert!(!asked.contains(&"--wait".to_string()));
    });
}

#[test]
fn a_paused_run_whose_task_has_a_plan_is_asked_about_under_the_plans_name() {
    let world = World::new("working");
    paused_with_a_plan(&world, None);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the release question", || !release_asks(&world).is_empty());
    });
    assert_eq!(release_asks(&world)[0][1], "\"Add the parser\": Carry on or drop it?");
}

#[test]
fn a_paused_run_with_no_name_to_be_found_is_asked_under_the_title_the_engine_made() {
    let world = World::new("working");
    world.hold(false, 3, &[]);
    world.left_working(|entry| entry.pause = Some(world.pause_of(2, 1, None)));
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the release question", || !release_asks(&world).is_empty());
    });
    assert_eq!(release_asks(&world)[0][1], TITLE);
}

#[test]
fn a_release_question_put_before_names_is_found_under_its_old_title_and_not_asked_again() {
    let world = World::new("working");
    paused_with_a_plan(&world, Some(""));
    world.set("approvals.json", r#"[{"id":"apr_old","status":"pending","title":"Carry on or drop it?","thread_root":"msg_root"}]"#);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the question is taken up", || world.entry().and_then(|e| e.pause).and_then(|p| p.question).is_some_and(|q| q.approval == "apr_old"));
        std::thread::sleep(Duration::from_millis(200));
    });
    assert!(world.calls_of("ask", None).is_empty(), "a second question was not made");
}

#[test]
fn a_release_question_put_under_the_new_title_is_found_too() {
    let world = World::new("working");
    paused_with_a_plan(&world, Some(""));
    world.set("approvals.json", r#"[{"id":"apr_new","status":"pending","title":"\"Add the parser\": Carry on or drop it?","thread_root":"msg_root"}]"#);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the question is taken up", || world.entry().and_then(|e| e.pause).and_then(|p| p.question).is_some_and(|q| q.approval == "apr_new"));
        std::thread::sleep(Duration::from_millis(200));
    });
    assert!(world.calls_of("ask", None).is_empty(), "a second question was not made");
}

#[test]
fn a_question_of_another_title_in_the_thread_is_not_taken_for_the_release_question() {
    let world = World::new("working");
    paused_with_a_plan(&world, Some(""));
    world.set("approvals.json", r#"[{"id":"apr_x","status":"pending","title":"\"Add the parser\": Phase build has reached the budget","thread_root":"msg_root"}]"#);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the release question is asked", || !release_asks(&world).is_empty());
    });
    assert_eq!(release_asks(&world).len(), 1);
}
