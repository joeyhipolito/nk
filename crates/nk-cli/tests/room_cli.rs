//! With the real `nk` binary in a throwaway world: `nk room run` and `nk room status`.
//!
//! The harness sets `NK_ROOM=off` for every command, so no test here waits for a room unless it says
//! `NK_ROOM=on` itself, and every test that does says `NK_ROOM_SIGNALS=fixed` too (a Mac that is always
//! calm), so that no test reads the memory pressure, the swap or the disk of the machine it runs on. The
//! waiting itself, with a stand-in for the Mac, is tested in `nk-room` and in `src/room.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Kept, NK, Ran, World, ran, wait_for_exit};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn room_args<'a>(command: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["room", "run", "--"];
    args.extend_from_slice(command);
    args
}

/// The room of this world: a folder of its own, a wait limit of 5 seconds (so that a rule that is broken fails in
/// seconds, not after the hour of the default), and the calm Mac. Returns the variables that say so.
fn room_of(world: &World) -> (PathBuf, Vec<(&'static str, String)>) {
    let room = world.path().join("room");
    fs::create_dir_all(&room).unwrap();
    fs::write(room.join("room.json"), r#"{"heavy_slots": 1, "wait_secs": 5}"#).unwrap();
    let vars = vec![("NK_ROOM", "on".to_string()), ("NK_ROOM_DIR", room.display().to_string()), ("NK_ROOM_SIGNALS", "fixed".to_string())];
    (room, vars)
}

fn as_pairs<'a>(vars: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    vars.iter().map(|(name, value)| (*name, value.as_str())).collect()
}

#[test]
fn room_cli_nk_room_run_exits_with_the_commands_own_exit_code() {
    let world = World::new();
    let ran = world.nk(&room_args(&["sh", "-c", "exit 7"]));
    assert_eq!(ran.code, 7, "{}", ran.stderr);
    let ran = world.nk(&room_args(&["true"]));
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

#[test]
fn room_cli_a_command_ended_by_a_signal_exits_128_plus_the_signal() {
    let world = World::new();
    let ran = world.nk(&room_args(&["sh", "-c", "kill -TERM $$"]));
    assert_eq!(ran.code, 128 + 15, "{}", ran.stderr);
    let ran = world.nk(&room_args(&["sh", "-c", "kill -KILL $$"]));
    assert_eq!(ran.code, 128 + 9, "{}", ran.stderr);
}

#[test]
fn room_cli_the_command_has_the_terminal_it_was_given_and_runs_as_a_holders_child() {
    let world = World::new();
    let ran = world.nk(&room_args(&["sh", "-c", "echo to-out; echo to-err >&2; echo \"held=$NK_ROOM_HELD\""]));
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("to-out") && ran.stdout.contains("held=1"), "stdout passes straight through: {:?}", ran.stdout);
    assert!(ran.stderr.contains("to-err"), "stderr passes straight through: {:?}", ran.stderr);
}

#[test]
fn room_cli_nk_room_run_with_no_double_dash_or_no_command_is_a_usage_error() {
    let world = World::new();
    for args in [vec!["room", "run", "true"], vec!["room", "run"], vec!["room", "run", "--name", "x", "--"], vec!["room"]] {
        let ran = world.nk(&args);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.stderr);
        assert!(ran.stderr.contains("nk room"), "{args:?}: {}", ran.stderr);
    }
}

