//! "Not there" and "could not look" are two things, one
//! place takes a run's question back for every way its entry goes, and an answer that cannot be taken out of the entry.

use super::round2::{drop_the_id, make_listings_fail_on_demand};
use super::*;
use crate::server::rest::{RestCtx, RestGate};
use crate::state::StateFile;
use nk_core::HumanAsk;
use nk_nika::{NikaCli, NikaConfig, NikaLink};

pub(super) fn stop_in_control(world: &World, run: &str) {
    let stop = serde_json::json!({ "run_id": run, "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 7 });
    let hold = serde_json::json!({ "seq": 1, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
    world.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
}

/// Keeps the thread and the channel in the entry's question, as the gate does when it puts one.
pub(super) fn keep_the_thread(world: &World, task: usize) {
    world
        .state()
        .update(&format!("task_{task}"), |entry| {
            if let Some(asked) = entry.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                asked.thread = format!("msg_t{task}");
                asked.channel = "chan_1".to_string();
            }
        })
        .unwrap();
}

// ------------------------------------------------------------------------------------------ item 5

#[test]
fn a_question_that_may_exist_is_not_put_again_while_the_listing_that_would_say_so_fails() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    make_listings_fail_on_demand(&world, false);
    world.flag("list-down", true);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    // The listing fails for a dozen turns: nothing is asked, and the entry stays as it is.
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, turns(12, |w| w.calls_of("ask").is_empty() && asked_of(w, 1).is_some_and(|asked| asked.approval.is_empty() && asked.put)));
    // It works again: the question that is in the thread is found, and nothing is asked even then.
    world.flag("list-down", false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, rests_on_a_question);
    assert!(world.calls_of("ask").is_empty(), "found, never asked again: {:?}", world.calls_of("ask"));
    assert_eq!(asked_of(&world, 1).map(|asked| asked.approval).as_deref(), Some("apr_1"));
}

#[test]
fn a_take_back_whose_look_could_not_be_made_is_owed_and_paid_when_the_listing_works_again() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    stop_in_control(&world, "run_x");
    make_listings_fail_on_demand(&world, false);
    world.flag("list-down", true);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    // The stop ends the run and its entry goes while the listing fails: the question could not be looked for.
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| w.closed(1).is_some());
    assert_eq!(world.status_of(1), "pending", "not known where it is, so not taken back yet");
    // The listing works: the debt is paid, the question is taken back.
    world.flag("list-down", false);
    let from = world.calls_of("tasks").len();
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| w.status_of(1) == "withdrawn" || w.calls_of("tasks").len() > from + 20);
    assert_eq!(world.status_of(1), "withdrawn", "the owed take-back was made");
}

// ------------------------------------------------------------------------------------------ item 6

#[test]
fn the_engine_failing_after_the_question_was_put_takes_the_question_back_when_the_task_is_closed() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    rest.fail_at_gate.store(true, Ordering::SeqCst);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        w.closed(1).is_some()
    });
    assert_eq!(world.closed(1).map(|closed| closed.0).as_deref(), Some("error"), "the engine's error closes the task");
    assert_eq!(world.status_of(2), "withdrawn", "and the question the run put is not left in Needs you");
}

/// A task closed in Nanika while its run rested on a question whose id was never written. `hold_duty` false is the road of
/// `poll_rests` (the loop does not read the hold), true the road of `poll_paused`.
fn closed_in_nika_with_no_id_written(hold_duty: bool) {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    keep_the_thread(&world, 1);
    drop_the_id(&world, 1);
    world.set_task_state(1, "cancelled");
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    let mut config = config_for(&world, &rest);
    if !hold_duty {
        config.control_poll = Duration::ZERO;
    }
    live_rest(&world, &config, &planner, &rest, |w| w.status_of(1) == "withdrawn" || w.calls_of("tasks").len() > 25);
    assert_eq!(world.status_of(1), "withdrawn", "hold_duty {hold_duty}: the question found in the thread was taken back");
    assert!(world.entry(1).is_none(), "and the entry is gone");
}

