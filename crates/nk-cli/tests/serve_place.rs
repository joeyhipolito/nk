//! Round 6, item 1, round 7, item 6, and round 8, item 3: a run that `nk serve` carries on after a
//! restart tells Nanika its place whole and says where the agent works.
//!
//! The loop runs for real (the real `nk-serve` loop, the real planner, a real engine, a fake `claude`
//! that hangs until told to finish, and a fake `nika` that records every call). It is stopped while
//! the run's worker hangs; the run's log then holds the workspace and the place. A second start
//! picks the run up. The link of the second process has not seen one event of the run, so what it
//! sends about the place, and about where the agent works, has to come from what the log already
//! holds. What was sent before the restart is checked as well as what was sent after: one place
//! before, one after, the same content (Nanika's contract says of a run's place that a later call
//! replaces the earlier one, so the repeat is harmless).
//!
//! Round 8: the FIRST `working` state the second process says (the loop's own "carrying on with
//! <run>", before any message of the run) already carries the folder, the repository and the branch.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Kept, World, fakes, interrupt, wait_for_exit};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;

impl World {
    fn nika_dir(&self) -> PathBuf {
        self.path().join("crew-fake")
    }

    /// The fake Nanika: its members and channels, and one task made by joan in #runs.
    fn nika_with_a_task(&self) {
        fs::create_dir_all(self.nika_dir()).unwrap();
        self.write("crew-fake/members.json", MEMBERS);
        self.write("crew-fake/channels.json", r##"[{"channel":{"id":"chan_1","name":"runs"},"unread":0}]"##);
        let task = serde_json::json!([{
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Create the file", "request": "Create built.txt",
            "state": "created", "created_at": 1, "updated_at": 1, "result": null
        }]);
        self.write("crew-fake/tasks.json", &task.to_string());
        self.write("crew-fake/answers", "run\n");
    }

    fn settings(&self) -> PathBuf {
        let json = format!(
            r##"{{ "agent": "nk", "crew_program": "{}", "server": "http://crew.test", "token": "tok-agent",
                   "allow": ["joan"], "channels": {{"#runs": "{}"}}, "deliver": "never", "poll_seconds": 1,
                   "state_file": "{}" }}"##,
            fakes().path("crew-serve").display(),
            self.repo().display(),
            self.path().join("serve-state.json").display()
        );
        self.write("serve.json", &json)
    }

    /// Every whole call the fake `nika` recorded, as its arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        let raw = fs::read_to_string(self.nika_dir().join("calls.log")).unwrap_or_default();
        common::whole_records(&raw)
            .map(|record| {
                let mut parts: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                parts.pop();
                parts
            })
            .collect()
    }

    fn run_log(&self) -> String {
        let ids = self.run_ids();
        ids.first().and_then(|id| fs::read_to_string(self.runs().join(id).join("events.jsonl")).ok()).unwrap_or_default()
    }
}

/// A fake `claude` that plans, and does the work only once `<world>/go` exists: until then the
/// worker hangs, as a long attempt would.
fn hanging_claude(world: &World) -> PathBuf {
    let script = format!(
        r##"#!/bin/sh
printf '%s\n' '{{"type":"system","subtype":"init","claude_code_version":"2.1.322"}}'
prompt=$(cat)
case "$prompt" in
  *"PHASE: build | OBJECTIVE:"*)
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"Here is the plan.\n```\nPHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n```","total_cost_usd":0.03,"usage":{{"input_tokens":2,"output_tokens":3}}}}'
    ;;
  *)
    if [ -f "{go}" ]; then
      echo "built by the fake" > built.txt
      printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{{"input_tokens":5,"output_tokens":6}}}}'
    else
      sleep 120
    fi
    ;;
esac
"##,
        go = world.path().join("go").display()
    );
    let path = world.write("claude-hanging", &script);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn serve(world: &World, claude: &Path, config: &Path, stderr_file: &Path) -> Kept {
    Kept(
        world
            .command("claude-all", &[])
            .env("NK_CLAUDE_BIN", claude)
            .args(["serve", "--config", config.to_str().unwrap()])
            .stderr(fs::File::create(stderr_file).unwrap())
            .spawn()
            .unwrap(),
    )
}

