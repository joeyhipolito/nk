//! A request made inside a thread is understood from the thread.
//!
//! The planner is given the messages before the one that asked; they are kept with the task so a
//! plan made again (feedback, a place that was waited for, a restart) is made from the same lines and
//! the thread is not read a second time; and a message that only points ("^", a bare mention) takes
//! the asker's own earlier words as the request.
//!
//! The fake `nika`, the scene, the fake planner (which records the lines it is asked with) and the
//! triage helpers are the ones in `triage_tests`. The agent is `mem_nk`, the asker `mem_joan`.

use super::*;

const JOAN: &str = "mem_joan";
const NK: &str = "mem_nk";
const ANA: &str = "mem_ana";

/// Puts a thread in the fake `nika` (its root first) and makes the task one that `joan` asked in the
/// message `m_ask`, which comes after `earlier` and before one more message the loop must never read.
fn in_thread(world: &World, earlier: &[(&str, &str)], request: &str) {
    let message = |id: String, author: &str, text: &str| serde_json::json!({"id": id, "author_id": author, "text": text, "deleted": false});
    let mut all: Vec<serde_json::Value> = earlier.iter().enumerate().map(|(n, (author, text))| message(if n == 0 { "msg_root".into() } else { format!("m{n}") }, author, text)).collect();
    all.push(message("m_ask".into(), JOAN, request));
    all.push(message("m_after".into(), JOAN, "posted later"));
    let root = all.remove(0);
    world.set("thread.json", &serde_json::json!({"root": root, "replies": all, "task": null}).to_string());
    world.set_task(JOAN, "m_ask", request);
}

/// The lines the loop makes of `earlier`: who said it, and what.
fn lines(earlier: &[(&str, &str)]) -> Vec<String> {
    earlier.iter().map(|(author, text)| format!("{}: {text}", match *author { JOAN => "joan", NK => "nk", ANA => "ana", _ => "someone" })).collect()
}

fn lookups(world: &World) -> usize {
    world.calls().iter().filter(|c| c.verb() == "thread").count()
}

/// The thread of the live afternoon: a finished task, then the asker's words with no mention.
const LIVE: [(&str, &str); 4] = [
    (JOAN, "@nk create todo app, rust, web, ultrafast"),
    (NK, "Run accepted. Branch nk/run_7 in /work/todo"),
    (JOAN, "where is the link to test"),
    (JOAN, "also on my phone"),
];

fn state_of(world: &World, task: &str) -> Option<crate::state::Entry> {
    StateFile::open(&world.dir.path().join("serve-state.json")).unwrap().get(task).unwrap()
}

// ------------------------------------------------------------------ the planner is given the thread

#[test]
fn a_mention_inside_a_thread_that_is_sorted_as_work_gives_the_planner_the_messages_before_it_in_order_with_who_said_them() {
    let world = World::with_request("x");
    in_thread(&world, &LIVE[..3], "@nk run it");
    let mut config = world.config();
    let (triage, _) = triage_says(decision(Kind::Work, Some(Size::Normal), None));
    config.triage = Some(triage);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert_eq!(planner.asked()[0].0, "@nk run it", "the request is what it was");
    assert_eq!(planner.threads(), [lines(&LIVE[..3])], "the three messages before it, oldest first, with who said them");
    assert_eq!(lookups(&world), 1, "the thread is read once, for the sorting and the planner together");
}

#[test]
fn a_request_that_starts_a_thread_gives_the_planner_no_lines_and_makes_no_nika_thread_call() {
    let world = World::with_request("Add the parser");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Work, Some(Size::Normal), None)).0);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert_eq!(planner.threads(), [Vec::<String>::new()]);
    assert_eq!(lookups(&world), 0);
}

#[test]
fn a_reply_is_planned_with_its_thread_whether_triage_is_off_or_the_person_insisted_with_do() {
    for (request, triage_on) in [("@nk run it", false), ("@nk do: run it", true)] {
        let world = World::with_request("x");
        in_thread(&world, &LIVE[..3], request);
        let mut config = world.config();
        if triage_on {
            config.triage = Some(triage_must_not_run().0);
        }
        let planner = Planner::default();
        drive_to_the_close(&world, &config, &planner);
        assert_eq!(planner.threads(), [lines(&LIVE[..3])], "{request:?}, triage on: {triage_on}");
        assert_eq!(lookups(&world), 1, "{request:?}");
    }
}

