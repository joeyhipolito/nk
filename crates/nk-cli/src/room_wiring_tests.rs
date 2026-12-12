//! Through the real wiring: a mission's checks wait for the room, and a wait that was long
//! enough to matter is a note on the phase in the run's log. The room is in a folder of the test's
//! own and the Mac's signals are stood in for; the agent is a fake script and nothing real is started.

use crate::args::AskMode;
use crate::places::Places;
use crate::sandbox::SandboxSettings;
use crate::wiring::{Extras, RoomUse, WireOptions, wire_with};
use nk_core::{CancelToken, CheckSpec, MissionSpec, PhaseId, PhaseKind, PhaseSpec, RunOutcome, Runtime};
use nk_engine::Baseline;
use nk_room::{GIB, Pressure, Room, Signals};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

const CLAUDE: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
echo "built" >> built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
"##;

/// A Mac that is fine.
#[derive(Debug)]
struct Calm;

impl Signals for Calm {
    fn memory_pressure(&self) -> Option<Pressure> {
        Some(Pressure::Normal)
    }
    fn swap_used_bytes(&self) -> Option<u64> {
        Some(0)
    }
    fn free_disk_bytes(&self) -> Option<u64> {
        Some(500 * GIB)
    }
}

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git").current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

struct Scene {
    dir: tempfile::TempDir,
    places: Places,
}

impl Scene {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for sub in ["runs", "worktrees", "personas", "repo", "room"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        git(&root.join("repo"), &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("repo/README.md"), "hello\n").unwrap();
        git(&root.join("repo"), &["add", "-A"]);
        git(&root.join("repo"), &["commit", "-q", "-m", "first"]);
        let claude = root.join("claude");
        std::fs::write(&claude, CLAUDE).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let places = Places {
            runs_dir: root.join("runs"),
            worktrees_dir: root.join("worktrees"),
            personas_dir: root.join("personas"),
            skills_dirs: vec![],
            prices_file: None,
            claude_bin: claude,
            codex_bin: root.join("no-codex-here"),
            nika_bin: root.join("no-crew-here"),
            git_bin: PathBuf::from("git"),
            gh_bin: PathBuf::from("gh"),
        };
        Self { dir, places }
    }

    fn room(&self) -> Room {
        Room::at(self.dir.path().join("room")).with_signals(Arc::new(Calm)).with_poll(Duration::from_millis(10))
    }

    fn spec(&self) -> MissionSpec {
        let phase = PhaseSpec {
            id: PhaseId::from("one"),
            kind: PhaseKind::Work,
            objective: "do one".into(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![CheckSpec { name: "built".into(), argv: vec!["test".into(), "-f".into(), "built.txt".into()], timeout_secs: 30 }],
            max_attempts: Some(1),
            timeout_secs: Some(60),
        };
        MissionSpec { title: "one phase".into(), repo: Some(self.dir.path().join("repo")), base: Some("main".into()), allow_unchecked: false, phases: vec![phase] }
    }

    /// Runs the mission with the checks' room as given, and returns its log as JSON values.
    fn run(&self, room: RoomUse) -> Vec<Value> {
        let sandbox = SandboxSettings { on: false, baseline: Baseline::Off, ..SandboxSettings::default() };
        let options = WireOptions { runtime: Some(Runtime::Claude), ask: AskMode::None, nika_channel: None, budget_cents: None, sandbox, quiet: true, verbose: false };
        let extras = Extras { no_upload: true, room, ..Extras::default() };
        let wired = wire_with(&self.places, &options, extras).unwrap();
        let summary = wired.runner.run(&self.spec(), &CancelToken::new()).unwrap();
        assert_eq!(summary.outcome, RunOutcome::Accepted);
        std::fs::read_to_string(&summary.log_path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

/// What a log says without its times and ids: each event's type, phase and attempt.
fn shape(log: &[Value]) -> Vec<(String, Option<String>, Option<u64>)> {
    log.iter().map(|e| (e["type"].as_str().unwrap().to_string(), e["phase"].as_str().map(str::to_string), e["attempt"].as_u64())).collect()
}

fn room_notes(log: &[Value]) -> Vec<&Value> {
    log.iter().filter(|e| e["type"] == "note" && e["message"].as_str().is_some_and(|m| m.contains("for room on this Mac"))).collect()
}

#[test]
fn room_cli_with_room_free_a_missions_log_is_line_for_line_what_it_was() {
    let scene = Scene::new();
    let without = scene.run(RoomUse::Off);
    let with = scene.run(RoomUse::Given(scene.room()));
    assert_eq!(shape(&with), shape(&without), "no note and no other line is added when the room is free");
    assert!(room_notes(&with).is_empty());
}

#[test]
fn room_cli_a_long_wait_for_room_is_a_note_on_the_phase_before_its_check_command_starts() {
    let scene = Scene::new();
    let room = scene.room().with_note_after(Duration::from_millis(200));
    let holder = room.acquire("lane-a", &CancelToken::new()).unwrap();
    // The agent works first (the room is only for checks). The holder keeps the room until the check has joined the
    // line, and a little longer, so the check certainly waits longer than the 200 ms the room counts as long.
    let watcher = room.clone();
    let release = std::thread::spawn(move || {
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while watcher.status().unwrap().waiters.is_empty() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(500));
        drop(holder);
    });
    let log = scene.run(RoomUse::Given(room));
    release.join().unwrap();
    let notes = room_notes(&log);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0]["phase"], "one");
    assert!(notes[0]["message"].as_str().unwrap().contains("(held by lane-a)"), "{}", notes[0]["message"]);
    // The agent's own program is written as `process_started` too; the check's command is the first one after `check_started`.
    let at = |kind: &str| log.iter().position(|e| e["type"] == kind).unwrap();
    let command_started = log.iter().skip(at("check_started")).position(|e| e["type"] == "process_started").unwrap() + at("check_started");
    let note = log.iter().position(|e| e["type"] == "note" && e["message"].as_str().is_some_and(|m| m.contains("for room"))).unwrap();
    assert!(at("check_started") < note && note < command_started && command_started < at("check_finished"), "{:?}", shape(&log));
}

#[test]
fn room_cli_a_room_that_cannot_be_used_leaves_a_warning_note_and_the_mission_still_passes() {
    let scene = Scene::new();
    // The room's folder is under a file: nothing can be made there, as in a sandboxed worker.
    let file = scene.dir.path().join("a-file");
    std::fs::write(&file, "x").unwrap();
    let room = Room::at(file.join("room")).with_signals(Arc::new(Calm));
    let log = scene.run(RoomUse::Given(room));
    let notes = room_notes(&log);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0]["level"], "warn");
    let message = notes[0]["message"].as_str().unwrap();
    assert!(message.contains("the room could not be used") && message.contains("then ran without it"), "{message}");
}

