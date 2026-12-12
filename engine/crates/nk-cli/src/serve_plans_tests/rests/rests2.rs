//! Two more tests with the real engine in one process (the loop, the real wiring, a real git
//! repository, a scripted `claude`, a `nika` that keeps questions as files). Every `nk-serve` test runs a fake runner; these
//! two run the roads of round 2 that only the engine can show: an answer under a hold, and a restart with `rests_ahead` 0.
//! The budget is one cent and the scripted agent costs one cent an attempt, so the first request's run reaches it between
//! its two phases and rests on "Phase two has reached the budget".

use super::*;

/// What `nika run control --json` answers: the hold, on or off, under this number, and no stops.
fn control(scene: &Scene, on: bool, seq: u64) {
    let hold = serde_json::json!({ "seq": seq, "on": on, "by": "mem_joan", "by_username": "joan", "at": 1_700_000_000_000u64, "carry_on": [] });
    scene.set("control.json", &serde_json::json!({ "stops": [], "hold": hold }).to_string());
}

/// What the loop and the run said in a thread, in order.
fn said_in(scene: &Scene, thread: &str) -> Vec<String> {
    scene
        .calls()
        .into_iter()
        .filter(|call| call.first().map(String::as_str) == Some("send") && call.iter().position(|arg| arg == "--thread").and_then(|at| call.get(at + 1)).map(String::as_str) == Some(thread))
        .filter_map(|call| call.get(2).cloned())
        .collect()
}

fn controls_read(scene: &Scene) -> usize {
    scene.calls().iter().filter(|call| call.first().map(String::as_str) == Some("run") && call.get(1).map(String::as_str) == Some("control")).count()
}

fn tasks_listed(scene: &Scene) -> usize {
    scene.calls().iter().filter(|call| call.first().map(String::as_str) == Some("tasks")).count()
}

fn budget_question(scene: &Scene) -> Option<u32> {
    scene.question_titles().iter().position(|title| title.ends_with("has reached the budget")).map(|at| u32::try_from(at + 1).unwrap())
}

fn budget_asks(scene: &Scene) -> Vec<Vec<String>> {
    scene.calls().into_iter().filter(|call| call.first().map(String::as_str) == Some("ask") && call.get(1).is_some_and(|title| title.ends_with("has reached the budget"))).collect()
}

/// The first request has two phases (the budget is reached between them); the second has one.
fn two_phases_for_the_first(goal: &str) -> Vec<PhaseSpec> {
    if goal.starts_with("Do 1") {
        let mut two = Scene::phase("two");
        two.depends = vec![PhaseId::from("one")];
        vec![Scene::phase("one"), two]
    } else {
        vec![Scene::phase("one")]
    }
}

fn position(lines: &[String], what: &str) -> usize {
    lines.iter().position(|line| line.contains(what)).unwrap_or_else(|| panic!("no line with {what:?} in {lines:#?}"))
}

