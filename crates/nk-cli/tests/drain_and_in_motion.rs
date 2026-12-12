//! With the real `nk` binary in a throwaway world: `nk serve drain` and `nk runs --in-motion`.
//!
//! The loop runs for real against a fake `nika` (as in `serve.rs`); nothing reaches a real Nanika server or agent.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Kept, World, fakes, wait_for_exit};
use nk_core::{EventKind, EventSink, MissionSpec, RunId};
use nk_log::RunLog;
use std::fs;
use std::path::PathBuf;

use std::time::{Duration, Instant};

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;

/// A world with a fake Nanika that has no tasks, and a settings file for a loop that serves it.
fn quiet_world() -> (World, PathBuf) {
    let world = World::new();
    fs::create_dir_all(world.path().join("crew-fake")).unwrap();
    world.write("crew-fake/members.json", MEMBERS);
    world.write("crew-fake/channels.json", r##"[{"channel":{"id":"chan_1","name":"runs"},"unread":0}]"##);
    world.write("crew-fake/tasks.json", "[]");
    let json = format!(
        r##"{{ "agent": "nk", "crew_program": "{}", "server": "http://crew.test", "token": "tok-agent",
               "allow": ["joan"], "channels": {{"#runs": "{}"}}, "deliver": "never", "poll_seconds": 1,
               "state_file": "{}" }}"##,
        fakes().path("crew-serve").display(),
        world.repo().display(),
        world.path().join("serve-state.json").display()
    );
    let config = world.write("serve.json", &json);
    (world, config)
}

fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn drain_and_in_motion_nk_serve_drain_with_nothing_in_motion_ends_the_loop_with_0_after_printing_drained() {
    let (world, config) = quiet_world();
    let stderr_file = world.path().join("serve-stderr.txt");
    let mut child = Kept(
        world.command("claude-all", &[]).args(["serve", "--config", config.to_str().unwrap()]).stderr(fs::File::create(&stderr_file).unwrap()).spawn().unwrap(),
    );
    wait_until("the loop never began to serve", Duration::from_secs(60), || fs::read_to_string(&stderr_file).unwrap_or_default().contains("serving tasks for @nk"));

    let drain = world.nk(&["serve", "drain", "--config", config.to_str().unwrap()]);
    assert_eq!(drain.code, 0, "{}", drain.stderr);
    assert!(drain.stdout.contains("asked to drain: nothing in motion"), "it says what the loop waits for: {}", drain.stdout);

    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    let log = fs::read_to_string(&stderr_file).unwrap_or_default();
    assert_eq!(status.code(), Some(0), "a drained loop exits 0; stderr:\n{log}");
    assert!(log.lines().any(|line| line == "drained"), "it prints `drained` on stderr:\n{log}");
    assert!(!log.contains("stopping;"), "it was not stopped, it was drained:\n{log}");
    let drain_file = fs::read_dir(world.path()).unwrap().filter_map(Result::ok).any(|entry| entry.file_name().to_string_lossy().ends_with(".drain"));
    assert!(!drain_file, "the loop removed the request when it left");
}

#[test]
fn drain_and_in_motion_nk_serve_drain_with_no_loop_serving_the_state_is_exit_3_and_writes_nothing() {
    let (world, config) = quiet_world();
    let ran = world.nk(&["serve", "drain", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 3, "{}", ran.stderr);
    assert!(ran.stderr.contains("no loop serves"), "{}", ran.stderr);
    let state = world.path().join("some-other-state.json");
    let ran = world.nk(&["serve", "drain", "--state", state.to_str().unwrap()]);
    assert_eq!(ran.code, 3, "--state names the state file, and no settings are needed: {}", ran.stderr);
    let wrote = fs::read_dir(world.path()).unwrap().filter_map(Result::ok).any(|entry| entry.file_name().to_string_lossy().ends_with(".drain"));
    assert!(!wrote, "nothing was written for a loop that does not exist");
    // --state belongs to drain.
    let ran = world.nk(&["serve", "--state", state.to_str().unwrap()]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
}

#[test]
fn drain_and_in_motion_nk_runs_in_motion_lists_a_run_whose_process_is_alive_and_not_one_whose_process_died() {
    let world = World::new();
    let start = |id: &str, title: &str| {
        let log = RunLog::create(world.runs(), &RunId::from(id)).unwrap();
        let spec = MissionSpec { title: title.into(), repo: Some(world.repo()), base: None, allow_unchecked: false, phases: vec![] };
        log.emit(None, None, EventKind::RunStarted { title: title.into(), repo: Some(world.repo()), phases: vec![], spec, effort_recorded: false }).unwrap();
        log
    };
    let alive = start("run_0001-alive", "Alive");
    drop(start("run_0002-died", "Died"));

    let ran = world.nk(&["runs", "--in-motion", "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let rows: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["run"], "run_0001-alive");
    assert_eq!(rows[0]["process"], std::process::id(), "the process that holds the log is this test");
    assert_eq!(rows[0]["repository"], world.repo().display().to_string());

    let table = world.nk(&["runs", "--in-motion"]);
    assert!(table.stdout.contains("run_0001-alive") && !table.stdout.contains("run_0002-died"), "{}", table.stdout);
    drop(alive);
    let after = world.nk(&["runs", "--in-motion"]);
    assert_eq!(after.stdout.trim(), "no runs in motion", "once its holder is gone the run is not in motion");
}