#[test]
fn only_the_last_ten_messages_go_to_the_planner_each_cut_at_a_thousand_characters() {
    let world = World::with_request("x");
    let long = "w".repeat(1_500);
    let many: Vec<(&str, String)> = (0..12).map(|n| (if n % 2 == 0 { JOAN } else { NK }, if n == 11 { long.clone() } else { format!("message {n}") })).collect();
    let earlier: Vec<(&str, &str)> = many.iter().map(|(who, text)| (*who, text.as_str())).collect();
    in_thread(&world, &earlier, "@nk run it");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Work, Some(Size::Normal), None)).0);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    let given = &planner.threads()[0];
    assert_eq!(given.len(), 10, "{given:?}");
    assert_eq!(given[0], "joan: message 2");
    assert!(given[9].starts_with("nk: w") && given[9].chars().count() < 1_020, "cut: {}", given[9].chars().count());
}

// ------------------------------------------------------------------ a message that only points

#[test]
fn a_message_that_only_points_takes_the_askers_own_words_after_the_agents_last_message() {
    let world = World::with_request("x");
    in_thread(&world, &LIVE, "@nk ^");
    let mut config = world.config();
    let (triage, sorted) = triage_says(decision(Kind::Work, Some(Size::Normal), None));
    config.triage = Some(triage);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);

    let taken = "where is the link to test\nalso on my phone";
    let sorted = sorted.lock().unwrap().clone();
    assert_eq!(sorted.len(), 1);
    assert_eq!(sorted[0].text, taken, "the sorting is given the words the mention pointed at");
    assert_eq!(sorted[0].thread, lines(&LIVE), "and the thread before the asking message");
    assert_eq!(planner.asked()[0].0, taken, "the planner too");
    assert_eq!(planner.threads(), [lines(&LIVE)]);
    assert!(driven.log.iter().any(|l| l.contains("task_1") && l.contains("joan") && l.contains("points")), "the loop's log says what it did: {:?}", driven.log);
}

#[test]
fn a_bare_mention_an_empty_message_a_sign_and_an_emoji_all_point() {
    for request in ["@nk", "@nk ^", "@nk ?", "@nk !", "@nk 👍", "@nk  ^ ^"] {
        let world = World::with_request("x");
        in_thread(&world, &LIVE, request);
        let mut config = world.config();
        let (triage, sorted) = triage_says(decision(Kind::Work, Some(Size::Normal), None));
        config.triage = Some(triage);
        drive_to_the_close(&world, &config, &Planner::default());
        assert_eq!(sorted.lock().unwrap()[0].text, "where is the link to test\nalso on my phone", "{request:?}");
    }
}

#[test]
fn another_persons_words_between_are_not_taken_only_the_askers() {
    let world = World::with_request("x");
    let earlier = [(JOAN, "first idea"), (ANA, "not for the agent"), (JOAN, "second idea")];
    in_thread(&world, &earlier, "@nk ^");
    let mut config = world.config();
    let (triage, sorted) = triage_says(decision(Kind::Work, Some(Size::Normal), None));
    config.triage = Some(triage);
    drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(sorted.lock().unwrap()[0].text, "first idea\nsecond idea", "the agent has written nothing in this thread: from its first message on");
    assert_eq!(sorted.lock().unwrap()[0].thread, lines(&earlier), "the thread is context whole, ana's words in it");
}

#[test]
fn the_agents_message_between_ends_what_is_taken_and_only_what_came_after_it_is() {
    let world = World::with_request("x");
    let earlier = [(JOAN, "old words"), (NK, "Run accepted."), (JOAN, "new words"), (ANA, "hm"), (JOAN, "more new words")];
    in_thread(&world, &earlier, "@nk ?");
    let mut config = world.config();
    let (triage, sorted) = triage_says(decision(Kind::Work, Some(Size::Normal), None));
    config.triage = Some(triage);
    drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(sorted.lock().unwrap()[0].text, "new words\nmore new words");
}

