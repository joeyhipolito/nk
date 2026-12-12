//! The answer a run is carried on with, a gate that leaves the token
//! alone, Nanika not reached while a question is put, a question taken back whenever its run ends, a question Nanika says it does
//! not have, the words in their order, the crash orders, the order of a turn, the limit after a restart, and the note while
//! the hold is on. The fake `nika`, the planner and the fake runner are the parent's.

use super::*;
use crate::state::{Given, Stop};

fn given_of(world: &World, task: usize) -> Option<Given> {
    world.entry(task).and_then(|entry| entry.given)
}

fn kept(answer: u64) -> Option<RestAnswer> {
    Some(RestAnswer { answer: "keep going".into(), by: "joan".into(), at: answer })
}

/// What a loop that went down leaves after it carried task `n`'s run on and before the run asked again: the run is named in
/// the entry, there is no pause, and the answer is in `given`.
fn seed_carried_on(world: &World, n: usize, run: &str, said: bool) {
    world.set_task_state(n, "working");
    let given = Given { run: run.to_string(), title: QUESTION.to_string(), answer: "keep going".to_string(), by: "joan".to_string(), at: 50, said };
    world
        .state()
        .update(&format!("task_{n}"), |entry| {
            entry.run = Some(run.to_string());
            entry.carry = Some(Carry { goal: format!("Do {n}"), repo: Some(world.repo.clone()), plan: Some(World::saved_plan(n, true)), approved: true, approved_at: 5, plan_no: 1, ..Carry::default() });
            entry.given = Some(given);
        })
        .unwrap();
}

/// The number of the question in Nanika with this title, when there is one.
fn question_titled(world: &World, title: &str) -> Option<u32> {
    (1..60).find(|n| std::fs::read_to_string(world.dir.path().join(format!("q-{n}.json"))).is_ok_and(|text| text.contains(&format!("\"title\":\"{title}\"")) || text.contains(&format!(": {title}\""))))
}

fn waiting_lines(world: &World) -> usize {
    lines_with(world, "msg_t1", "Waiting for an answer: Phase build has reached the budget")
}

fn position(lines: &[String], what: &str) -> usize {
    lines.iter().position(|line| line.contains(what)).unwrap_or_else(|| panic!("no line with {what:?} in {lines:#?}"))
}

/// The fake `nika` fails the listing of questions while the file `list-down` is there (and, with `by_id`, the look at one question
/// by its id while `id-down` is there). Panics when the fake is not the shape this knows: a no-op here would leave the tests vacuous.
pub(super) fn make_listings_fail_on_demand(world: &World, by_id: bool) {
    let down = "echo 'crew: cannot reach the server' >&2; exit 1; }";
    let path = world.dir.path().join("crew");
    let before = std::fs::read_to_string(&path).unwrap();
    let mut script = before.replace("        out=\"\"\n        for f in \"$dir\"/q-*.json; do", &format!("        [ -f \"$dir/list-down\" ] && {{ {down}\n        out=\"\"\n        for f in \"$dir\"/q-*.json; do"));
    assert_ne!(script, before, "the listing of the fake nika was not changed");
    if by_id {
        let listed = script.clone();
        script = script.replace("--id) n=", &format!("--id) [ -f \"$dir/id-down\" ] && {{ {down}; n="));
        assert_ne!(script, listed, "the look by id of the fake nika was not changed");
    }
    std::fs::write(&path, script).unwrap();
}

pub(super) fn drop_the_id(world: &World, task: usize) {
    world
        .state()
        .update(&format!("task_{task}"), |entry| {
            if let Some(asked) = entry.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                asked.approval.clear();
            }
        })
        .unwrap();
}

// ------------------------------------------------------------------------------------------ item 1

