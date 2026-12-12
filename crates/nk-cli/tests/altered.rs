//! Round 8, item 4: a run whose stored mission was changed by the cleaner is not carried on.
//!
//! The run log cleans every text where it writes it, mission included. When a value of an
//! environment variable that is hidden (here `DEPLOY_TOKEN`) is part of the mission, the log holds
//! `[redacted]` where the person wrote the value. The run's first line then says so
//! (`"mission_altered":true`), and `nk resume` refuses in plain words instead of running a mission
//! the person did not write. A mission the cleaner did not touch resumes exactly as before.
//!
//! The real `nk` binary, a real repository in a temporary folder, a fake `claude` that hangs until
//! `<world>/go` exists, so a run can be killed in the middle and resumed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Kept, World, ran};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SECRET: &str = "s3cr3t-deploy-value-1234";

fn hanging_claude(world: &World) -> PathBuf {
    let script = format!(
        r##"#!/bin/sh
printf '%s\n' '{{"type":"system","subtype":"init","claude_code_version":"2.1.322"}}'
cat > /dev/null
if [ -f "{go}" ]; then
  echo "built by the fake" > built.txt
  printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{{"input_tokens":5,"output_tokens":6}}}}'
else
  sleep 120
fi
"##,
        go = world.path().join("go").display()
    );
    let path = world.write("claude-hanging-altered", &script);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Starts `nk run` on `mission` with `DEPLOY_TOKEN` set, waits for its first attempt, kills it, and
/// returns the path of the run's log.
fn killed_run(world: &World, claude: &std::path::Path, mission: &str) -> PathBuf {
    let file = world.write("missions/m.txt", mission);
    let mut child = Kept(
        world
            .command("claude-all", &[])
            .env("NK_CLAUDE_BIN", claude)
            .env("DEPLOY_TOKEN", SECRET)
            .args(["run", file.to_str().unwrap(), "--repo", world.repo().to_str().unwrap()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    let log = loop {
        if let Some(id) = world.run_ids().first() {
            let log = world.runs().join(id).join("events.jsonl");
            if fs::read_to_string(&log).is_ok_and(|text| text.contains("\"type\":\"attempt_started\"")) {
                break log;
            }
        }
        assert!(started.elapsed() < Duration::from_secs(30), "the attempt never started");
        std::thread::sleep(Duration::from_millis(50));
    };
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    log
}

fn resume(world: &World, claude: &std::path::Path) -> common::Ran {
    ran(world.command("claude-all", &[]).env("NK_CLAUDE_BIN", claude).env("DEPLOY_TOKEN", SECRET).args(["resume", "run_"]))
}

#[test]
fn a_mission_with_a_hidden_value_in_it_is_marked_in_the_first_line_and_a_resume_refuses_in_plain_words() {
    let world = World::new();
    let claude = hanging_claude(&world);
    let mission = format!("PHASE: build | OBJECTIVE: Create built.txt and tell {SECRET} nothing | CHECK: test -f built.txt\n");
    let log = killed_run(&world, &claude, &mission);

    let text = fs::read_to_string(&log).unwrap();
    assert!(!text.contains(SECRET), "the hidden value is not in the log: {text}");
    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["type"], "run_started");
    assert_eq!(first["mission_altered"], true, "the first line says the stored mission is not the exact one: {first}");

    world.write("go", "");
    let before = fs::read_to_string(&log).unwrap();
    let refused = resume(&world, &claude);
    assert_ne!(refused.code, 0, "a resume of an altered mission is refused: {}\n{}", refused.stdout, refused.stderr);
    assert!(refused.stderr.contains("does not hold the exact mission") && refused.stderr.contains("start the run again"), "{}", refused.stderr);
    assert!(!refused.stderr.contains(SECRET) && !refused.stdout.contains(SECRET));
    assert_eq!(fs::read_to_string(&log).unwrap(), before, "a refused resume writes nothing to the log");
}

#[test]
fn a_mission_the_cleaner_did_not_touch_has_no_mark_and_resumes_as_before() {
    let world = World::new();
    let claude = hanging_claude(&world);
    let log = killed_run(&world, &claude, "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n");

    let text = fs::read_to_string(&log).unwrap();
    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert!(first.get("mission_altered").is_none(), "an untouched mission leaves the first line as it was: {first}");

    world.write("go", "");
    let resumed = resume(&world, &claude);
    assert_eq!(resumed.code, 0, "{}\n{}", resumed.stdout, resumed.stderr);
    assert!(resumed.stderr.contains("run finished: accepted"), "{}", resumed.stderr);
}
