//! One test for each of the nine items,
//! each written before its change and seen failing. Same fake `nika`, planner and runner as the parent.

use super::*;
use crate::state::Pause;
use nk_triage::{By, Kind, Triage};

fn client_ids(world: &World, thread: &str) -> Vec<String> {
    world.calls_of("send").iter().filter(|c| arg_after(c, "--thread").as_deref() == Some(thread)).filter_map(|c| arg_after(c, "--client-id")).collect()
}

// ------------------------------------------------------------------------------------------ item 1

#[test]
fn an_answer_from_someone_who_may_not_ask_is_not_an_answer_the_thread_says_who_may_answer_and_it_is_asked_again() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(0u8);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if *step == 0 && all_asked(w, 1) {
            *step = 1;
            // Ana is a member, but not the owner and not on any list: her `run` is no answer.
            w.answer(1, "run", "mem_ana", 1);
        }
        if *step == 1 && open_question(w, 1).as_deref() == Some("apr_2") {
            assert!(ran.lock().unwrap().is_empty(), "nothing ran on her word");
            *step = 2;
            w.answer(2, "run", "mem_joan", 2);
        }
        w.closed(1).is_some()
    });
    let said = world.said_in("msg_t1");
    assert!(said.iter().any(|s| s.starts_with("ana answered, but only") && s.contains("joan") && s.ends_with("I am asking again.")), "{said:#?}");
    assert_eq!(world.asks().len(), 2, "asked again");
    assert_eq!(*ran.lock().unwrap(), ["mission for Do 1"], "and it ran on the owner's word");
}

#[test]
fn the_owner_may_always_answer_even_when_an_allow_list_names_someone_else() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let mut config = world.carrying();
    // Only ana may ask: the owner, joan, asked in this world, so the loop would not have taken the request;
    // let ana ask and the owner answer.
    config.allow = vec!["ana".into()];
    world.set("task_1.json", &std::fs::read_to_string(world.dir.path().join("task_1.json")).unwrap().replace("mem_joan", "mem_ana"));
    let step = Mutex::new(false);
    live(&world, &config, &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if !*step && all_asked(w, 1) {
            *step = true;
            w.answer(1, "run", "mem_joan", 1);
        }
        w.closed(1).is_some()
    });
    assert_eq!(*ran.lock().unwrap(), ["mission for Do 1"]);
    assert_eq!(world.asks().len(), 1, "the owner's word was taken, nobody was asked again");
}

// ------------------------------------------------------------------------------------------ item 2

#[test]
fn a_plan_whose_post_failed_is_not_asked_about_and_is_sent_again_with_the_same_identity() {
    let world = World::new(1);
    world.flag("send-down", true);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(false);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        // The post is tried more than once and fails each time: nobody is asked about a plan nobody could read.
        if !*step && w.calls_of("send").len() >= 5 {
            assert!(w.asks().is_empty(), "no question for a plan that was not posted");
            assert_eq!(w.carry(1).and_then(|c| c.plan).map(|p| p.said), Some(false), "and it is not written down as said");
            w.flag("send-down", false);
            *step = true;
        }
        *step && open_question(w, 1).is_some()
    });
    assert_eq!(world.asks().len(), 1);
    let ids = client_ids(&world, "msg_t1");
    assert!(ids.len() >= 5, "{ids:?}");
    assert!(ids.iter().all(|id| id == "plan-task_1-1"), "every try carries the same identity, so a post sent again is never twice: {ids:?}");
}

#[test]
fn each_plan_of_a_task_has_an_identity_of_its_own() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(false);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if !*step && all_asked(w, 1) {
            *step = true;
            w.answer(1, "make it smaller", "mem_joan", 1);
        }
        open_question(w, 1).as_deref() == Some("apr_2")
    });
    assert_eq!(client_ids(&world, "msg_t1"), ["plan-task_1-1", "plan-task_1-2"]);
}

// ------------------------------------------------------------------------------------------ item 3