#[test]
fn a_task_closed_in_nika_while_its_run_rested_with_no_id_written_has_its_question_looked_for_on_both_roads() {
    closed_in_nika_with_no_id_written(false);
    closed_in_nika_with_no_id_written(true);
}

#[test]
fn a_task_closed_in_nika_while_its_run_rested_has_its_question_taken_back_by_its_id() {
    for hold_duty in [false, true] {
        let world = World::new(1);
        seed_rest(&world, 1, "run_x", 1, None);
        world.set_task_state(1, "cancelled");
        let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
        let mut config = config_for(&world, &rest);
        if !hold_duty {
            config.control_poll = Duration::ZERO;
        }
        live_rest(&world, &config, &planner, &rest, |w| w.status_of(1) == "withdrawn" || w.calls_of("tasks").len() > 25);
        assert_eq!(world.status_of(1), "withdrawn", "hold_duty {hold_duty}");
    }
}

#[test]
fn a_stop_for_a_run_at_rest_that_was_paused_takes_its_question_back_by_its_id() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    stop_in_control(&world, "run_x");
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| w.closed(1).is_some());
    assert_eq!(world.closed(1).map(|closed| closed.0).as_deref(), Some("cancelled"));
    assert_eq!(world.status_of(1), "withdrawn");
}

#[test]
fn a_run_that_cannot_be_carried_on_is_ended_in_nika_and_its_task_closed_with_the_reason() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, Some(RestAnswer { answer: "keep going".into(), by: "joan".into(), at: 50 }));
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    let mut config = config_for(&world, &rest);
    config.resume = Some(Arc::new(|_run, _reporter, _gate, _history, _cancel| Err(Fault::invalid("the log of the run is gone"))));
    live_rest(&world, &config, &planner, &rest, |w| w.closed(1).is_some());
    assert_eq!(world.closed(1).map(|closed| closed.0).as_deref(), Some("error"));
    assert!(world.entry(1).is_none(), "the entry is gone");
}

// ------------------------------------------------------------------------------------------ item 7

#[test]
fn an_answer_that_cannot_be_taken_out_of_the_entry_is_not_handed_over_the_thread_is_told_it_waits_and_the_run_waits_in_place() {
    let world = World::new(1);
    let state_path = world.dir.path().join("serve-state.json");
    let state = Arc::new(StateFile::open(&state_path).unwrap());
    state
        .update("task_1", |entry| {
            entry.given = Some(crate::state::Given { run: "run_x".into(), title: QUESTION.into(), answer: "keep going".into(), by: "joan".into(), at: 50, said: true });
        })
        .unwrap();
    let program = world.dir.path().join("crew");
    let cli = NikaCli::new(program.clone(), None, None, Duration::from_secs(60));
    let ctx = RestCtx { cli, state, task: "task_1".into(), channel: "chan_1".into(), thread: "msg_t1".into(), takes_run: false, takes_choices: false };
    let config = NikaConfig::new(&program, "chan_1".to_string()).in_thread("msg_t1".to_string()).for_task("task_1".to_string()).without_end_announcement();
    let link = Arc::new(NikaLink::new(config).unwrap());
    let gate = RestGate { link: Arc::clone(&link), ctx, rests_ahead: 3, drain: Arc::default() };
    // Every write of the state file fails (its temporary file cannot be made), the retry included.
    std::fs::create_dir(world.dir.path().join("serve-state.json.tmp")).unwrap();
    let ask = HumanAsk { ask_id: "ask-2".into(), title: QUESTION.into(), detail: String::new(), options: vec!["keep going".into(), "stop".into()] };
    let answered = gate.ask(&RunId::from("run_x"), &ask, &CancelToken::new());
    link.flush();
    assert!(answered.is_err(), "nothing was handed over: the run waits in place and the fake `nika` has no answer: {answered:?}");
    assert_eq!(lines_with(&world, "msg_t1", "Waiting for an answer: Phase build has reached the budget"), 1, "the thread is told the run waits, since the repeat it was told to expect is not coming");
    assert!(world.calls_of("ask").iter().any(|call| call.iter().any(|arg| arg == "--wait")), "and the question is put, waiting");
}