#[test]
fn with_nothing_to_take_the_reply_is_the_one_of_today() {
    // The agent spoke last, a thread Nanika cannot read, and a thread of other people's words only.
    let cases: [(&str, Vec<(&str, &str)>); 2] = [("the agent spoke last", vec![(JOAN, "old words"), (NK, "Run accepted.")]), ("only another person wrote", vec![(ANA, "hello there"), (ANA, "anyone?")])];
    for (name, earlier) in cases {
        let world = World::with_request("x");
        in_thread(&world, &earlier, "@nk ^");
        let mut config = world.config();
        let worker = Arc::new(ScriptedWorker::new("never used"));
        let for_triage = Arc::clone(&worker);
        config.triage = Some(Arc::new(move |request, cancel| nk_triage::triage(request, for_triage.as_ref(), cancel)));
        let planner = Planner::default();
        drive_to_the_close(&world, &config, &planner);
        assert_eq!(world.sends(), ["I'm here. Tell me what you want done."], "{name}");
        assert_eq!(world.closing()[3], "done", "{name}");
        assert!(planner.asked().is_empty(), "{name}");
    }
    // A thread Nanika cannot read: nothing to take either.
    let world = World::with_request("x");
    in_thread(&world, &LIVE, "@nk ^");
    world.set("thread.json", "this is not json");
    let mut config = world.config();
    config.triage = Some(Arc::new(|request, cancel| nk_triage::triage(request, &ScriptedWorker::new("never used"), cancel)));
    let driven = drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(world.sends(), ["I'm here. Tell me what you want done."]);
    assert!(driven.log.iter().any(|l| l.contains("could not read the thread of task_1")), "{:?}", driven.log);
}

#[test]
fn a_message_with_words_in_it_is_sorted_by_its_words_and_the_thread_not_replaced() {
    let world = World::with_request("x");
    in_thread(&world, &LIVE, "@nk run it");
    let mut config = world.config();
    let (triage, sorted) = triage_says(decision(Kind::Work, Some(Size::Normal), None));
    config.triage = Some(triage);
    drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(sorted.lock().unwrap()[0].text, "@nk run it");
    assert_eq!(sorted.lock().unwrap()[0].thread, lines(&LIVE));
    // A word the old rules would call a pointer is still a message with words in it.
    let world = World::with_request("x");
    in_thread(&world, &LIVE, "@nk this");
    let mut config = world.config();
    let (triage, sorted) = triage_says(decision(Kind::Work, Some(Size::Normal), None));
    config.triage = Some(triage);
    drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(sorted.lock().unwrap()[0].text, "@nk this");
}

#[test]
fn a_pointer_that_is_a_question_is_answered_from_the_taken_words_with_the_thread_as_context() {
    let world = World::with_request("x");
    in_thread(&world, &LIVE, "@nk ?");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Question, None, None)).0);
    let (answer, asked) = answers_with(Ok("There is no hosted link.".into()));
    config.answer = Some(answer);
    drive_to_the_close(&world, &config, &Planner::default());
    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].text, "where is the link to test\nalso on my phone");
    assert_eq!(asked[0].thread, lines(&LIVE));
    assert_eq!(lookups(&world), 1);
}

#[test]
fn the_taken_words_are_read_as_if_they_had_carried_the_mention_so_a_do_in_them_counts() {
    let world = World::with_request("x");
    let earlier = [(NK, "hello"), (JOAN, "do: add the flag")];
    in_thread(&world, &earlier, "@nk ^");
    let mut config = world.config();
    let (triage, asked) = triage_must_not_run();
    config.triage = Some(triage);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);
    assert!(asked.lock().unwrap().is_empty(), "do: is work and is not sorted");
    assert_eq!(planner.asked()[0].0, "add the flag");
    assert!(driven.log.iter().any(|l| l == "task_1 is work, as asked with do: or plan:"), "{:?}", driven.log);
}

// ------------------------------------------------------------------ what was read is kept