#[test]
fn a_deferred_place_check_keeps_an_approved_plan_from_running_and_never_stops_the_polling_of_the_rest() {
    let world = World::new(2);
    // Task 1's request names no folder: after a restart its plan is checked against where Nanika says the
    // channel's code is, and Nanika cannot say yet.
    world.set("task_1.json", &std::fs::read_to_string(world.dir.path().join("task_1.json")).unwrap().replace(&format!(" repo:{}", world.repo.display()), ""));
    let at = serde_json::json!({
        "repository": {"id": "repo_01", "name": "crew", "default_branch": "main"},
        "machine": {"id": "mch_01", "name": "Test Mac"},
        "copy": {"id": "copy_01", "path": world.repo, "kind": "main", "branch": "main", "head": "abc", "changed_files": 0},
    });
    world.set("where.json", &at.to_string());
    world.flag("where-fail", true);
    world.seed(1, Carry { plan: Some(World::saved_plan(1, true)), approved: true, approved_at: 5, ..Carry::default() });
    let mut config = world.carrying();
    config.places = true;
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(0u8);
    live(&world, &config, &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if *step < 2 {
            assert!(!ran.lock().unwrap().iter().any(|title| title == "mission for Do 1"), "a plan whose place is not checked is not run");
        }
        // The other task is asked about and answered while the check of the first still defers.
        if *step == 0 && open_question(w, 2).is_some() {
            *step = 1;
            w.answer(1, "run", "mem_joan", 10);
        }
        if *step == 1 && w.closed(2).is_some() {
            *step = 2;
            w.flag("where-fail", false);
        }
        w.closed(1).is_some()
    });
    assert_eq!(*ran.lock().unwrap(), ["mission for Do 2", "mission for Do 1"], "the other task ran first; the checked plan ran once its place was known");
}

// ------------------------------------------------------------------------------------------ item 4

#[test]
fn a_question_that_nika_no_longer_has_is_treated_as_cancelled_asked_once_more_and_then_closed_with_the_words() {
    let world = World::new(1);
    // The loop's file says the question is `apr_9`; Nanika has no such question.
    world.seed(1, Carry { plan: Some(World::saved_plan(1, true)), asked: Some(PlanQuestion { approval: "apr_9".into(), put: true, cancelled: 0 }), ..Carry::default() });
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(false);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if !*step && open_question(w, 1).as_deref() == Some("apr_1") {
            // The question it asked once more is gone from Nanika too.
            std::fs::remove_file(w.dir.path().join("q-1.json")).unwrap();
            *step = true;
        }
        w.closed(1).is_some()
    });
    assert_eq!(world.asks(), ["msg_t1"], "asked once more, and no third time");
    let (state, said) = world.closed(1).unwrap();
    assert_eq!(state, "error");
    assert!(said.starts_with("Nobody who may answer could be asked"), "{said}");
}

// ------------------------------------------------------------------------------------------ item 5

