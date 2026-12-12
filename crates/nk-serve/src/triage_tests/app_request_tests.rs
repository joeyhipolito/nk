//! A request about the Nanika app the person is using (its theme, notifications, layout, its
//! settings) is answered in the thread with a button and the task is closed `done`: no plan,
//! no run, no question, no working state. A `nika` that refuses `--action` gets the reply alone.
//!
//! The fake `nika`, the scene and the triage helpers are the ones in `triage_tests`.

use super::*;

/// The real triage with a worker that answers `text` and counts its calls.
fn real_triage(config: &mut ServeConfig, text: &str) -> Arc<ScriptedWorker> {
    let worker = Arc::new(ScriptedWorker::new(text));
    let for_triage = Arc::clone(&worker);
    config.triage = Some(Arc::new(move |request, cancel| nk_triage::triage(request, for_triage.as_ref(), cancel)));
    worker
}

/// The calls up to and including the agent going idle after the closing; the loop's own
/// goodbye when it is stopped comes after and is not what these tests are about.
fn until_idle(world: &World) -> Vec<Call> {
    let calls = world.calls();
    let at = calls.iter().position(Call::closes_task).and_then(|closed| calls[closed..].iter().position(|c| c.verb() == "state" && c.has("idle")).map(|i| closed + i));
    calls.into_iter().take(at.map_or(usize::MAX, |i| i + 1)).collect()
}

#[test]
fn a_request_about_the_app_is_answered_with_a_button_and_closed_with_no_plan_no_run_no_question_and_no_working_state() {
    let world = World::with_request("@nk set theme to light");
    let mut config = world.config();
    let worker = real_triage(&mut config, "never used");
    let (answer, answered) = answers_with(Ok("not used".into()));
    config.answer = Some(answer);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);

    let reply = nk_triage::rules("@nk set theme to light").unwrap().reply.unwrap();
    let calls = until_idle(&world);
    let verbs: Vec<&str> = calls.iter().map(Call::verb).collect();
    assert_eq!(verbs, ["tasks", "members", "send", "task", "state"], "{calls:#?}");
    assert_eq!(calls[2].args[..5], ["send", "chan_1", reply.as_str(), "--thread", "msg_root"], "{:?}", calls[2].args);
    assert_eq!(calls[2].args[5], "--action");
    assert_eq!(calls[2].args.len(), 7);
    assert_eq!(
        calls[2].action().unwrap(),
        serde_json::json!({ "label": "Switch to light", "command": "settings.set", "args": { "setting": "theme", "value": "light" } })
    );
    assert_eq!(calls[3].args, ["task", "task_1", "--state", "done", "--result", "Answered in the thread."]);
    assert_eq!(calls[4].args, ["state", "idle", "--note", "waiting for tasks"]);
    assert!(!world.calls().iter().any(|c| c.verb() == "ask" || (c.verb() == "state" && c.has("working"))), "{calls:#?}");
    assert!(planner.asked().is_empty() && answered.lock().unwrap().is_empty());
    assert_eq!((driven.missions_started, worker.calls.load(Ordering::SeqCst)), (0, 0), "the rules decided, so no model was asked");
    assert!(driven.log.iter().any(|l| l.starts_with("task_1 is app, by the rules in ")), "{:?}", driven.log);
}

#[test]
fn each_kind_of_app_request_sends_its_own_button() {
    for (request, command, args) in [
        ("@nk switch to dark mode", "settings.set", serde_json::json!({ "setting": "theme", "value": "dark" })),
        ("@nk turn off notifications", "settings.set", serde_json::json!({ "setting": "notifications", "value": "off" })),
        ("@nk use the desk layout", "layout.switch", serde_json::json!({ "name": "desk" })),
        ("@nk open settings", "settings.open", serde_json::json!({})),
    ] {
        let world = World::with_request(request);
        let mut config = world.config();
        real_triage(&mut config, "never used");
        drive_to_the_close(&world, &config, &Planner::default());
        let sent: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "send").collect();
        assert_eq!(sent.len(), 1, "{request}");
        let action = sent[0].action().unwrap();
        assert_eq!((action["command"].as_str(), &action["args"]), (Some(command), &args), "{request}");
        assert_eq!(world.closing()[3], "done", "{request}");
    }
}

#[test]
fn a_nika_that_refuses_action_gets_the_reply_alone_and_one_line_in_the_log() {
    let world = World::with_request("@nk set theme to light");
    world.set("no-action", "");
    let mut config = world.config();
    real_triage(&mut config, "never used");
    let driven = drive_to_the_close(&world, &config, &Planner::default());

    let reply = nk_triage::rules("@nk set theme to light").unwrap().reply.unwrap();
    let calls = until_idle(&world);
    let verbs: Vec<&str> = calls.iter().map(Call::verb).collect();
    assert_eq!(verbs, ["tasks", "members", "send", "send", "task", "state"], "one refused try, then the plain reply: {calls:#?}");
    assert!(calls[2].has("--action"), "{:?}", calls[2].args);
    assert_eq!(calls[3].args, ["send", "chan_1", reply.as_str(), "--thread", "msg_root"]);
    assert!(reply.contains("⌘,") && reply.contains("/theme light"), "the keyboard way is in the reply: {reply}");
    assert_eq!(world.closing(), ["task", "task_1", "--state", "done", "--result", "Answered in the thread."]);
    let lines: Vec<&String> = driven.log.iter().filter(|l| l.contains("does not take `send --action`")).collect();
    assert_eq!(lines.len(), 1, "{:?}", driven.log);
}