#[test]
fn a_hold_that_comes_on_after_the_carry_on_and_before_the_run_asked_again_keeps_the_answer_for_after_the_release() {
    let world = World::new(1);
    world.hold(false, 1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    rest.slow_resume.lock().unwrap().insert(ONE.to_string());
    let step = Mutex::new(0u8);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        if *step == 0 && rests_on_a_question(w) {
            *step = 1;
            w.answer(rest_question(w, 1), "keep going", "mem_joan", 300);
        }
        // Carried on, the run waits before it asks again: the hold comes on now and it rests at its boundary.
        if *step == 1 && rest.has(&format!("resume {ONE}")) {
            *step = 2;
            w.hold(true, 2);
        }
        if *step == 2 && rest.has(&format!("boundary rest {ONE}")) && pause_of(w, 1).is_some_and(|pause| pause.paused && pause.asked.is_none()) {
            assert!(given_of(w, 1).is_some(), "the pause written for the hold did not take the answer");
            *step = 3;
            w.hold(false, 3);
            rest.release(&format!("go {ONE}"));
        }
        // The release question stays: he carries on.
        if *step == 3
            && let Some(n) = question_titled(w, "Carry on or drop it?")
        {
            *step = 4;
            w.answer(n, "carry on", "mem_joan", 400);
        }
        w.closed(1).is_some()
    });
    assert_eq!(
        rest.trail(),
        [format!("start {ONE}"), format!("rest {ONE}"), format!("resume {ONE}"), format!("boundary rest {ONE}"), format!("resume {ONE}"), format!("answered {ONE}: keep going by joan")],
        "the engine was handed the stored answer after the release"
    );
    assert_eq!(question_calls(&world).len(), 1, "Nanika holds no second question with that title");
    assert_eq!(waiting_lines(&world), 1, "and the thread has no second `Waiting for an answer`");
    assert_eq!(lines_with(&world, "msg_t1", "Answered by joan: keep going"), 1);
    assert_eq!(world.calls_of("ask").iter().filter(|call| call.get(1).is_some_and(|title| crate::server::names::is_titled(title, "Carry on or drop it?"))).count(), 1, "the release question was asked once");
}

#[test]
fn a_restart_between_the_carry_on_and_the_question_hands_the_run_its_answer_and_puts_nothing_to_nika() {
    let world = World::new(1);
    seed_carried_on(&world, 1, "run_x", true);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| w.closed(1).is_some());
    assert_eq!(rest.trail(), [format!("resume {ONE}"), format!("answered {ONE}: keep going by joan")]);
    assert!(world.calls_of("ask").is_empty(), "nothing was put to Nanika: {:?}", world.calls_of("ask"));
    assert_eq!(waiting_lines(&world), 0);
}

#[test]
fn the_answer_is_handed_over_once_a_second_question_with_the_same_title_goes_to_nika_with_its_waiting_line() {
    let world = World::new(1);
    seed_carried_on(&world, 1, "run_x", true);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    rest.asks(ONE);
    rest.again.lock().unwrap().insert(ONE.to_string());
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| rest.count(&format!("rest {ONE}")) == 1 && rests_on_a_question(w));
    assert_eq!(rest.trail(), [format!("resume {ONE}"), format!("answered {ONE}: keep going by joan"), format!("rest {ONE}")]);
    assert_eq!(question_calls(&world).len(), 1, "the second one is a new question: it went to Nanika");
    assert_eq!(waiting_lines(&world), 1, "with its own `Waiting for an answer` (the first one's was not said twice)");
    assert!(given_of(&world, 1).is_none(), "the answer was taken out when it was handed over");
}

#[test]
fn a_run_that_starts_an_attempt_without_asking_loses_the_answer_and_a_later_question_with_the_same_title_goes_to_nika() {
    let world = World::new(1);
    seed_carried_on(&world, 1, "run_x", true);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    rest.asks(ONE);
    rest.attempt_first.lock().unwrap().insert(ONE.to_string());
    let log = live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| rests_on_a_question(w) && w.calls_of("tasks").len() > 4);
    assert_eq!(rest.trail(), [format!("resume {ONE}"), format!("attempt {ONE}"), format!("rest {ONE}")], "not handed the answer: it asked after an attempt");
    assert!(given_of(&world, 1).is_none(), "the answer is dropped");
    assert_eq!(question_calls(&world).len(), 1, "the later question went to Nanika");
    assert_eq!(waiting_lines(&world), 1, "with its waiting line: the repeat was dropped with the answer");
    assert!(log.iter().any(|line| line.contains("was not used because the run started an attempt without asking that question")), "a line in the loop's own log: {log:#?}");
}