#[test]
fn room_cli_nk_room_status_json_has_every_field_and_reads_the_stand_in_not_this_machine() {
    let world = World::new();
    let (_, vars) = room_of(&world);
    let ran = world.nk_env("claude-all", &as_pairs(&vars), &["room", "status", "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let json: Value = serde_json::from_str(&ran.stdout).unwrap();
    for key in ["room_dir", "enabled", "heavy_slots", "wait_secs", "min_free_disk_gb", "signal_wait_secs", "slots", "waiters", "memory_pressure", "swap_used_mb", "free_disk_gb"] {
        assert!(json.get(key).is_some(), "{key} is in {json}");
    }
    assert_eq!((json["heavy_slots"].as_u64(), json["wait_secs"].as_u64(), json["min_free_disk_gb"].as_u64()), (Some(1), Some(5), Some(40)), "the room.json of this world");
    assert_eq!(json["enabled"], true);
    assert_eq!(json["signal_wait_secs"].as_u64(), Some(120), "the default is printed");
    assert!(world.nk_env("claude-all", &as_pairs(&vars), &["room", "status"]).stdout.contains("hold a start back for 2m 0s at most"));
    // The numbers are the stand-in's, which no Mac has by chance: this machine's signals were not read.
    assert_eq!((json["memory_pressure"].as_str(), json["swap_used_mb"].as_u64(), json["free_disk_gb"].as_u64()), (Some("normal"), Some(0), Some(500)), "{json}");
    for key in ["slot", "free", "name", "pid", "folder", "since_ms", "held_secs"] {
        assert!(json["slots"][0].get(key).is_some(), "a slot has {key}: {json}");
    }
    let text = world.nk_env("claude-all", &as_pairs(&vars), &["room", "status"]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text.stdout.lines().count() <= 12 && text.stdout.contains("slot 0: free"), "{}", text.stdout);
    assert!(text.stdout.contains("do not delete them"), "the status says the room's files are the locks: {}", text.stdout);
}

#[test]
fn room_cli_a_room_json_with_an_unknown_key_is_refused_by_name_and_the_command_does_not_run() {
    let world = World::new();
    let room = world.path().join("room");
    fs::create_dir_all(&room).unwrap();
    fs::write(room.join("room.json"), r#"{"heavy_slot": 2}"#).unwrap();
    let marker = world.path().join("ran");
    let env = [("NK_ROOM", "on"), ("NK_ROOM_DIR", room.to_str().unwrap()), ("NK_ROOM_SIGNALS", "fixed")];
    let ran = world.nk_env("claude-all", &env, &room_args(&["touch", marker.to_str().unwrap()]));
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("`heavy_slot`"), "{}", ran.stderr);
    assert!(!marker.exists(), "the command did not run under settings nobody chose");
    let status = world.nk_env("claude-all", &env, &["room", "status"]);
    assert_eq!(status.code, 2, "the status refuses too: {}", status.stderr);
}

#[test]
fn room_cli_the_help_lists_the_room_commands() {
    let world = World::new();
    let ran = world.nk(&["--help"]);
    assert_eq!(ran.code, 0);
    assert!(ran.stdout.contains("nk room run [--name TEXT] [--wait-secs N] -- <command> [args...]") && ran.stdout.contains("nk room status [--json]"), "{}", ran.stdout);
}

#[test]
fn room_cli_a_room_that_cannot_be_used_runs_the_command_anyway_and_says_so_on_stderr() {
    let world = World::new();
    // The room's folder would be under a file, as a sandboxed worker's room is: nothing can be made there.
    let file = world.path().join("a-file");
    fs::write(&file, "x").unwrap();
    let room = file.join("room");
    let env = [("NK_ROOM", "on"), ("NK_ROOM_DIR", room.to_str().unwrap()), ("NK_ROOM_SIGNALS", "fixed")];
    let ran = world.nk_env("claude-all", &env, &room_args(&["sh", "-c", "echo ran; exit 3"]));
    assert_eq!(ran.code, 3, "the command ran and its exit code is the result: {}", ran.stderr);
    assert!(ran.stdout.contains("ran"), "{}", ran.stdout);
    assert!(ran.stderr.contains("running without it (the room could not be used"), "it says so: {}", ran.stderr);
}

#[test]
fn room_cli_an_nk_room_run_inside_an_nk_room_run_passes_straight_through_because_it_reads_the_variable_from_its_process() {
    let world = World::new();
    let (_, vars) = room_of(&world);
    // The outer one holds the room's only slot while the inner one runs. The inner one is started with `NK_ROOM_HELD=1` by the
    // outer one and must read it from its own process: it runs at once and says nothing. Read wrongly, it would wait for the slot
    // its own parent holds, for the 5 seconds of this room's limit, and say so.
    let began = Instant::now();
    let ran = world.nk_env("claude-all", &as_pairs(&vars), &["room", "run", "--", NK, "room", "run", "--", "sh", "-c", "echo inner-ran"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("inner-ran"), "{}", ran.stdout);
    assert!(ran.stderr.is_empty(), "nothing is said when nothing waits: {:?}", ran.stderr);
    assert!(began.elapsed() < Duration::from_secs(4), "it did not wait for the room: {:?}", began.elapsed());
}

/// Starts `nk room run -- sh -c <script>` in the room of this world and waits until the script has said `ready` (made the file).
fn running(world: &World, vars: &[(&'static str, String)], script: &str) -> Kept {
    let child = world
        .command("claude-all", &as_pairs(vars))
        .args(["room", "run", "--name", "the-job", "--", "sh", "-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let kept = Kept(child);
    let ready = world.path().join("ready");
    let began = Instant::now();
    while !ready.exists() {
        assert!(began.elapsed() < Duration::from_secs(20), "the command never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    kept
}

fn send(signal: &str, pid: u32) {
    assert!(Command::new("kill").args([signal, &pid.to_string()]).status().unwrap().success());
}

fn slot_is_held(world: &World, vars: &[(&'static str, String)]) -> bool {
    let status = world.nk_env("claude-all", &as_pairs(vars), &["room", "status", "--json"]);
    let json: Value = serde_json::from_str(&status.stdout).unwrap();
    json["slots"][0]["free"] == false
}

#[test]
fn room_cli_ctrl_c_and_quit_sent_to_nk_room_run_leave_the_command_running_and_the_slot_held_until_it_ends() {
    let world = World::new();
    let (_, vars) = room_of(&world);
    let done = world.path().join("done");
    let script = format!("echo up > {ready}; sleep 2; echo finished > {done}", ready = world.path().join("ready").display(), done = done.display());
    let mut nk = running(&world, &vars, &script);
    // Ctrl-C and quit go to `nk` alone (as they do to a process that is not the one the terminal is looking at).
    send("-INT", nk.id());
    send("-QUIT", nk.id());
    std::thread::sleep(Duration::from_millis(500));
    assert!(nk.try_wait().unwrap().is_none(), "nk is still there: it ignores Ctrl-C and quit while its command runs");
    assert!(!done.exists(), "the command is still running");
    assert!(slot_is_held(&world, &vars), "and the slot is still held, so nobody starts a second heavy job beside it");
    let status = wait_for_exit(&mut nk, Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "nk ends with the command's own exit code");
    assert!(done.exists(), "the command ran to its end");
    assert!(!slot_is_held(&world, &vars), "and the slot is given back when it ended");
}

#[test]
fn room_cli_terminate_and_hang_up_sent_to_nk_room_run_reach_the_command_and_the_slot_is_kept_until_it_has_ended() {
    for (signal, word) in [("-TERM", "TERM"), ("-HUP", "HUP")] {
        let world = World::new();
        let (_, vars) = room_of(&world);
        let got = world.path().join("got");
        // The command answers the signal after a moment (the way a build cleans up), then ends with exit code 5.
        let script = format!(
            "trap 'sleep 1; echo {word} > {got}; exit 5' {word}; echo up > {ready}; while :; do sleep 0.05; done",
            got = got.display(),
            ready = world.path().join("ready").display()
        );
        let mut nk = running(&world, &vars, &script);
        send(signal, nk.id());
        std::thread::sleep(Duration::from_millis(300));
        assert!(nk.try_wait().unwrap().is_none(), "{word}: nk waits for the command to end, it does not leave with the slot");
        assert!(slot_is_held(&world, &vars), "{word}: the slot is held while the command cleans up");
        let status = wait_for_exit(&mut nk, Duration::from_secs(20));
        assert_eq!(fs::read_to_string(&got).unwrap().trim(), word, "the command was sent {word}");
        assert_eq!(status.code(), Some(5), "{word}: the command's exit code");
    }
}

/// A fake `claude` that writes down the room's variables it was started with (the file `NK_TEST_ENVFILE`), then does the work.
const CLAUDE_ENV: &str = r##"#!/bin/sh
if [ "$1" = "--version" ]; then echo "2.1.322 (Claude Code)"; exit 0; fi
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
env | grep '^NK_ROOM' | sort > "$NK_TEST_ENVFILE"
echo "built by the fake" > built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
"##;

const ONE_PHASE: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";

fn fake(world: &World, name: &str, body: &str) -> PathBuf {
    let path = world.path().join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Runs a one-phase mission with the room on and the fake `claude` that writes down its room variables; returns the run and those
/// variables, one `NAME=value` per line.
fn run_and_see_the_workers_variables(world: &World, more: &[(&str, &str)]) -> (Ran, Vec<String>) {
    let (_, vars) = room_of(world);
    let claude = fake(world, "fake-claude", CLAUDE_ENV);
    let nika = fake(world, "fake-crew", "#!/bin/sh\necho '{}'\n");
    let seen = world.path().join("worker.env");
    let mission = world.write("missions/m.md", ONE_PHASE);
    let mut env = as_pairs(&vars);
    env.extend_from_slice(&[("NK_CLAUDE_BIN", claude.to_str().unwrap()), ("NK_CREW_BIN", nika.to_str().unwrap()), ("NK_TEST_ENVFILE", seen.to_str().unwrap())]);
    env.extend_from_slice(more);
    let ran = ran(world.command("claude-all", &env).args(["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--quiet"]));
    let lines = fs::read_to_string(&seen).unwrap_or_default().lines().map(str::to_string).collect();
    (ran, lines)
}

#[test]
fn room_cli_a_worker_is_given_the_rooms_folder_and_the_off_switch_and_the_holders_variable_only_when_the_engine_is_held() {
    let world = World::new();
    let (ran, seen) = run_and_see_the_workers_variables(&world, &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    // The worker is given the room's real path (links followed: `/var` is `/private/var` on a Mac), as it is granted it.
    let room = world.path().join("room").canonicalize().unwrap().display().to_string();
    assert!(seen.contains(&format!("NK_ROOM_DIR={room}")) && seen.contains(&"NK_ROOM=on".to_string()), "the worker queues in the room the person chose: {seen:?}");
    assert!(!seen.iter().any(|l| l.starts_with("NK_ROOM_HELD")), "an engine that is not held gives its worker no holder's variable: {seen:?}");
    assert!(!seen.iter().any(|l| l.starts_with("NK_ROOM_SIGNALS")), "and nothing else of the engine's NK_ names: {seen:?}");

    let world = World::new();
    let (ran, seen) = run_and_see_the_workers_variables(&world, &[("NK_ROOM_HELD", "1")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(seen.contains(&"NK_ROOM_HELD=1".to_string()), "an engine that is held gives its worker the holder's variable: {seen:?}");
}

#[test]
fn room_cli_nk_room_off_is_said_once_on_stderr_by_a_command_that_would_have_waited() {
    let world = World::new();
    let mission = world.write("missions/m.md", ONE_PHASE);
    let ran = world.nk_env("claude-all", &[("NK_ROOM", "off")], &["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--quiet"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stderr.matches("NK_ROOM=off").count(), 1, "said once: {}", ran.stderr);
    // With the room on, nothing says it is off.
    let world = World::new();
    let (_, vars) = room_of(&world);
    let mission = world.write("missions/m.md", ONE_PHASE);
    let ran = world.nk_env("claude-all", &as_pairs(&vars), &["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--quiet"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(!ran.stderr.contains("NK_ROOM=off"), "{}", ran.stderr);
}

#[test]
fn room_cli_an_off_room_takes_no_slot_and_makes_no_file_and_says_so_once() {
    let world = World::new();
    let ran = world.nk_env("claude-all", &[("NK_ROOM", "off")], &room_args(&["true"]));
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stderr.matches("NK_ROOM=off").count(), 1, "{}", ran.stderr);
    assert!(!Path::new(&world.path().join("room").join("slots")).exists(), "an off room makes no slot file");
    assert!(!Path::new(&world.path().join("room").join("tickets")).exists(), "and no ticket");
}

/// A ledger line the way `nk-room` writes it.
fn ledger_line(name: &str, slot: u32, waited_ms: u64, start_ms: u64, end_ms: u64) -> String {
    format!(r#"{{"name":"{name}","slot":{slot},"how":"granted","waited_ms":{waited_ms},"start_ms":{start_ms},"end_ms":{end_ms},"pid":1}}"#)
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

#[test]
fn room_usage_reports_busy_share() {
    let world = World::new();
    let (room, vars) = room_of(&world);
    let now = now_epoch_ms();
    let min = 60_000;
    // On one slot: lane-a holds from 50 to 40 minutes ago and from 45 to 30 minutes ago (they overlap, so the slot was busy for 20
    // minutes); lane-b: 10 to 5 minutes ago, after waiting 6 minutes. Busy 25 minutes of 60.
    let ledger = [
        ledger_line("lane-a: one", 0, 1000, now - 50 * min, now - 40 * min),
        ledger_line("lane-a: two", 0, 2000, now - 45 * min, now - 30 * min),
        ledger_line("lane-b", 0, 6 * min, now - 10 * min, now - 5 * min),
    ]
    .join("\n");
    fs::write(room.join("ledger.jsonl"), format!("{ledger}\n")).unwrap();
    let ran = world.nk_env("claude-all", &as_pairs(&vars), &["room", "usage", "--hours", "1", "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let json: Value = serde_json::from_str(&ran.stdout).unwrap();
    // 25 of 60 minutes is 41.666...%, one decimal: 41.7.
    assert_eq!(json["busy_pct"].as_f64(), Some(41.7), "{json}");
    assert_eq!((json["window_secs"].as_u64(), json["heavy_slots"].as_u64(), json["holds"].as_u64()), (Some(3600), Some(1), Some(3)));
    assert_eq!((json["long_waits"].as_u64(), json["without_room"].as_u64(), json["skipped"].as_u64()), (Some(1), Some(0), Some(0)));
    assert_eq!(json["waited_secs"].as_u64(), Some(363), "1 s + 2 s + 6 min");
    // lane-a held 10 + 15 minutes, lane-b 5.
    let top = &json["holders"][0];
    assert_eq!((top["name"].as_str(), top["holds"].as_u64(), top["held_secs"].as_u64(), top["waited_secs"].as_u64()), (Some("lane-a"), Some(2), Some(1500), Some(3)), "{json}");
    assert_eq!(json["holders"][1]["name"], "lane-b");
    let text = world.nk_env("claude-all", &as_pairs(&vars), &["room", "usage", "--hours", "1"]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text.stdout.contains("busy: 41.7%") && text.stdout.contains("lane-a"), "{}", text.stdout);
}

#[test]
fn room_usage_without_ledger_says_none() {
    let world = World::new();
    let (_, vars) = room_of(&world);
    let ran = world.nk_env("claude-all", &as_pairs(&vars), &["room", "usage"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("no holds are recorded yet"), "{}", ran.stdout);
}

#[test]
fn room_usage_skips_bad_lines() {
    let world = World::new();
    let (room, vars) = room_of(&world);
    let now = now_epoch_ms();
    fs::write(room.join("ledger.jsonl"), format!("this is not json\n{}\n", ledger_line("lane-a", 0, 0, now - 120_000, now - 60_000))).unwrap();
    let ran = world.nk_env("claude-all", &as_pairs(&vars), &["room", "usage", "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let json: Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!((json["skipped"].as_u64(), json["holds"].as_u64()), (Some(1), Some(1)), "{json}");
    let text = world.nk_env("claude-all", &as_pairs(&vars), &["room", "usage"]);
    assert!(text.stdout.contains("skipped 1 unreadable lines"), "{}", text.stdout);
}
