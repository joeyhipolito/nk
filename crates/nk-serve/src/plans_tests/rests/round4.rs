//! A task that is being closed gives its question back at
//! once and is not carried on; a question is taken back once; an owed look has an owner and an end; a look in a thread is
//! bounded like a take-back.

use super::round2::{drop_the_id, make_listings_fail_on_demand};
use super::round3::{keep_the_thread, stop_in_control};
use super::*;
use crate::state::{OwedLook, StateFile, Stop};

fn withdraw_calls(world: &World) -> usize {
    world.calls_of("approvals").iter().filter(|call| call.get(1).map(String::as_str) == Some("withdraw")).count()
}

/// The listings of the questions of a thread (`nika approvals` with neither `withdraw` nor `--id`).
fn listings(world: &World) -> usize {
    world.calls_of("approvals").iter().filter(|call| !matches!(call.get(1).map(String::as_str), Some("withdraw" | "--id"))).count()
}

fn tasks_listed(world: &World) -> usize {
    world.calls_of("tasks").len()
}

fn now() -> u64 {
    nk_core::now_ms()
}

// ------------------------------------------------------------------------------------------ item 1

#[test]
fn a_task_that_is_being_closed_gives_its_question_back_at_once_while_the_closing_cannot_be_marked() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    stop_in_control(&world, "run_x");
    // Nanika refuses the closing for as long as the flag is there.
    world.flag("task-down", true);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    let seen = Mutex::new(None::<usize>);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        let mut seen = seen.lock().unwrap();
        if w.status_of(1) == "withdrawn" {
            let first = *seen.get_or_insert_with(|| tasks_listed(w));
            return tasks_listed(w) >= first + 8;
        }
        tasks_listed(w) > 40
    });
    assert_eq!(world.status_of(1), "withdrawn", "taken back at the first turn, not after the closing went through");
    assert_eq!(withdraw_calls(&world), 1, "once");
}

#[test]
fn an_answer_that_is_already_taken_when_the_closing_is_written_does_not_carry_the_run_on_while_the_closing_waits() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, Some(RestAnswer { answer: "keep going".into(), by: "joan".into(), at: 50 }));
    stop_in_control(&world, "run_x");
    world.flag("task-down", true);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    rest.asks(ONE);
    let from = tasks_listed(&world);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, turns(15, |_| rest.count(&format!("resume {ONE}")) <= 1));
    assert!(tasks_listed(&world) > from);
    assert_eq!(rest.count(&format!("resume {ONE}")), 1, "the run is ended by the stop once, not carried on again by the answer: {:?}", rest.trail());
    assert!(!rest.trail().iter().any(|line| line.starts_with("answered")), "{:?}", rest.trail());
}

// ------------------------------------------------------------------------------------------ item 2

/// Road A: a stop is written down for a run whose log ends with the rest (`finish_run`). Road B: a stop for a paused run
/// (`finish_paused_stop`). With the id written, or with no id written.
fn roads_take_the_question_back_once(road_a: bool, with_id: bool) {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    let ctx = format!("road_a {road_a}, with_id {with_id}");
    if road_a {
        rest.asks(ONE);
        rest.hook_then_rests.store(true, Ordering::SeqCst);
        let path = world.dir.path().join("serve-state.json");
        *rest.at_gate.lock().unwrap() = Some(Arc::new(move |_token: &CancelToken| {
            let state = StateFile::open(&path).unwrap();
            state
                .update("task_1", |entry| {
                    entry.stop = Some(Stop { by: Some("mem_joan".into()), by_username: Some("joan".into()), at: 7, run: Some("run_r1".into()), dropped: false });
                    if !with_id && let Some(asked) = entry.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                        asked.approval.clear();
                    }
                })
                .unwrap();
        }));
        live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
            say_run(w, 1, &done, 100);
            w.closed(1).is_some()
        });
        assert_eq!(world.status_of(2), "withdrawn", "{ctx}");
    } else {
        seed_rest(&world, 1, "run_x", 1, None);
        keep_the_thread(&world, 1);
        if !with_id {
            drop_the_id(&world, 1);
        }
        stop_in_control(&world, "run_x");
        rest.remember("run_x", ONE);
        live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| w.closed(1).is_some());
        assert_eq!(world.status_of(1), "withdrawn", "{ctx}");
    }
    assert_eq!(withdraw_calls(&world), 1, "one withdraw: {ctx}");
    if !with_id {
        // The plan question of road A is looked at by its id, never listed: the one listing is the take-back's.
        assert_eq!(listings(&world), 1, "and one listing: {ctx}");
    }
}

