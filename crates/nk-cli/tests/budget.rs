//! End-to-end tests for `--budget` and `NK_BUDGET`. Like `cli.rs` these run the built `nk`
//! against a throwaway git repo with a fake `claude`; the harness here is a small copy of
//! that one, kept separate so this file stays about one thing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const NK: &str = env!("CARGO_BIN_EXE_nk");

/// A fake `claude` whose every attempt costs one cent and creates `built.txt`.
const CLAUDE_ONE_CENT: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
echo "built by the fake" > built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
"##;

fn fake_claude() -> &'static Path {
    static FAKE: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    &FAKE
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("claude-one-cent");
            fs::write(&path, CLAUDE_ONE_CENT).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            (dir, path)
        })
        .1
}

struct World {
    dir: tempfile::TempDir,
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

impl World {
    fn new() -> World {
        let world = World { dir: tempfile::tempdir().unwrap() };
        for sub in ["runs", "worktrees", "personas", "missions", "repo", "room"] {
            fs::create_dir_all(world.dir.path().join(sub)).unwrap();
        }
        // The world's own room: plenty of slots and a calm Mac, so that no check waits and no test reads the memory pressure of the
        // machine it runs on.
        fs::write(world.dir.path().join("room").join("room.json"), r#"{"heavy_slots": 64, "wait_secs": 5}"#).unwrap();
        git(&world.repo(), &["init", "-q", "-b", "main"]);
        fs::write(world.repo().join("README.md"), "hello\n").unwrap();
        git(&world.repo(), &["add", "-A"]);
        git(&world.repo(), &["commit", "-q", "-m", "first"]);
        world
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn mission(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.path().join("missions").join(name);
        fs::write(&path, text).unwrap();
        path
    }

    fn run_count(&self) -> usize {
        fs::read_dir(self.dir.path().join("runs")).unwrap().count()
    }

    /// Runs `nk` with every place inside this world and `extra_env` added.
    fn nk(&self, extra_env: &[(&str, &str)], args: &[&str]) -> Ran {
        let mut cmd = Command::new(NK);
        cmd.env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.dir.path())
            .env("NK_RUNS_DIR", self.dir.path().join("runs"))
            .env("NK_WORKTREES_DIR", self.dir.path().join("worktrees"))
            .env("NK_PERSONAS_DIR", self.dir.path().join("personas"))
            .env("NK_CLAUDE_BIN", fake_claude())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            // The checks of these runs take room in this world's own room (64 slots, see `World::new`) on a calm Mac, so
            // none waits and none reads the memory pressure of the machine the tests run on.
            .env("NK_ROOM_DIR", self.dir.path().join("room"))
            .env("NK_ROOM_SIGNALS", "fixed")
            .stdin(Stdio::null());
        for (name, value) in extra_env {
            cmd.env(name, value);
        }
        let out = cmd.args(args).output().unwrap();
        Ran {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }
}

/// A mission whose check can never pass, so the engine keeps trying; two attempts allowed.
const NEVER_PASSES: &str = "\
---
title: Never passes
---
PHASE: build | OBJECTIVE: Create never.txt | CHECK: tests=test -f never.txt | ATTEMPTS: 2
PHASE: ship | OBJECTIVE: Ship it | DEPENDS: build | CHECK: true
";

const PASSES: &str = "PHASE: build | OBJECTIVE: Create built.txt | CHECK: test -f built.txt\n";

fn repo_arg(world: &World) -> String {
    world.repo().display().to_string()
}

const OVER: &str = "over budget: $0.01 spent, limit $0.01";

#[test]
fn a_run_that_reaches_its_budget_with_nobody_to_ask_stops_as_over_budget() {
    let world = World::new();
    let mission = world.mission("m.md", NEVER_PASSES);
    let ran = world.nk(&[], &["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--budget", "0.01"]);
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    let all = ran.stderr.as_str();
    assert!(all.contains("attempt 1 of build"), "{all}");
    assert!(!all.contains("attempt 2 of build"), "no second attempt once the cent is spent:\n{all}");
    assert!(all.contains("phase build FAILED in") && all.contains(&format!(": {OVER}")), "{all}");
    assert!(all.contains("phase ship skipped: dependency `build` did not pass"), "{all}");
    let last = all.lines().last().unwrap();
    assert!(last.contains(&format!("run finished: failed at `build`: {OVER} in ")), "{last}");
    assert!(last.ends_with(", 1 attempt, $0.0100"), "{last}");
}

#[test]
fn the_over_budget_reason_reads_the_same_in_status_timeline_and_the_json() {
    let world = World::new();
    let mission = world.mission("m.md", NEVER_PASSES);
    let ran = world.nk(&[], &["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--budget", "0.01"]);
    assert_eq!(ran.code, 1, "{}", ran.stderr);

    let status = world.nk(&[], &["status", "run_"]);
    assert!(status.stdout.contains(&format!("status:    finished, failed at `build`: {OVER}")), "{}", status.stdout);
    assert!(status.stdout.contains(&format!("failed   work    1 attempt - {OVER}")), "{}", status.stdout);

    let timeline = world.nk(&[], &["timeline", "run_"]);
    assert!(timeline.stdout.contains("build [work] FAILED in ") && timeline.stdout.contains(&format!(": {OVER}")), "{}", timeline.stdout);

    let json = world.nk(&[], &["timeline", "run_", "--json"]);
    let tree: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(tree["children"][0]["reason"], OVER, "{}", json.stdout);

    let state: serde_json::Value = serde_json::from_str(&world.nk(&[], &["status", "run_", "--json"]).stdout).unwrap();
    assert_eq!(state["phases"][0]["failure"]["reason"], "over_budget");
    assert_eq!((state["phases"][0]["failure"]["limit_cents"].as_u64(), state["phases"][0]["failure"]["spent_cents"].as_u64()), (Some(1), Some(1)));
}

#[test]
fn nk_budget_works_like_the_flag_and_the_flag_wins() {
    let world = World::new();
    let mission = world.mission("m.md", NEVER_PASSES);
    let by_env = world.nk(&[("NK_BUDGET", "0.01")], &["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]);
    assert_eq!(by_env.code, 1, "{}", by_env.stderr);
    assert!(by_env.stderr.contains(OVER), "{}", by_env.stderr);

    // The flag is used and the (bad) variable is not even read.
    let flag_wins = world.nk(&[("NK_BUDGET", "garbage")], &["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--budget", "0.01"]);
    assert_eq!(flag_wins.code, 1, "{}", flag_wins.stderr);
    assert!(flag_wins.stderr.contains(OVER), "{}", flag_wins.stderr);

    // A generous budget changes nothing: the run fails on its check, as it always did.
    let roomy = world.nk(&[("NK_BUDGET", "5")], &["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]);
    assert_eq!(roomy.code, 1, "{}", roomy.stderr);
    assert!(roomy.stderr.contains("attempt 2 of build") && roomy.stderr.contains("run finished: failed at `build`: check `tests` failed"), "{}", roomy.stderr);
    assert!(!roomy.stderr.contains("over budget"), "{}", roomy.stderr);

    // An empty variable is unset.
    let empty = world.nk(&[("NK_BUDGET", "")], &["run", world.mission("ok.md", PASSES).to_str().unwrap(), "--repo", &repo_arg(&world)]);
    assert_eq!(empty.code, 0, "{}", empty.stderr);
}

#[test]
fn a_budget_that_is_not_a_positive_amount_is_a_usage_error_and_starts_nothing() {
    let world = World::new();
    let mission = world.mission("m.md", PASSES);
    let m = mission.to_str().unwrap();
    for bad in ["0", "0.00", "-2", "abc", "nan", "0.001", ""] {
        let ran = world.nk(&[], &["run", m, "--budget", bad]);
        assert_eq!(ran.code, 2, "`{bad}`: {}", ran.stderr);
        assert!(ran.stderr.contains("--budget: "), "`{bad}`: {}", ran.stderr);
    }
    assert!(world.nk(&[], &["run", m, "--budget", "abc"]).stderr.contains("not a positive amount of dollars (like 5 or 0.50): `abc`"));

    for bad in ["abc", "0", "-1", "nan"] {
        let ran = world.nk(&[("NK_BUDGET", bad)], &["run", m]);
        assert_eq!(ran.code, 2, "`{bad}`: {}", ran.stderr);
        assert!(ran.stderr.contains("NK_BUDGET: not a positive amount of dollars"), "`{bad}`: {}", ran.stderr);
    }
    assert_eq!(world.run_count(), 0, "nothing was started");

    // A stray variable does not break commands that spend nothing.
    assert_eq!(world.nk(&[("NK_BUDGET", "abc")], &["runs"]).code, 0);
    assert_eq!(world.nk(&[("NK_BUDGET", "abc")], &["check", m]).code, 0);
}

#[test]
fn resume_and_eval_run_take_the_budget_too() {
    let world = World::new();
    let resume = world.nk(&[], &["resume", "run_x", "--budget", "0"]);
    assert_eq!((resume.code, resume.stderr.contains("--budget: not a positive amount")), (2, true), "{}", resume.stderr);
    let env = world.nk(&[("NK_BUDGET", "abc")], &["resume", "run_x"]);
    assert_eq!(env.code, 2, "a bad NK_BUDGET is found before the run is looked up: {}", env.stderr);
    assert!(env.stderr.contains("NK_BUDGET: "), "{}", env.stderr);

    let cases = world.dir.path().join("cases");
    let case = cases.join("one");
    fs::create_dir_all(case.join("repo")).unwrap();
    fs::write(case.join("repo").join("README.md"), "hello\n").unwrap();
    fs::write(case.join("mission.md"), PASSES).unwrap();
    fs::write(
        case.join("case.json"),
        r#"{"name":"one","mission":"mission.md","trials":1,"repo":{"kind":"folder","path":"repo"},"graders":[{"name":"g","argv":["test","-f","built.txt"],"timeout_secs":30}]}"#,
    )
    .unwrap();
    let bad = world.nk(&[], &["eval", "run", cases.to_str().unwrap(), "--budget", "nan"]);
    assert_eq!(bad.code, 2, "{}", bad.stderr);
    let good = world.nk(&[], &["eval", "run", cases.to_str().unwrap(), "--budget", "0.05", "--quiet"]);
    assert_eq!(good.code, 0, "a budget with room in it lets the trial pass: {}", good.stderr);
    assert!(good.stdout.contains("one"), "{}", good.stdout);
    assert!(good.stderr.lines().any(|l| l.contains("run finished: accepted") && l.ends_with(", 1 attempt, $0.0100")), "{}", good.stderr);
}