#[test]
fn a_failure_that_is_not_a_refusal_keeps_the_button_on_every_try_and_still_closes_the_task() {
    let world = World::with_request("@nk set theme to light");
    world.set("fail-send", "");
    let mut config = world.config();
    real_triage(&mut config, "never used");
    let driven = drive_to_the_close(&world, &config, &Planner::default());
    let sends: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "send").collect();
    assert!(sends.len() >= 2 && sends.iter().all(|c| c.has("--action")), "{sends:#?}");
    assert!(driven.log.iter().any(|l| l.contains("could not post in the thread of task_1")), "{:?}", driven.log);
    assert!(!driven.log.iter().any(|l| l.contains("does not take `send --action`")), "{:?}", driven.log);
    assert_eq!(world.closing()[3], "done");
}

#[test]
fn an_app_answer_from_the_model_is_sent_with_its_button() {
    let world = World::with_request("make the app a bit brighter");
    let mut config = world.config();
    let action = AppAction { label: "Switch to light".into(), command: "settings.set".into(), args: serde_json::json!({ "setting": "theme", "value": "light" }) };
    let (triage, seen) = triage_says(app_decision(Some("That is a setting of the Nanika app."), Some(action)));
    config.triage = Some(triage);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);
    let sent: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "send").collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].args[2], "That is a setting of the Nanika app.");
    assert_eq!(sent[0].action().unwrap()["label"], "Switch to light");
    assert_eq!(world.closing(), ["task", "task_1", "--state", "done", "--result", "Answered in the thread."]);
    assert!(planner.asked().is_empty());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(driven.log.iter().any(|l| l == "task_1 is app, by the model in 2.1s"), "{:?}", driven.log);
}

#[test]
fn an_app_answer_with_no_button_sends_the_reply_alone() {
    let world = World::with_request("change my avatar");
    let mut config = world.config();
    config.triage = Some(triage_says(app_decision(Some("Change your avatar in Settings."), None)).0);
    drive_to_the_close(&world, &config, &Planner::default());
    let calls = world.calls();
    let send = calls.iter().find(|c| c.verb() == "send").unwrap();
    assert_eq!(send.args, ["send", "chan_1", "Change your avatar in Settings.", "--thread", "msg_root"]);
    assert_eq!(world.closing()[3], "done");
}

#[test]
fn an_app_decision_with_no_reply_is_not_dropped_it_is_planned_as_work() {
    let world = World::with_request("hmm the app");
    let mut config = world.config();
    config.triage = Some(triage_says(app_decision(None, None)).0);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert_eq!(planner.asked(), [("hmm the app".to_string(), None, Some(Size::Normal))]);
}

#[test]
fn an_app_request_is_answered_even_when_the_repo_word_is_wrong() {
    let world = World::with_request("@nk set theme to light repo:/nowhere/at/all");
    let mut config = world.config();
    real_triage(&mut config, "never used");
    drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(world.closing()[3], "done");
    assert!(world.calls().iter().any(|c| c.verb() == "send" && c.has("--action")));
    assert!(!world.sends().iter().any(|s| s.contains("git repository")), "{:?}", world.sends());
}

#[test]
fn do_makes_an_app_sounding_request_work_and_triage_is_not_asked() {
    let world = World::with_request("@nk do: set theme to light");
    let mut config = world.config();
    let (triage, asked) = triage_must_not_run();
    config.triage = Some(triage);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert!(asked.lock().unwrap().is_empty());
    assert_eq!(planner.asked(), [("set theme to light".to_string(), None, None)]);
    assert!(!world.calls().iter().any(|c| c.has("--action")));
}

#[test]
fn a_request_to_build_dark_mode_is_work_not_an_app_request() {
    let world = World::with_request("@nk add dark mode to shop.example");
    let mut config = world.config();
    let worker = real_triage(&mut config, r#"{"kind":"work","size":"normal"}"#);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert_eq!(worker.calls.load(Ordering::SeqCst), 1, "the rules left it to the model");
    assert_eq!(planner.asked(), [("@nk add dark mode to shop.example".to_string(), None, Some(Size::Normal))]);
    assert!(!world.calls().iter().any(|c| c.has("--action")));
}

#[test]
fn with_no_triage_an_app_sounding_request_is_planned_exactly_as_before() {
    let world = World::with_request("@nk set theme to light");
    let config = world.config();
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert_eq!(planner.asked(), [("@nk set theme to light".to_string(), None, None)]);
    assert!(!world.calls().iter().any(|c| c.has("--action")));
}

#[test]
fn someone_who_may_not_ask_gets_no_app_answer() {
    let world = World::with_request("@nk set theme to light");
    world.set_task("mem_ana", "msg_root", "@nk set theme to light");
    let mut config = world.config();
    real_triage(&mut config, "never used");
    drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(world.closing()[3], "cancelled");
    assert!(!world.calls().iter().any(|c| c.has("--action")));
}