#[test]
fn a_question_is_taken_back_once_by_each_road_that_ends_a_run_at_rest_with_its_id_and_without() {
    for road_a in [true, false] {
        for with_id in [true, false] {
            roads_take_the_question_back_once(road_a, with_id);
        }
    }
}

// ------------------------------------------------------------------------------------------ item 3

#[test]
fn an_owed_look_older_than_a_day_is_dropped_with_a_line_in_the_log_and_takes_nothing_back() {
    let world = World::new(1);
    world.set("q-1.json", &format!(r#"{{"id":"apr_1","status":"pending","title":"{QUESTION}","thread_root":"msg_t1","answer":null,"answered_by":null}}"#));
    world
        .state()
        .update_meta(|meta| meta.owed_looks.push(OwedLook { title: QUESTION.into(), thread: "msg_t1".into(), run: "run_old".into(), at_ms: now() - 25 * 3_600_000 }))
        .unwrap();
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    let log = live_rest(&world, &config_for(&world, &rest), &planner, &rest, turns(5, |_| true));
    assert_eq!(world.status_of(1), "pending", "an old debt takes nothing back");
    assert!(world.state().meta().unwrap().owed_looks.is_empty(), "and is gone");
    assert!(log.iter().any(|line| line.contains("run_old") && line.contains("dropped")), "a line in the loop's log: {log:#?}");
}

#[test]
fn a_new_question_in_a_thread_that_has_an_owed_look_is_put_only_after_the_debt_is_settled_and_is_not_taken_back_by_it() {
    let world = World::new(1);
    world.set("qn", "1");
    // The old question of the old run is still open in the thread, and its take-back is owed.
    world.set("q-1.json", &format!(r#"{{"id":"apr_1","status":"pending","title":"{QUESTION}","thread_root":"msg_t1","answer":null,"answered_by":null}}"#));
    world
        .state()
        .update_meta(|meta| meta.owed_looks.push(OwedLook { title: QUESTION.into(), thread: "msg_t1".into(), run: "run_old".into(), at_ms: now() }))
        .unwrap();
    make_listings_fail_on_demand(&world, false);
    world.flag("list-down", true);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    // The plan's question is asked with the listing working; then the listing goes down and the new run asks.
    let step = Mutex::new(0u8);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        let mut step = step.lock().unwrap();
        if *step == 0 && all_asked(w, 1) {
            *step = 1;
        }
        if *step >= 1 {
            say_run(w, 1, &done, 100);
        }
        *step >= 1 && w.calls_of("tasks").len() > 12 && rest.has(&format!("rest {ONE}"))
    });
    assert!(question_calls(&world).is_empty(), "nothing is asked while the debt cannot be settled: {:?}", question_calls(&world));
    // The listing works: the debt is settled (the old question is taken back), and then the new question is put.
    world.flag("list-down", false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, rests_on_a_question);
    assert_eq!(world.status_of(1), "withdrawn", "the debt took the OLD question back");
    assert_eq!(question_calls(&world).len(), 1);
    let new = rest_question(&world, 1);
    assert_ne!(new, 1);
    assert_eq!(world.status_of(new), "pending", "and the new question was not taken back by it");
}

// ------------------------------------------------------------------------------------------ item 4

#[test]
fn a_look_in_a_thread_during_a_take_back_is_cut_when_the_loop_is_stopped_not_left_to_the_full_command_limit() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    stop_in_control(&world, "run_x");
    // The listing of the thread hangs (and the program is started in place by `exec`, so that a cancel can end it).
    let path = world.dir.path().join("crew");
    let before = std::fs::read_to_string(&path).unwrap();
    let script = before.replace("        out=\"\"\n        for f in \"$dir\"/q-*.json; do", "        exec sleep 30\n        out=\"\"\n        for f in \"$dir\"/q-*.json; do");
    assert_ne!(script, before, "the fake nika was not changed");
    std::fs::write(&path, script).unwrap();
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    let began = Instant::now();
    let asked_at = Mutex::new(None::<Instant>);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        let mut asked_at = asked_at.lock().unwrap();
        if listings(w) > 0 {
            return asked_at.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(300);
        }
        false
    });
    assert!(began.elapsed() < Duration::from_secs(15), "the loop stopped while its look hung and was not kept waiting for it: {:?}", began.elapsed());
}
