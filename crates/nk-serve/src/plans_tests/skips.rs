//! The tests the review found missing. A task with a run in motion is touched by nobody
//! else: one test for each of the five turns that skip it (each fails when its skip is taken out); stopping the
//! loop takes the end of the run; a hold turned on during a run keeps the next approved plan from starting; the
//! count told to Nanika while steps come and go beside a run; and "planning: ..." is not given to the agent while a
//! run is in motion.

use super::beside::{ONE, Shared, TWO, live_beside, say_run};
use super::queue::{Carried, after_turns, config_with, left_with_run};
use super::*;
use crate::state::{Closing, Pause};
use std::collections::HashSet;
use std::sync::atomic::Ordering;

fn said_waiting(log: &[String], task: &str) -> bool {
    log.iter().any(|line| line.contains(&format!("{task}: another run is in motion")))
}

// ------------------------------------------------------------------------------------------ the five skips

#[test]
fn finish_closings_skips_the_task_with_a_run_in_motion() {
    let world = World::new(1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let (step, quiet) = (Mutex::new(0u8), Mutex::new(None));
    let marked_early = Mutex::new(None);
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        if *step == 0 && shared.has(&format!("start {ONE}")) {
            // A closing written for the task whose run goes on: nobody closes it before its run has ended.
            w.state().update("task_1", |entry| entry.closing = Some(Closing { state: "done".into(), result: "early".into() })).unwrap();
            *step = 1;
        }
        if *step == 1 && after_turns(w, &quiet, 30) {
            *marked_early.lock().unwrap() = Some(w.marked(1, "done"));
            shared.release(ONE);
            *step = 2;
        }
        *step == 2 && w.closed(1).is_some()
    });
    assert_eq!(*marked_early.lock().unwrap(), Some(false), "the closing of a task with a run in motion was not finished");
}

#[test]
fn recover_skips_the_task_with_a_run_in_motion() {
    // Task 2 cannot be checked (Nanika does not say where its code is), so `recover` goes on every turn; task 1's run is
    // in motion all that time and `recover` must not touch it.
    let world = World::new(2);
    world.set("task_2.json", &std::fs::read_to_string(world.dir.path().join("task_2.json")).unwrap().replace(&format!(" repo:{}", world.repo.display()), ""));
    world.flag("where-fail", true);
    left_with_run(&world, 1, "run_1");
    world.seed(2, Carry { plan: Some(World::saved_plan(2, true)), approved: true, approved_at: 9, plan_no: 1, ..Carry::default() });
    let carried = Arc::new(Carried::default());
    let mut config = config_with(&world, &carried, false);
    config.places = true;
    let quiet = Mutex::new(None);
    let log = live_carried_with(&world, &config, |w| carried.has("start run_1") && after_turns(w, &quiet, 30));
    carried.release("run_1");
    assert!(!said_waiting(&log, "task_1"), "recover left the task with a run in motion alone: {log:#?}");
}

fn live_carried_with(world: &World, config: &ServeConfig, until: impl Fn(&World) -> bool) -> Vec<String> {
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(world, config, &planner, &ran, until)
}

#[test]
fn poll_plans_skips_the_task_with_a_run_in_motion() {
    let world = World::new(1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    // A runner that cannot be given an id and says nothing: the entry names no run, so the task still looks like a plan.
    shared.anonymous.store(true, Ordering::SeqCst);
    let (step, quiet) = (Mutex::new(0u8), Mutex::new(None));
    let kept = Mutex::new(None);
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        if *step == 0 && shared.has(&format!("start {ONE}")) {
            // Nanika stops listing the task (cancelled there) while its run goes on.
            w.set_task_state(1, "cancelled");
            *step = 1;
        }
        if *step == 1 && after_turns(w, &quiet, 30) {
            *kept.lock().unwrap() = Some(w.entry(1).is_some());
            shared.release(ONE);
            *step = 2;
        }
        *step == 2 && shared.has(&format!("end {ONE}"))
    });
    assert_eq!(*kept.lock().unwrap(), Some(true), "the entry of a task with a run in motion was not taken for a plan that Nanika dropped");
}