/// Stops a `nk serve` the way a service manager does (SIGTERM), so it leaves its run resumable.
fn terminate(child: &Kept) {
    assert!(Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
}

fn wait_until(what: &str, stderr_file: &Path, limit: Duration, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < limit, "{what}; stderr:\n{}", fs::read_to_string(stderr_file).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn closed_and_idle(calls: &[Vec<String>]) -> bool {
    let closes = |c: &Vec<String>| c.first().is_some_and(|v| v == "task") && c.iter().any(|a| a == "done" || a == "error" || a == "cancelled");
    calls.iter().position(closes).is_some_and(|i| calls[i..].iter().any(|c| c.first().is_some_and(|v| v == "state") && c.iter().any(|a| a == "idle")))
}

fn place_calls(calls: &[Vec<String>]) -> Vec<String> {
    calls.iter().filter(|c| c.first().is_some_and(|v| v == "run") && c.get(1).is_some_and(|v| v == "place")).map(|c| c.join(" ")).collect()
}

fn note_of(call: &[String]) -> String {
    call.iter().position(|a| a == "--note").and_then(|at| call.get(at + 1)).cloned().unwrap_or_default()
}

/// The first `state working` call at all: after a restart this is the loop's own line "carrying on
/// with <run>" (round 8, item 3).
fn first_working_state(calls: &[Vec<String>]) -> Option<Vec<String>> {
    calls.iter().find(|c| c.first().is_some_and(|v| v == "state") && c.get(1).is_some_and(|v| v == "working")).cloned()
}

/// The first `state working` call the run's own link made: the loop's one line "carrying on with
/// <run>" is its own and comes before the run's messages, so it is not the one.
fn first_working_state_of_the_run(calls: &[Vec<String>]) -> Option<Vec<String>> {
    calls.iter().find(|c| c.first().is_some_and(|v| v == "state") && c.get(1).is_some_and(|v| v == "working") && !note_of(c).starts_with("carrying on with")).cloned()
}

/// The value after `flag` in a call, which must be there and not empty.
fn flag_value(call: &[String], flag: &str) -> String {
    let at = call.iter().position(|a| a == flag).unwrap_or_else(|| panic!("{flag} is not in {call:?}"));
    let value = call.get(at + 1).cloned().unwrap_or_default();
    assert!(!value.is_empty(), "{flag} has a value: {call:?}");
    value
}

#[test]
fn a_run_that_serve_carries_on_after_a_restart_tells_nika_its_place_once_and_with_the_base_commit_from_the_log() {
    let world = World::new();
    world.nika_with_a_task();
    let claude = hanging_claude(&world);
    let config = world.settings();
    let first_stderr = world.path().join("first-stderr.txt");

    // First start: the run gets its workspace and its place in the log, the first process tells
    // Nanika the place, then the loop is stopped while the worker hangs.
    let mut first = serve(&world, &claude, &config, &first_stderr);
    wait_until("the worker never started", &first_stderr, Duration::from_secs(90), || world.run_log().contains("\"type\":\"attempt_started\""));
    wait_until("the first process never told Nanika the place", &first_stderr, Duration::from_secs(90), || !place_calls(&world.calls()).is_empty());
    terminate(&first);
    wait_for_exit(&mut first, Duration::from_secs(30));
    let log = world.run_log();
    assert!(log.contains("\"type\":\"place_recorded\"") && log.contains("\"type\":\"workspace_ready\""), "{log}");
    let base_commit = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["type"] == "workspace_ready")
        .and_then(|event| event["base_commit"].as_str().map(str::to_string))
        .expect("the workspace's base commit is in the log");
    let before_calls = world.calls();
    let before = before_calls.len();
    let placed_before = place_calls(&before_calls);
    assert_eq!(placed_before.len(), 1, "before the restart the place was sent once: {placed_before:?}");

    // Second start: a new process whose link has seen none of the run's events. The task is
    // `working` in Nanika, as the first start left it, and the worker can now finish.
    world.write("go", "");
    world.write("crew-fake/tasks.json", &fs::read_to_string(world.nika_dir().join("tasks.json")).unwrap().replace("\"state\":\"created\"", "\"state\":\"working\""));
    let second_stderr = world.path().join("second-stderr.txt");
    let mut second = serve(&world, &claude, &config, &second_stderr);
    wait_until("the task was never closed after the restart", &second_stderr, Duration::from_secs(90), || closed_and_idle(&world.calls()));
    interrupt(&second);
    wait_for_exit(&mut second, Duration::from_secs(30));

    let after = world.calls().split_off(before);
    let placed = place_calls(&after);
    assert_eq!(placed.len(), 1, "after the restart the place is sent once: {placed:?}\nstderr:\n{}", fs::read_to_string(&second_stderr).unwrap_or_default());
    assert!(placed[0].contains(&format!("--base-commit {base_commit}")), "with the base commit the log holds ({base_commit}): {}", placed[0]);
    assert!(placed[0].contains("--base-ref ") && placed[0].contains("--target "), "and the rest of the place: {}", placed[0]);
    assert_eq!(placed, placed_before, "one place before, one after, the same content (a later call replaces the earlier one)");

    // Round 7, item 6: the first `working` the run's own link says after the restart carries the
    // folder, the repository and the branch of the run, which only the log could tell it.
    let working = first_working_state_of_the_run(&after).unwrap_or_else(|| panic!("no working state of the run after the restart: {after:#?}"));
    for flag in ["--folder", "--repo", "--branch"] {
        flag_value(&working, flag);
    }
    let folder = flag_value(&working, "--folder");
    assert!(log.contains(&folder), "the folder is the run's workspace from the log ({folder}): {log}");

    // Round 8, item 3: the loop's own first `working` state after the restart ("carrying on with
    // <run>") is the very first one Nanika sees from this process, so it must carry the place too:
    // the folder, the repository and the branch the first process wrote down in the state file.
    let first_state = first_working_state(&after).unwrap_or_else(|| panic!("no working state at all after the restart: {after:#?}"));
    assert!(note_of(&first_state).starts_with("carrying on with"), "the first working state after the restart is the loop's own: {first_state:?}");
    for flag in ["--folder", "--repo", "--branch"] {
        flag_value(&first_state, flag);
    }
    assert_eq!(flag_value(&first_state, "--folder"), folder, "the same folder as the run's own state says: {first_state:?}");
}