#[test]
fn zero_rests_ahead_across_a_restart_still_carries_an_answered_run_on_and_hands_it_its_answer() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, kept(50));
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    rest.asks(ONE);
    let mut config = config_for(&world, &rest);
    config.rests_ahead = 0;
    live_rest(&world, &config, &planner, &rest, |w| w.closed(1).is_some());
    assert_eq!(rest.trail(), [format!("resume {ONE}"), format!("answered {ONE}: keep going by joan")]);
    assert!(world.calls_of("ask").is_empty(), "nothing was put to Nanika: {:?}", world.calls_of("ask"));
}

// ------------------------------------------------------------------------------------------ item 2

#[test]
fn a_run_that_asks_still_rests_when_the_watcher_wakes_its_token_at_that_moment_an_older_nika_and_a_released_hold() {
    // An older Nanika: the answer to `run control` has no hold in it, and the watcher calls `wake()` at every look.
    for older in [true, false] {
        let world = World::new(1);
        if older {
            world.set("control.json", r#"{"stops":[]}"#);
        } else {
            world.hold(false, 3);
        }
        let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
        rest.asks(ONE);
        rest.wake_at_gate.store(true, Ordering::SeqCst);
        live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
            say_run(w, 1, &done, 100);
            rests_on_a_question(w) && w.calls_of("tasks").len() > 5
        });
        assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}")], "older Nanika {older}: the run rests");
        assert!(world.closed(1).is_none(), "its task is not closed");
        assert_eq!(world.status_of(rest_question(&world, 1)), "pending", "its question is open");
    }
}

// ------------------------------------------------------------------------------------------ item 3

#[test]
fn nika_not_reached_while_the_question_is_put_still_rests_the_run_and_the_next_turn_finds_the_question_in_the_thread() {
    let world = World::new(1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let flagged = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        let mut flagged = flagged.lock().unwrap();
        // The plan's question is asked first; the run's question is the one whose answer never arrives (Nanika took it).
        if !*flagged && all_asked(w, 1) {
            *flagged = true;
            w.flag("ask-lost", true);
        }
        if *flagged {
            say_run(w, 1, &done, 100);
        }
        rests_on_a_question(w)
    });
    assert_eq!(rest.trail(), [format!("start {ONE}"), format!("rest {ONE}")], "the run rests anyway");
    assert_eq!(question_calls(&world).len(), 1, "the question was not put a second time: {:?}", question_calls(&world));
    assert_eq!(asked_of(&world, 1).map(|asked| asked.approval).as_deref(), Some("apr_2"), "the id of the one in the thread was written");
    assert_eq!((1..10).filter(|n| world.status_of(*n) == "pending").count(), 1, "Nanika holds one question of the run (the plan's was answered)");
    assert!(world.closed(1).is_none());
}

// ------------------------------------------------------------------------------------------ item 4

fn stop_for(run: &str) -> Stop {
    Stop { by: Some("mem_joan".into()), by_username: Some("joan".into()), at: 7, run: Some(run.to_string()), dropped: false }
}

#[test]
fn a_stop_that_lands_after_the_question_was_put_and_before_the_run_ends_takes_the_question_back() {
    // `cancel` true: the run ends as cancelled (`close_stopped`); false: it ends by itself while the stop is carried out
    // (`close_ended_stopped`).
    for cancel in [true, false] {
        let world = World::new(1);
        let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
        rest.asks(ONE);
        let path = world.dir.path().join("serve-state.json");
        *rest.at_gate.lock().unwrap() = Some(Arc::new(move |token: &CancelToken| {
            let state = StateFile::open(&path).unwrap();
            state.update("task_1", |entry| entry.stop = Some(stop_for("run_r1"))).unwrap();
            if cancel {
                token.cancel_by("@joan in Nanika");
            }
        }));
        live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
            say_run(w, 1, &done, 100);
            w.closed(1).is_some()
        });
        assert!(world.closed(1).is_some(), "cancel {cancel}: the task is closed");
        assert_eq!(world.status_of(2), "withdrawn", "cancel {cancel}: the question the run put was taken back, not left in Needs you");
    }
}