#[test]
fn at_the_limit_a_greeting_is_still_answered_and_only_work_waits_and_is_not_sorted_again_every_turn() {
    let world = World::new(3);
    let replace = |n: usize, request: &str| {
        let task = serde_json::json!({
            "id": format!("task_{n}"), "channel_id": "chan_1", "thread_root": format!("msg_t{n}"), "source_message_id": format!("msg_t{n}"),
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": format!("Task {n}"), "request": request,
            "state": "__STATE__", "created_at": n, "updated_at": n, "result": null
        });
        world.set(&format!("task_{n}.json"), &task.to_string());
    };
    replace(2, "hi there");
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let mut config = world.carrying();
    config.plans_ahead = 1;
    let record = Arc::clone(&seen);
    config.triage = Some(Arc::new(move |request: &nk_triage::TriageRequest, _cancel: &CancelToken| {
        record.lock().unwrap().push(request.text.clone());
        let chat = request.text.contains("hi there");
        Triage { kind: if chat { Kind::Chat } else { Kind::Work }, size: None, reply: chat.then(|| "Hey!".to_string()), action: None, by: By::Rules, note: None, elapsed: Duration::ZERO, usage: None }
    }));
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(0u8);
    live(&world, &config, &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        // One plan waits: the limit. The greeting behind it is answered all the same.
        if *step == 0 && all_asked(w, 1) && w.closed(2).is_some() {
            *step = 1;
        }
        // Turns go by with the third request (work) held back, then a place is freed.
        if *step == 1 && w.calls_of("tasks").len() >= 30 {
            assert_eq!(w.said_in("msg_t2"), ["Hey!"]);
            assert!(!w.marked(3, "working") && planner.goals().len() == 1, "the work behind the limit waits");
            *step = 2;
            w.answer(1, "stop", "mem_joan", 1);
        }
        *step == 2 && open_question(w, 3).is_some()
    });
    assert_eq!(world.closed(2).map(|c| c.0).as_deref(), Some("done"));
    let sorted = seen.lock().unwrap().iter().filter(|text| text.contains("Do 3")).count();
    assert_eq!(sorted, 1, "the third request was sorted once, however many turns it waited: {:?}", seen.lock().unwrap());
    assert_eq!(planner.goals(), ["Do 1", "Do 3"]);
}

// ------------------------------------------------------------------------------------------ item 6

#[test]
fn a_hold_that_arrives_while_the_planner_works_keeps_the_plan_from_being_posted() {
    let world = World::new(1);
    world.hold(false, 2);
    world.set("control-on.json", &World::control(true, 3));
    // A task found at the stage of making its plan (a restart, or feedback): its steps are taken from a turn's
    // own look at it, where the gate was asked once at the start.
    world.seed(1, Carry::default());
    let planner = Planner::default();
    {
        let dir = world.dir.path().to_path_buf();
        *planner.during.lock().unwrap() = Some(Box::new(move || {
            // The hold arrives during the planner's call, and the call takes longer than the control period.
            std::fs::write(dir.join("control.json"), World::control(true, 3)).unwrap();
            std::thread::sleep(Duration::from_millis(150));
        }));
    }
    let ran = ran_nothing();
    // Step 0: until the plan is made. Step 1: turns go by with the hold on, and nothing is said or asked. Step 2: released.
    let step = Mutex::new((0u8, 0usize));
    live(&world, &world.holding(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if step.0 == 0 && w.carry(1).and_then(|c| c.plan).is_some() {
            *step = (1, w.calls_of("tasks").len());
        }
        if step.0 == 1 {
            assert!(w.said_in("msg_t1").is_empty(), "the plan was posted under the hold");
            if w.calls_of("tasks").len() >= step.1 + 25 {
                w.hold(false, 4);
                step.0 = 2;
            }
        }
        step.0 == 2 && w.asks().len() == 1
    });
    assert_eq!(world.plan_posts("msg_t1"), 1, "posted once, after the release");
}

#[test]
fn a_hold_that_arrives_while_the_thread_is_searched_keeps_the_question_from_being_put() {
    let world = World::new(1);
    world.hold(false, 2);
    world.set("control-on.json", &World::control(true, 3));
    // The plan was said and `nika ask` may have been started: the thread is searched before another is asked.
    world.seed(1, Carry { plan: Some(World::saved_plan(1, true)), asked: Some(PlanQuestion { approval: String::new(), put: true, cancelled: 0 }), ..Carry::default() });
    world.flag("list-flips-hold", true);
    let (planner, ran) = (Planner::default(), ran_nothing());
    // Step 0: until the look in the thread has flipped the hold. Step 1: turns go by, and nothing is put.
    let step = Mutex::new((0u8, 0usize));
    live(&world, &world.holding(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if step.0 == 0 && w.dir.path().join("list-flips-hold.used").exists() {
            *step = (1, w.calls_of("tasks").len());
        }
        if step.0 == 1 {
            assert!(w.asks().is_empty(), "no question is put under the hold");
            if w.calls_of("tasks").len() >= step.1 + 25 {
                w.hold(false, 4);
                step.0 = 2;
            }
        }
        step.0 == 2 && w.asks().len() == 1
    });
    assert_eq!(world.asks().len(), 1, "put once, after the release");
}

