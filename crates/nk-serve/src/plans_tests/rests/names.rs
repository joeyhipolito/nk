//! For the questions a run asks: Nanika is given `"{name}": {the engine's title}`, and everything
//! inside the engine keeps the engine's own title (the gate's question, the entry's copy, the thread's lines). A
//! question put before names were added, under the engine's title alone, is found again and never asked twice.

use super::round2::drop_the_id;
use super::*;
use crate::server::rest::{Pending, find_pending_in};

fn named(name: &str) -> String {
    format!("\"{name}\": {QUESTION}")
}

fn listing(title: &str, status: &str, thread: &str) -> String {
    format!(r#"[{{"id":"apr_7","status":"{status}","title":{},"thread_root":"{thread}"}}]"#, serde_json::json!(title))
}

fn found(listing: String, title: &str) -> Option<String> {
    match find_pending_in(Ok(listing), "msg_t1", title) {
        Pending::Found(id) => Some(id),
        Pending::Gone | Pending::Unknown => None,
    }
}

#[test]
fn a_question_is_looked_for_under_the_engines_title_and_under_the_title_with_a_name() {
    assert_eq!(found(listing(QUESTION, "pending", "msg_t1"), QUESTION).as_deref(), Some("apr_7"), "asked before names were added");
    assert_eq!(found(listing(&named("Add the parser"), "pending", "msg_t1"), QUESTION).as_deref(), Some("apr_7"), "asked after it, whatever the name");
    assert_eq!(found(listing(&named("Add the \"parser\""), "pending", "msg_t1"), QUESTION).as_deref(), Some("apr_7"), "a name with quotes in it");
    assert_eq!(found(listing(&named("x"), "answered", "msg_t1"), QUESTION), None, "only an open one");
    assert_eq!(found(listing(&named("x"), "pending", "msg_t2"), QUESTION), None, "only in this thread");
    assert_eq!(found(listing("\"x\": Another question", "pending", "msg_t1"), QUESTION), None, "only this question");
    assert_eq!(found(listing(&format!("{QUESTION} again"), "pending", "msg_t1"), QUESTION), None);
}

#[test]
fn a_run_that_asks_has_its_question_titled_with_the_works_name_and_the_engines_title_stays_everywhere_inside() {
    let world = World::new(1);
    world.set("help.txt", HELP_WITH_RUN);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        rests_on_a_question(w)
    });
    let asks: Vec<Vec<String>> = world.calls_of("ask").into_iter().filter(|call| call.get(1).is_some_and(|title| title.ends_with(QUESTION))).collect();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(asks[0][1], named(ONE), "Nanika is given the name of the work in front of the engine's title");
    assert_eq!(arg_after(&asks[0], "--detail").as_deref(), Some("$0.50 is spent of the $0.40 budget."), "nothing else of the question changes");
    // What the engine was asked, what the entry keeps and what the thread says: the engine's own title.
    assert_eq!(*rest.gated.lock().unwrap(), [("run_r1".to_string(), QUESTION.to_string())]);
    assert_eq!(asked_of(&world, 1).map(|asked| asked.title).as_deref(), Some(QUESTION));
    let said = world.said_in("msg_t1");
    assert_eq!(lines_with(&world, "msg_t1", &format!("Waiting for an answer: {QUESTION}")), 1, "{said:#?}");
    assert!(said.iter().all(|line| !line.contains(&named(ONE))), "the thread is the work's own and needs no name: {said:#?}");
}

#[test]
fn a_question_that_may_exist_under_the_engines_title_is_found_and_not_asked_again() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, rests_on_a_question);
    assert!(world.calls_of("ask").is_empty(), "a question put before names were added is taken up: {:?}", world.calls_of("ask"));
    assert_eq!(asked_of(&world, 1).map(|asked| asked.approval).as_deref(), Some("apr_1"));
}

#[test]
fn a_question_that_may_exist_under_the_new_title_is_found_and_not_asked_again() {
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    world.set("q-1.json", &format!(r#"{{"id":"apr_1","status":"pending","title":{},"thread_root":"msg_t1","answer":null,"answered_by":null}}"#, serde_json::json!(named(ONE))));
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, rests_on_a_question);
    assert!(world.calls_of("ask").is_empty(), "{:?}", world.calls_of("ask"));
    assert_eq!(asked_of(&world, 1).map(|asked| asked.approval).as_deref(), Some("apr_1"));
}

#[test]
fn a_question_put_again_after_the_person_could_not_answer_it_is_titled_with_the_name_too() {
    // The run rests; someone who may not answer answers it; the loop puts the question again, and the new one is named.
    let world = World::new(1);
    seed_rest(&world, 1, "run_x", 1, None);
    drop_the_id(&world, 1);
    world.set("q-1.json", r#"{"id":"apr_1","status":"withdrawn","title":"x","thread_root":"msg_t1","answer":null,"answered_by":null}"#);
    let (planner, rest) = (Planner::default(), Arc::new(Rest::default()));
    rest.remember("run_x", ONE);
    live_rest(&world, &config_for(&world, &rest), &planner, &rest, rests_on_a_question);
    let asks = world.calls_of("ask");
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(asks[0][1], named(ONE));
}

#[test]
fn a_run_that_waits_in_place_for_its_answer_has_its_question_titled_with_the_name_too() {
    // At the limit the second run asks and waits in place (`nika ask --wait`), through the Nanika link.
    let world = World::new(2);
    let (planner, rest, done) = (Planner::default(), Arc::new(Rest::default()), Mutex::new(HashSet::new()));
    rest.asks(ONE);
    rest.asks(TWO);
    let mut config = config_for(&world, &rest);
    config.rests_ahead = 1;
    live_rest(&world, &config, &planner, &rest, |w| {
        say_run(w, 1, &done, 100);
        if rests_on_a_question(w) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        question_calls(w).len() == 2 && rest.trail().iter().any(|line| line.starts_with(&format!("not answered {TWO}")))
    });
    let calls = question_calls(&world);
    assert_eq!(calls[0][1], named(ONE), "the run that rests");
    assert!(calls[1].iter().any(|arg| arg == "--wait"));
    assert_eq!(calls[1][1], named(TWO), "the run that waits in place: {:?}", calls[1]);
    // The thread of the one that waited says the engine's title.
    assert_eq!(lines_with(&world, "msg_t2", &format!("Waiting for an answer: {QUESTION}")), 1, "{:#?}", world.said_in("msg_t2"));
    assert!(world.said_in("msg_t2").iter().all(|line| !line.contains(&named(TWO))), "{:#?}", world.said_in("msg_t2"));
}