#[test]
fn a_stop_for_a_run_whose_question_may_exist_but_whose_id_was_never_written_takes_the_one_in_the_thread_back() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    let stop = serde_json::json!({ "run_id": "run_x", "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 7 });
    let hold = serde_json::json!({ "seq": 1, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
    world.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| w.closed(1).is_some());
    assert_eq!(world.closed(1).map(|closed| closed.0).as_deref(), Some("cancelled"));
    assert_eq!(world.status_of(1), "withdrawn", "the question found in the thread was taken back");
}

// ------------------------------------------------------------------------------------------ item 5

#[test]
fn a_question_nika_says_it_does_not_have_counts_as_taken_back_and_one_it_cannot_say_is_looked_at_again_next_turn() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    std::fs::remove_file(world.dir.path().join("q-1.json")).unwrap();
    // The listing fails too: nobody knows, so nothing is done turn after turn.
    make_listings_fail_on_demand(&world, false);
    world.flag("list-down", true);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, turns(12, |_| rest.trail().is_empty()));
    assert!(world.calls_of("ask").is_empty(), "not known: not asked again");
    // Known to be gone: the run is carried on and asks again.
    world.flag("list-down", false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| rest.count(&format!("rest {ONE}")) == 1 && rests_on_a_question(w));
    assert_eq!(rest.trail(), [format!("resume {ONE}"), format!("rest {ONE}")]);
    assert_eq!(question_calls(&world).len(), 1, "it asked again, as a new question");
}

// ------------------------------------------------------------------------------------------ item 6

#[test]
fn the_thread_says_who_answered_when_the_answer_is_taken_and_only_after_that_that_the_run_waits_for_its_turn_or_the_hold() {
    // In motion: another run goes on while he answers.
    let world = World::new(2);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let answered = Mutex::new(false);
    let released = Mutex::new(false);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        if rests_on_a_question(w) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        let mut answered = answered.lock().unwrap();
        if rest.has(&format!("start {TWO}")) && !*answered {
            *answered = true;
            w.answer(rest_question(w, 1), "keep going", "mem_joan", 300);
        }
        let mut released = released.lock().unwrap();
        if !*released && lines_with(w, "msg_t1", "This run carries on when the run that is going now has ended.") == 1 {
            *released = true;
            rest.release(TWO);
        }
        w.closed(1).is_some() && w.closed(2).is_some()
    });
    let said = world.said_in("msg_t1");
    assert!(position(&said, "Answered by joan: keep going") < position(&said, "This run carries on when the run that is going now has ended."), "{said:#?}");
    assert_eq!(lines_with(&world, "msg_t1", "Answered by joan: keep going"), 1, "once, however it was said");

    // Under a hold.
    let world = World::new(1);
    world.hold(false, 1);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    let step = Mutex::new(0u8);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        let mut step = step.lock().unwrap();
        if *step == 0 && rests_on_a_question(w) {
            *step = 1;
            w.hold(true, 2);
            std::thread::sleep(Duration::from_millis(100));
            w.answer(rest_question(w, 1), "keep going", "mem_joan", 300);
        }
        if *step == 1 && asked_of(w, 1).is_some_and(|asked| asked.said_held) {
            *step = 2;
            w.hold(false, 3);
        }
        w.closed(1).is_some()
    });
    let said = world.said_in("msg_t1");
    assert!(position(&said, "Answered by joan: keep going") < position(&said, "Managed work is held, so this run carries on after the release."), "{said:#?}");
    assert_eq!(lines_with(&world, "msg_t1", "Answered by joan: keep going"), 1);
}

// ------------------------------------------------------------------------------------------ item 7

#[test]
fn a_crash_between_putting_the_question_and_writing_its_id_takes_up_the_question_in_the_thread_or_puts_one_when_there_is_none() {
    // The entry says a question may exist, and one is in the thread: its id is written and nothing is asked.
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, rests_on_a_question);
    assert!(world.calls_of("ask").is_empty(), "the one in the thread was taken up: {:?}", world.calls_of("ask"));
    assert_eq!(asked_of(&world, 1).map(|asked| asked.approval).as_deref(), Some("apr_1"));

    // The entry says a question may exist, and there is none: it is put, once, without waiting.
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    std::fs::remove_file(world.dir.path().join("q-1.json")).unwrap();
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| rests_on_a_question(w) && w.calls_of("tasks").len() > 4);
    let calls = question_calls(&world);
    assert_eq!(calls.len(), 1, "put once: {calls:?}");
    assert!(!calls[0].iter().any(|arg| arg == "--wait"));
}

