//! Round 2 of `nk-context`: Nanika's answer is believed only when it is whole (item 1 of the
//! brief; findings 6, 7 and 8 of the outside review, and the `problem` sentence the lead added),
//! and the correction that the start moved arrives (item 8; finding 9).

use super::*;

#[test]
fn only_an_error_about_the_mac_command_itself_counts_as_an_old_nika() {
    use crate::place::lacks_mac;
    assert!(lacks_mac(r#"nika mac exited with 1: crew: unknown command "mac"; run `nika help`"#));
    assert!(lacks_mac("nika mac exited with 2: Error: unknown command: mac sync"));
    assert!(!lacks_mac(r#"nika mac exited with 1: crew: unknown channel "chan_1""#), "a channel is not the command");
    assert!(!lacks_mac("nika mac exited with 1: unknown machine"));
    assert!(!lacks_mac(r#"nika mac exited with 1: crew: unknown command "machine"; run `nika help`"#), "another command is not mac");
    assert!(!lacks_mac("nika mac exited with 1: cannot reach the server"));
}

#[test]
fn an_unknown_channel_error_leaves_the_task_for_the_next_poll_and_is_not_remembered_as_an_old_nika() {
    let world = World::new();
    world.flag("unknown-channel");
    let mut config = world.config();
    config.channel_repos.insert("runs".into(), world.repo.clone());
    let seen = Seen::default();
    drive(&world, config, &seen, &world.head, |world| world.with_verb("mac", "where").len() >= 2);
    let calls = world.calls();
    assert!(calls.iter().all(|c| c.verb() != "send" && c.verb() != "task"), "nothing was done with the task: {calls:#?}");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0, "the settings map must not stand in for Nanika");
}

#[test]
fn an_answer_with_a_folder_but_no_repository_is_unreadable_and_the_task_waits() {
    let world = World::new();
    world.set_where(false, true);
    let seen = Seen::default();
    drive(&world, world.config(), &seen, &world.head, |world| world.with_verb("mac", "where").len() >= 2);
    let calls = world.calls();
    assert!(calls.iter().all(|c| c.verb() != "send" && c.verb() != "task"), "nothing was done with the task: {calls:#?}");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0, "a folder with no repository behind it is not believed");
}

#[test]
fn a_repository_nika_names_with_no_folder_here_is_not_replaced_by_the_settings_map() {
    let world = World::new();
    world.set_where(true, false);
    let mut config = world.config();
    config.channel_repos.insert("runs".into(), world.repo.clone());
    let seen = Seen::default();
    drive(&world, config, &seen, &world.head, closed_and_idle);
    let expected = "This channel's repository is crew, and this Mac has no folder for it yet. Add one in Nanika, or run `nika mac add crew <folder>`, then ask again.";
    assert_eq!(world.sends(), vec![expected.to_string()]);
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0, "no run in the settings folder");
}

// ------------------------------------------- a folder this computer has and could not look at

/// What Nanika prints for a channel whose repository this computer has a folder for and could not
/// look at: `copy` is null and `problem` says why.
fn nika_could_not_look(world: &World, problem: &str) {
    let answer = serde_json::json!({
        "repository": {"id": "repo_01", "name": "crew", "default_branch": "lead/trunk"},
        "machine": {"id": "mch_01", "name": MACHINE},
        "copy": null,
        "problem": problem,
    });
    world.set("where.json", &answer.to_string());
}

#[test]
fn a_repository_with_a_folder_that_could_not_be_looked_at_makes_the_task_wait_and_the_log_says_why() {
    let world = World::new();
    nika_could_not_look(&world, "git did not answer in time");
    let mut config = world.config();
    config.channel_repos.insert("runs".into(), world.repo.clone());
    let seen = Seen::default();
    let log = drive(&world, config, &seen, &world.head, |world| world.with_verb("mac", "where").len() >= 2);
    let calls = world.calls();
    assert!(calls.iter().all(|c| c.verb() != "send" && c.verb() != "task"), "not closed, not told there is no folder: {calls:#?}");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0, "and the settings map does not stand in for it");
    assert!(log.iter().any(|line| line.contains("git did not answer in time")), "the loop's log carries Nanika's sentence: {log:?}");
}

#[test]
fn a_null_copy_with_no_problem_still_closes_the_task_with_the_no_folder_message() {
    // Both spellings of "no problem": the key missing (`set_where`) and the key null.
    for null_problem in [false, true] {
        let world = World::new();
        world.set_where(true, false);
        if null_problem {
            let answer = serde_json::json!({
                "repository": {"id": "repo_01", "name": "crew", "default_branch": "lead/trunk"},
                "machine": {"id": "mch_01", "name": MACHINE},
                "copy": null,
                "problem": null,
            });
            world.set("where.json", &answer.to_string());
        }
        let seen = Seen::default();
        drive(&world, world.config(), &seen, &world.head, closed_and_idle);
        let expected = "This channel's repository is crew, and this Mac has no folder for it yet. Add one in Nanika, or run `nika mac add crew <folder>`, then ask again.";
        assert_eq!(world.sends(), vec![expected.to_string()], "null problem: {null_problem}");
        assert_eq!(seen.runs.load(Ordering::SeqCst), 0);
    }
}

// ------------------------------------------------------- the correction arrives (item 8)

/// The fake `nika` of the world, with a `send` of the correction that is slow and says when it is
/// done: it appends the message to `moved-sent` after a second. A correction sent from a thread
/// that nobody waits for would still be on its way when the task is closed.
fn nika_with_a_slow_correction() -> String {
    let slow = SCRIPT.replace(
        "  send) ",
        "  send) case \"$3\" in \"The start moved\"*) sleep 1; echo \"$3\" >> \"$dir/moved-sent\" ;; esac; ",
    );
    assert_ne!(slow, SCRIPT, "the fake nika was not changed");
    slow
}

#[test]
fn the_correction_that_the_start_moved_is_in_the_thread_before_the_task_is_closed() {
    let world = World::new();
    world.set("crew", &crate::fakenika::script(&nika_with_a_slow_correction()));
    let seen = Seen::default();
    // The workspace starts from another commit than the plan said.
    let moved = "f".repeat(40);
    // What had been sent when the task was closed and the agent went idle.
    let at_close = Mutex::new(None::<String>);
    drive(&world, world.config(), &seen, &moved, |world| {
        if !closed_and_idle(world) {
            return false;
        }
        *at_close.lock().unwrap() = Some(std::fs::read_to_string(world.dir.path().join("moved-sent")).unwrap_or_default());
        true
    });
    let sent = at_close.into_inner().unwrap().unwrap_or_default();
    assert!(sent.contains(MOVED), "the correction had not arrived when the task was closed: {sent:?}");
}

#[test]
fn the_correction_is_said_once_and_in_the_tasks_thread() {
    let world = World::new();
    let seen = Seen::default();
    let moved = "f".repeat(40);
    drive(&world, world.config(), &seen, &moved, closed_and_idle);
    let sends: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "send" && c.args.get(2).is_some_and(|t| t == MOVED)).collect();
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0].args[1], "chan_1");
    assert_eq!(sends[0].args[3], "--thread");
    assert_eq!(sends[0].args[4], "msg_root");
}
