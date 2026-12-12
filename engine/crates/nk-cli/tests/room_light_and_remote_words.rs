//! With the real `nk` binary in a throwaway world: the words of the room's light checks and of what the first real runs taught
//! about remote checks. The real `colab` tool is never started.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::World;
use std::fs;

const ENV_SIGNALS: [(&str, &str); 1] = [("NK_ROOM_SIGNALS", "fixed")];

/// Rule 1's words: the help says which checks take no room, how a command is read, and the key.
#[test]
fn room_light_and_remote_words_the_help_says_which_checks_take_no_room_and_names_light_programs() {
    let world = World::new();
    let ran = world.nk(&["--help"]);
    assert_eq!(ran.code, 0);
    for words in ["A light check takes no room", "light list", "light_programs", "when\nit cannot tell", "failed there before the work", "never when it holds", "any backtick", "a light check never goes to another machine", "under --baseline require", "git cannot judge it"] {
        let flat = ran.stdout.replace("\r\n", "\n");
        assert!(flat.contains(words) || flat.replace('\n', " ").contains(&words.replace('\n', " ")), "{words}: {}", ran.stdout);
    }
}

/// Rule 1: a bad `light_programs` is refused by name, as every bad key of `room.json` is, and `nk room status` refuses too.
#[test]
fn room_light_and_remote_words_a_bad_light_programs_in_room_json_is_refused_by_name_and_the_command_does_not_run() {
    let world = World::new();
    let room = world.path().join("room");
    fs::create_dir_all(&room).unwrap();
    fs::write(room.join("room.json"), r#"{"light_programs": "grep"}"#).unwrap();
    let marker = world.path().join("ran");
    let env = [("NK_ROOM", "on"), ("NK_ROOM_DIR", room.to_str().unwrap()), ("NK_ROOM_SIGNALS", ENV_SIGNALS[0].1)];
    let ran = world.nk_env("claude-all", &env, &["room", "run", "--", "touch", marker.to_str().unwrap()]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("`light_programs`"), "{}", ran.stderr);
    assert!(!marker.exists());
    let status = world.nk_env("claude-all", &env, &["room", "status"]);
    assert_eq!(status.code, 2, "{}", status.stderr);
    // A good one is read, and the room goes on as before.
    fs::write(room.join("room.json"), r#"{"light_programs": ["grep", "wc"]}"#).unwrap();
    let ok = world.nk_env("claude-all", &env, &["room", "run", "--", "touch", marker.to_str().unwrap()]);
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(marker.exists());
}

/// Rule 2 and rule 4 in the real `nk remote status`: the fifth count (a state written before that count existed reads as 0) and the texts that keep a check here.
#[test]
fn room_light_and_remote_words_nk_remote_status_says_the_fifth_count_and_each_text_that_keeps_a_check_here() {
    let world = World::new();
    let (program, _) = nk_remote::testing::write_stand_in(&world.path().join("tool")).unwrap();
    let text = format!(
        r#"{{"program": "{}", "remote_root": "{}", "machine": "nk-test", "repositories": [{{"repo": "{}", "send_when": ["cargo test"], "never_when": ["$PWD/crates/demo-roads/out", "--ignored"]}}]}}"#,
        program.display(),
        world.path().join("machine-root").display(),
        world.repo().display()
    );
    world.write(".alluka/engine/remote.json", &text);
    let real = fs::canonicalize(world.repo()).unwrap();
    // The counts an older nk wrote: no `failed_there_before_work` key.
    world.write(
        ".alluka/engine/remote/counts-demo-1.json",
        &format!(r#"{{"repo":"{}","passed_there":3,"failed_there_and_here":2,"failed_there_passed_here":1,"ran_here_after_fault":4}}"#, real.display()),
    );
    let status = world.nk(&["remote", "status"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    for words in [
        "; never when it holds `$PWD/crates/demo-roads/out`; never when it holds `--ignored`",
        "checks: 3 passed there, 2 failed there and here, 1 failed there and passed here, 4 ran here after a fault, 0 failed there before the work (not run here)",
    ] {
        assert!(status.stdout.contains(words), "{words}: {}", status.stdout);
    }
    assert!(!status.stdout.contains("tester@example.com"));
}