// ------------------------------------------------------------------------------------------ item 7

#[test]
fn a_withdrawal_that_could_not_be_made_for_a_task_closed_in_nika_stays_owed_and_is_made_when_nika_is_back() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(0u8);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        if *step == 0 && all_asked(w, 2) {
            *step = 1;
            w.flag("withdraw-down", true);
            w.set_task_state(1, "cancelled");
        }
        if *step == 1 && w.entry(1).is_none() {
            assert_eq!(w.status_of(1), "pending", "Nanika could not be reached");
            std::thread::sleep(Duration::from_millis(100));
            *step = 2;
            w.flag("withdraw-down", false);
        }
        w.status_of(1) == "withdrawn"
    });
    assert_eq!(world.status_of(2), "pending");
}

#[test]
fn a_loop_that_cannot_carry_on_and_was_killed_withdraws_the_questions_of_the_tasks_it_closes_at_its_next_start() {
    let world = World::new(1);
    // What a loop with no way to resume leaves when it is killed: the plan said, the question open.
    world.seed(1, Carry { plan: Some(World::saved_plan(1, true)), asked: Some(PlanQuestion { approval: "apr_1".into(), put: true, cancelled: 0 }), ..Carry::default() });
    world.set("q-1.json", r#"{"id":"apr_1","status":"pending","title":"Run this plan?","thread_root":"msg_t1","answer":null,"answered_by":null}"#);
    world.set("qn", "1");
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.config(), &planner, &ran, |w| w.closed(1).is_some() && w.status_of(1) == "withdrawn");
    assert_eq!(world.closed(1).map(|c| c.0).as_deref(), Some("error"), "closed as interrupted, as before");
}

// ------------------------------------------------------------------------------------------ item 8

#[test]
fn the_note_about_waiting_plans_never_replaces_the_note_of_a_paused_run() {
    let world = World::new(2);
    world.hold(true, 3);
    // Task 1 waits for an answer; task 2's run is paused by the hold.
    world.seed(1, Carry { plan: Some(World::saved_plan(1, true)), asked: Some(PlanQuestion { approval: "apr_1".into(), put: true, cancelled: 0 }), ..Carry::default() });
    world.set("q-1.json", r#"{"id":"apr_1","status":"pending","title":"Run this plan?","thread_root":"msg_t1","answer":null,"answered_by":null}"#);
    world.set("qn", "1");
    world.set_task_state(2, "working");
    let pause = Pause { run: "run_x".into(), paused: true, seq: 3, by: Some("joan".into()), changes: 1, reported: true, said: true, ..Pause::default() };
    world.state().update("task_2", |entry| {
        entry.run = Some("run_x".into());
        entry.carry = Some(Carry { goal: "Do 2".into(), ..Carry::default() });
        entry.pause = Some(pause);
    }).unwrap();
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.holding(), &planner, &ran, turns(25, |w| !w.agent_notes().iter().any(|note| note.ends_with("for an answer"))));
    assert!(!world.agent_notes().iter().any(|note| note.ends_with("for an answer")), "{:?}", world.agent_notes());
}

#[test]
fn a_note_that_nika_did_not_take_is_not_remembered_as_told_and_is_given_again() {
    let world = World::new(1);
    world.flag("state-down", true);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let step = Mutex::new(false);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        let mut step = step.lock().unwrap();
        // The first attempt (and its retries) all fail; then Nanika is back.
        if !*step && w.calls_of("state").iter().filter(|c| c.get(1).map(String::as_str) == Some("blocked")).count() >= 4 {
            std::thread::sleep(Duration::from_millis(100));
            w.flag("state-down", false);
            *step = true;
        }
        w.dir.path().join("state-ok").exists()
    });
    let taken = std::fs::read_to_string(world.dir.path().join("state-ok")).unwrap();
    assert!(taken.contains("1 plan waits for an answer"), "{taken}");
}