#[test]
fn a_plan_made_again_after_feedback_is_given_the_same_lines() {
    let world = World::with_request("x");
    in_thread(&world, &LIVE[..3], "@nk run it");
    world.set("answers", "make it smaller\nstop\n");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Work, Some(Size::Normal), None)).0);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    let expected = lines(&LIVE[..3]);
    assert_eq!(planner.threads(), [expected.clone(), expected], "the plan and the plan after the feedback");
    assert_eq!(planner.asked().len(), 2);
    assert_eq!(lookups(&world), 1, "not read a second time");
}

#[test]
fn a_restart_between_the_sorting_and_the_plan_plans_from_the_lines_that_were_kept_with_no_second_thread_call() {
    let world = World::with_request("x");
    in_thread(&world, &LIVE[..3], "@nk run it");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Work, Some(Size::Normal), None)).0);
    config.resume = Some(Arc::new(|_run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, _history: Arc<HistoryFn>, _cancel: &CancelToken| Err(Fault::internal("nothing is resumed here"))));
    // First life: stopped while the planner works. The task is left as it is, carried on at the next start.
    let hanging = Planner::hanging();
    drive(&world, &config, &hanging, |_| !hanging.asked().is_empty());
    let carry = state_of(&world, "task_1").and_then(|entry| entry.carry).expect("the task is carried");
    assert_eq!(carry.thread, lines(&LIVE[..3]), "the lines are in the task's entry with the goal");
    assert_eq!(carry.plan, None, "the plan was not made");

    // Second life: Nanika's thread cannot be read any more, and the plan is made from the lines kept. Its
    // question is left open: this fake `nika` never marks a task working, so a task closed from the
    // carried-on road would be seen again, as a new one, in the same turn's listing.
    world.set("thread.json", "this is not json");
    world.set("answers", "");
    let planner = Planner::default();
    drive(&world, &config, &planner, |calls| calls.iter().any(|c| c.verb() == "ask"));
    assert_eq!(planner.threads(), [lines(&LIVE[..3])]);
    assert_eq!(lookups(&world), 1, "one `nika thread` call over both lives");
}

#[test]
fn a_task_that_waits_for_a_place_among_the_plans_keeps_its_lines_and_is_planned_with_them() {
    let world = World::with_request("x");
    in_thread(&world, &LIVE[..3], "@nk run it");
    // Two tasks: one asked in a thread of its own (its plan is asked about and stays open), and the
    // reply, which finds no place free.
    let reply = serde_json::json!({
        "id": "task_2", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "m_ask",
        "requested_by": JOAN, "assignee": NK, "title": "Run it", "request": "@nk run it",
        "state": "created", "created_at": 2, "updated_at": 2, "result": null
    });
    let first = serde_json::json!({
        "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_other", "source_message_id": "msg_other",
        "requested_by": JOAN, "assignee": NK, "title": "First", "request": "Add the parser",
        "state": "created", "created_at": 1, "updated_at": 1, "result": null
    });
    world.set("tasks.json", &serde_json::json!([first, reply]).to_string());
    world.set("answers", "");
    let mut config = world.config();
    config.plans_ahead = 1;
    config.resume = Some(Arc::new(|_run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, _history: Arc<HistoryFn>, _cancel: &CancelToken| Err(Fault::internal("nothing is resumed here"))));
    config.triage = Some(triage_says(decision(Kind::Work, Some(Size::Normal), None)).0);
    let planner = Planner::default();
    drive(&world, &config, &planner, |_| state_of(&world, "task_2").is_some_and(|entry| entry.sorted.is_some()));
    assert_eq!(planner.asked().len(), 1, "only the first task was planned: {:?}", planner.asked());
    let sorted = state_of(&world, "task_2").and_then(|entry| entry.sorted).expect("sorted, waiting for a place");
    assert_eq!(sorted.thread, lines(&LIVE[..3]), "its lines are kept with what the sorting found");

    // Second life, with room: planned from what was kept, the thread not read again.
    world.set("thread.json", "this is not json");
    config.plans_ahead = 3;
    let second = Planner::default();
    drive(&world, &config, &second, |_| !second.asked().is_empty());
    assert_eq!(second.asked()[0].0, "@nk run it");
    assert_eq!(second.threads(), [lines(&LIVE[..3])]);
    assert_eq!(lookups(&world), 1, "one `nika thread` call over both lives");
}