#[test]
fn poll_paused_skips_the_task_with_a_run_in_motion() {
    let world = World::new(1);
    world.hold(false, 1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let (step, quiet) = (Mutex::new(0u8), Mutex::new(None));
    live_beside(&world, &world.holding(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        if *step == 0 && shared.has(&format!("start {ONE}")) {
            // The entry says the run is paused (it is not: it is in motion). Nobody asks about carrying it on.
            w.state().update("task_1", |entry| entry.pause = Some(Pause { run: "run_b1".into(), paused: true, seq: 1, changes: 1, reported: true, said: true, ..Pause::default() })).unwrap();
            *step = 1;
        }
        if *step == 1 && after_turns(w, &quiet, 30) {
            shared.release(ONE);
            *step = 2;
        }
        *step == 2 && shared.has(&format!("end {ONE}"))
    });
    assert!(world.calls_of("ask").iter().all(|call| call.get(1).map(String::as_str) != Some("Carry on or drop it?")), "{:#?}", world.calls_of("ask"));
}

#[test]
fn take_up_held_skips_the_task_with_a_run_in_motion() {
    let world = World::new(1);
    world.hold(false, 1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let (step, quiet) = (Mutex::new(0u8), Mutex::new(None));
    let log = live_beside(&world, &world.holding(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        if *step == 0 && shared.has(&format!("start {ONE}")) {
            // The entry says the task's next step waited for the hold: it is not carried on (its run is in motion).
            w.state().update("task_1", |entry| entry.held = true).unwrap();
            *step = 1;
        }
        if *step == 1 && after_turns(w, &quiet, 30) {
            shared.release(ONE);
            *step = 2;
        }
        *step == 2 && shared.has(&format!("end {ONE}"))
    });
    assert!(!said_waiting(&log, "task_1"), "{log:#?}");
}

// ------------------------------------------------------------------------------------------ rule 6 and 7

#[test]
fn stopping_a_loop_that_does_not_carry_takes_the_end_of_the_run_before_it_leaves() {
    let world = World::new(2);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    *shared.wind_up.lock().unwrap() = Duration::from_millis(400);
    // No way to resume: the run's end is the closing of its task, which only a taken end writes.
    live_beside(&world, &world.config(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        w.asks().len() == 2 && shared.has(&format!("start {ONE}"))
    });
    assert!(shared.has(&format!("cancelled {ONE}")), "{:?}", shared.trail());
    assert_eq!(world.closed(1).map(|closed| closed.0).as_deref(), Some("cancelled"), "the end of the run was taken before the loop left: its task was closed");
}

#[test]
fn a_hold_turned_on_during_the_run_keeps_the_next_approved_plan_from_starting_when_the_run_ends_and_it_starts_after_the_release() {
    let world = World::new(2);
    world.hold(false, 1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let (step, quiet) = (Mutex::new(0u8), Mutex::new(None));
    live_beside(&world, &world.holding(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        if shared.has(&format!("start {ONE}")) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        match *step {
            // Plan 2 is approved and waits behind run 1: the hold goes on, and run 1 ends.
            0 if w.carry(2).is_some_and(|carry| carry.approved) => {
                w.hold(true, 2);
                std::thread::sleep(Duration::from_millis(200));
                shared.release(ONE);
                *step = 1;
            }
            1 if shared.has(&format!("end {ONE}")) && after_turns(w, &quiet, 40) => {
                assert!(!shared.has(&format!("start {TWO}")), "the approved plan did not start under the hold: {:?}", shared.trail());
                w.hold(false, 3);
                *step = 2;
            }
            2 if shared.has(&format!("start {TWO}")) => {
                shared.release(TWO);
                *step = 3;
            }
            _ => {}
        }
        w.closed(2).is_some()
    });
    assert_eq!(shared.started(), [ONE, TWO]);
}

#[test]
fn the_count_told_to_nika_never_falls_to_nothing_while_a_run_is_in_motion_and_the_loops_steps_come_and_go_beside_it() {
    let world = World::new(3);
    world.hold(false, 1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let (step, mark) = (Mutex::new(0u8), Mutex::new(0usize));
    let seen = |w: &World| std::fs::read_to_string(w.dir.path().join("seen.log")).unwrap_or_default().lines().filter_map(|line| line.split_whitespace().skip_while(|word| *word != "--active").nth(1).and_then(|n| n.parse::<u32>().ok())).collect::<Vec<u32>>();
    live_beside(&world, &world.holding(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        match *step {
            0 if shared.has(&format!("start {ONE}")) => {
                // Counts told from here on, while steps of the loop (planning and asking about the other requests, taking
                // an answer) come and go beside the run.
                *mark.lock().unwrap() = seen(w).len();
                *step = 1;
            }
            1 if open_question(w, 2).is_some() && open_question(w, 3).is_some() => {
                say_run(w, 2, &done, 200);
                *step = 2;
            }
            2 if w.carry(2).is_some_and(|carry| carry.approved) && after_turns(w, &Mutex::new(None), 0) => {
                std::thread::sleep(Duration::from_millis(300));
                let during = seen(w)[*mark.lock().unwrap()..].to_vec();
                assert!(!during.is_empty() && during.iter().all(|count| *count >= 1), "the run's own step stays counted while it goes: {during:?}");
                shared.release(ONE);
                *step = 3;
            }
            3 if shared.has(&format!("end {ONE}")) && w.closed(1).is_some() => {
                shared.release(TWO);
                *step = 4;
            }
            _ => {}
        }
        w.closed(2).is_some()
    });
    assert_eq!(seen_last(&world), Some(0), "and nothing is counted once nothing runs");
}

fn seen_last(world: &World) -> Option<u32> {
    std::fs::read_to_string(world.dir.path().join("seen.log")).unwrap_or_default().lines().filter_map(|line| line.split_whitespace().skip_while(|word| *word != "--active").nth(1).and_then(|n| n.parse::<u32>().ok())).next_back()
}

#[test]
fn planning_is_not_given_to_the_agent_while_a_run_is_in_motion() {
    let world = World::new(1);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    let added = Mutex::new(false);
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        let mut added = added.lock().unwrap();
        // A second request arrives while the first run goes on.
        if !*added && shared.has(&format!("start {ONE}")) {
            *added = true;
            let task = serde_json::json!({
                "id": "task_2", "channel_id": "chan_1", "thread_root": "msg_t2", "source_message_id": "msg_t2",
                "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Task 2",
                "request": format!("Do 2 repo:{}", w.repo.display()),
                "state": "__STATE__", "created_at": 2, "updated_at": 2, "result": null
            });
            w.set("task_2.json", &task.to_string());
        }
        *added && open_question(w, 2).is_some()
    });
    let notes = world.agent_notes();
    assert!(notes.iter().any(|note| note.starts_with("planning: Task 1")), "{notes:#?}");
    assert!(!notes.iter().any(|note| note.starts_with("planning: Task 2")), "the agent's state was the run's while it went on: {notes:#?}");
}