#[test]
fn nika_not_reached_at_a_turns_look_changes_nothing_and_says_nothing_twice() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    make_listings_fail_on_demand(&world, true);
    world.flag("list-down", true);
    world.flag("id-down", true);
    let before = world.entry(1);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, turns(12, |w| w.entry(1) == before && w.said_in("msg_t1").is_empty() && w.calls_of("ask").is_empty()));
    assert!(rest.trail().is_empty(), "nothing was started");
}

#[test]
fn a_turn_carries_on_the_runs_carried_on_at_a_start_first_then_the_answered_runs_in_the_order_of_their_answers_then_the_approved_plans() {
    let world = World::new(4);
    world.hold(false, 1);
    // Task 1: a run carried on at the start (no pause). Tasks 2 and 3: at rest, answered (3 before 2). Task 4: an approved plan.
    world.set_task_state(1, "working");
    world.state().update("task_1", |entry| {
        entry.run = Some("run_a".into());
        entry.carry = Some(Carry { goal: "Do 1".into(), repo: Some(world.repo.clone()), plan: Some(World::saved_plan(1, true)), approved: true, approved_at: 1, plan_no: 1, ..Carry::default() });
    }).unwrap();
    seed_rest(&world, 2, "run_b", 2, kept(50));
    seed_rest(&world, 3, "run_c", 3, kept(40));
    world.seed(4, Carry { plan: Some(World::saved_plan(4, true)), approved: true, approved_at: 7, plan_no: 1, ..Carry::default() });
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_a", ONE);
    rest.remember("run_b", TWO);
    rest.remember("run_c", "mission for Do 3");
    rest.asks(TWO);
    rest.asks("mission for Do 3");
    rest.release(ONE);
    rest.release("mission for Do 4");
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| (1..=4).all(|task| w.closed(task).is_some()));
    assert_eq!(
        rest.trail(),
        [
            format!("resume {ONE}"),
            format!("end {ONE}"),
            "resume mission for Do 3".to_string(),
            "answered mission for Do 3: keep going by joan".to_string(),
            format!("resume {TWO}"),
            format!("answered {TWO}: keep going by joan"),
            "start mission for Do 4".to_string(),
            "end mission for Do 4".to_string(),
        ]
    );
}

#[test]
fn the_limit_is_counted_from_the_entries_after_a_restart_so_the_fourth_run_that_asks_waits_in_place() {
    let world = World::new(4);
    world.hold(false, 1);
    for n in 1..=3 {
        seed_rest(&world, n, &format!("run_{n}"), n as u32, None);
    }
    world.seed(4, Carry { plan: Some(World::saved_plan(4, true)), approved: true, approved_at: 7, plan_no: 1, ..Carry::default() });
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.asks("mission for Do 4");
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |_| rest.trail().iter().any(|line| line.starts_with("not answered mission for Do 4")));
    let calls = question_calls(&world);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].iter().any(|arg| arg == "--wait"), "three runs rest already (counted from the entries): the fourth waits in place: {:?}", calls[0]);
    assert_eq!(rest.count("rest mission for Do 4"), 0);
}

// ------------------------------------------------------------------------------------------ item 9

#[test]
fn while_managed_work_is_held_and_nothing_is_in_motion_the_note_says_what_waits_for_the_release() {
    let world = World::new(2);
    world.hold(true, 2);
    seed_rest(&world, 1, "run_x", 1, kept(50));
    world.seed(2, Carry { plan: Some(World::saved_plan(2, true)), approved: true, approved_at: 7, plan_no: 1, ..Carry::default() });
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        w.calls_of("state").iter().any(|call| call.get(1).map(String::as_str) == Some("idle") && call.get(3).map(String::as_str) == Some("managed work is held; 1 plan and 1 run wait for the release"))
    });
    assert!(rest.trail().is_empty(), "nothing was started under the hold: {:?}", rest.trail());
    let notes = world.agent_notes();
    assert!(!notes.last().is_some_and(|note| note == "waiting for tasks"), "{notes:?}");
}