#[test]
fn room_cli_a_worker_is_given_the_rooms_variables_and_the_holders_one_only_when_the_engine_is_held() {
    use crate::wiring::room_variables;
    use nk_room::RoomEnv;
    use std::ffi::OsString;
    let parent = || {
        ["NK_ROOM_DIR", "NK_ROOM", "NK_ROOM_HELD", "NK_ROOM_SIGNALS", "NK_OTHER", "PATH"].map(|name| (OsString::from(name), OsString::from("v"))).to_vec()
    };
    let names = |given: Vec<(OsString, OsString)>| -> Vec<String> { given.into_iter().map(|(name, _)| name.to_string_lossy().into_owned()).collect() };

    let plain = Room::at("/r");
    assert_eq!(room_variables(&plain), ["NK_ROOM_DIR", "NK_ROOM"]);
    let kept = names(nk_worker::inherited_env(parent(), Some(Runtime::Claude), &room_variables(&plain)));
    assert_eq!(kept, ["NK_ROOM_DIR", "NK_ROOM", "PATH"], "the room's folder and switch pass the worker's rule, and nothing else of the NK_ names");

    let held = Room::at("/r").with_env(RoomEnv { held: true, off: false });
    let kept = names(nk_worker::inherited_env(parent(), Some(Runtime::Claude), &room_variables(&held)));
    assert_eq!(kept, ["NK_ROOM_DIR", "NK_ROOM", "NK_ROOM_HELD", "PATH"], "a held engine's worker is a holder's child too");
}

#[test]
fn room_cli_nk_serve_ignores_an_inherited_nk_room_held_and_keeps_the_off_switch_and_the_folder() {
    use crate::wiring::not_held;
    let inherited = |held: &str, off: &str| {
        Room::from_vars(&|name| match name {
            "NK_ROOM_HELD" => Some(held.to_string()),
            "NK_ROOM" => Some(off.to_string()),
            "NK_ROOM_DIR" => Some("/the-room".to_string()),
            _ => None,
        })
    };
    let room = inherited("1", "on");
    assert!(room.is_held(), "inherited from a held context");
    let served = not_held(room);
    assert!(!served.is_held(), "a loop that was started from a held context still takes room for every check");
    assert_eq!(served.dir().unwrap(), Path::new("/the-room"));
    let off = not_held(inherited("1", "off"));
    assert!(off.is_off() && !off.is_held(), "the off switch is the person's own and stays");
}

#[test]
fn drain_and_in_motion_the_worker_config_grants_an_absolute_real_room_makes_its_slots_and_tickets_and_refuses_what_is_not_a_room() {
    use crate::wiring::{absolute_room_dir, worker_config_with};
    let scene = Scene::new();
    let room_dir = scene.dir.path().join("room");
    let config = worker_config_with(&scene.places, &Room::at(&room_dir)).unwrap();
    let real = room_dir.canonicalize().unwrap();
    assert_eq!(config.room_dir.as_deref(), Some(real.as_path()), "the worker is given the real, absolute room folder");
    assert!(real.join("slots").is_dir() && real.join("tickets").is_dir(), "the two folders its `nk room run` writes are made for it");
    assert_eq!(config.granted_room(), Some(real.clone()));

    // A relative folder is not left for the worker to read against its own workspace; one that is not there is no grant.
    assert_eq!(absolute_room_dir(&Room::at("no-such-relative-room-folder-for-drain_and_in_motion")), None, "a relative folder that is not there is dropped");
    // The engine's own folder (what `NK_ROOM_DIR=~/.alluka/engine` would name) is no room, and nothing is made in it.
    let engine = scene.dir.path().join("engine");
    std::fs::create_dir_all(engine.join("runs")).unwrap();
    let config = worker_config_with(&scene.places, &Room::at(&engine)).unwrap();
    assert_eq!(config.granted_room(), None, "a folder with runs in it is not granted");
    assert!(!engine.join("slots").exists() && !engine.join("tickets").exists(), "and no slots or tickets are made in it");
}