#[test]
fn an_answer_given_while_managed_work_is_held_carries_the_run_on_only_after_the_release_and_it_is_handed_its_answer_and_accepted() {
    let mut scene = Scene::new();
    scene.options.budget_cents = Some(1);
    scene.control_poll = Some(Duration::from_millis(40));
    control(&scene, false, 1);
    // 0: the plans are asked; the first is answered `run`. 1: the first run rests on its budget question: managed work is held.
    // 2: the loop has read the hold; `keep going` is answered. 3: the thread says the run carries on after the release; the
    // run has not been carried on; the hold is released.
    let step = Mutex::new((0u8, 0usize));
    let log = live_with(&scene, two_phases_for_the_first, |scene| {
        let mut step = step.lock().unwrap();
        match step.0 {
            0 if scene.question_titles().len() == 2 => {
                scene.answer(1, "run");
                step.0 = 1;
            }
            1 if budget_question(scene).is_some() => {
                control(scene, true, 2);
                *step = (2, controls_read(scene));
            }
            2 if controls_read(scene) >= step.1 + 3 => {
                scene.answer(budget_question(scene).unwrap(), "keep going");
                step.0 = 3;
            }
            3 if said_in(scene, "msg_t1").iter().any(|line| line.contains("Managed work is held, so this run carries on after the release.")) => {
                assert!(scene.closed(1).is_none(), "held: the run was not carried on");
                assert_eq!(scene.log_with("has reached the budget").unwrap_or_default().matches("\"type\":\"human_answered\"").count(), 0, "and the engine was not given the answer yet");
                control(scene, false, 3);
                step.0 = 4;
            }
            _ => {}
        }
        scene.closed(1).is_some()
    });

    assert_eq!(scene.closed(1).as_deref(), Some("done"), "{log:#?}");
    // The thread: who answered, and then that the run carries on after the release; each once, in that order.
    let said = said_in(&scene, "msg_t1");
    assert!(position(&said, "Answered by joan: keep going") < position(&said, "Managed work is held, so this run carries on after the release."), "{said:#?}");
    assert_eq!(said.iter().filter(|line| line.contains("Answered by joan: keep going")).count(), 1, "{said:#?}");
    assert_eq!(said.iter().filter(|line| line.contains("Waiting for an answer: Phase two has reached the budget")).count(), 1, "one waiting line: {said:#?}");
    // One budget question in Nanika, put once and not waited for.
    assert_eq!(scene.question_titles().iter().filter(|title| title.ends_with("has reached the budget")).count(), 1);
    assert_eq!(budget_asks(&scene).len(), 1);
    assert!(!budget_asks(&scene)[0].iter().any(|arg| arg == "--wait"));
    // The run's log: carried on after the release, handed its answer (one answer, one raise) and accepted.
    let log_one = scene.log_with("has reached the budget").expect("a log holds the budget question");
    assert_eq!(log_one.matches("\"answer\":\"keep going\"").count(), 1, "one `keep going`: the budget was raised once");
    assert_eq!(log_one.matches("\"type\":\"human_answered\"").count(), 1);
    assert_eq!(log_one.matches("\"type\":\"human_asked\"").count(), 2, "asked again by the engine when it was carried on");
    assert_eq!(log_one.matches("\"type\":\"run_finished\"").count(), 1);
    assert!(log_one.contains("\"outcome\":\"accepted\""), "accepted");
}

#[test]
fn a_loop_stopped_while_a_run_rests_and_started_again_with_zero_rests_ahead_does_not_ask_again_and_carries_the_run_on_when_it_is_answered() {
    let mut scene = Scene::new();
    scene.options.budget_cents = Some(1);
    // The first loop: the first request is answered `run` and its run rests on the budget question; then the loop is stopped.
    let answered_plan = Mutex::new(false);
    live_with(&scene, two_phases_for_the_first, |scene| {
        let mut answered_plan = answered_plan.lock().unwrap();
        if !*answered_plan && scene.question_titles().len() == 2 {
            scene.answer(1, "run");
            *answered_plan = true;
        }
        budget_question(scene).is_some()
    });
    let n = budget_question(&scene).expect("the run rested on its budget question");
    assert_eq!(scene.status_of(n), "pending");
    assert!(scene.closed(1).is_none());
    // The second loop, with no new question allowed to rest (`rests_ahead` 0): the question is not asked again, and the run is
    // not carried on before it is answered; answered, it is carried on, handed its answer and accepted.
    scene.rests_ahead = Some(0);
    let from = tasks_listed(&scene);
    let answered = Mutex::new(false);
    let log = live_with(&scene, two_phases_for_the_first, |scene| {
        let mut answered = answered.lock().unwrap();
        if !*answered {
            if tasks_listed(scene) >= from + 15 {
                assert!(scene.closed(1).is_none(), "not carried on before its answer");
                assert_eq!(scene.question_titles().iter().filter(|title| title.ends_with("has reached the budget")).count(), 1, "not asked again");
                assert_eq!(scene.status_of(n), "pending");
                scene.answer(n, "keep going");
                *answered = true;
            }
            return false;
        }
        scene.closed(1).is_some()
    });
    assert_eq!(scene.closed(1).as_deref(), Some("done"), "{log:#?}");
    assert_eq!(scene.question_titles().iter().filter(|title| title.ends_with("has reached the budget")).count(), 1, "the question was never put twice");
    assert_eq!(budget_asks(&scene).len(), 1);
    let log_one = scene.log_with("has reached the budget").expect("a log holds the budget question");
    assert_eq!(log_one.matches("\"answer\":\"keep going\"").count(), 1, "one raise");
    assert_eq!(log_one.matches("\"type\":\"human_answered\"").count(), 1, "handed its answer, not asked of Nanika again");
    assert_eq!(log_one.matches("\"type\":\"run_finished\"").count(), 1);
    assert!(log_one.contains("\"outcome\":\"accepted\""), "accepted");
}
