//! End-to-end tests: run the built `nk` binary against a throwaway git repository, with
//! fake `claude` and `nika` programs written as shell scripts. The real agents are never
//! started and nothing reaches the network.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const NK: &str = env!("CARGO_BIN_EXE_nk");

/// A fake `claude`: reads the prompt, and either gives a clean review verdict (when the
/// prompt asks for one: a review prompt tells the reviewer to end with a JSON object that
/// has a `"blockers": [` list) or does its "work" by creating `built.txt`.
const CLAUDE_OK: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
prompt=$(cat)
case "$prompt" in
  *'"blockers": ['*)
    printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"reviewing"}]}}'
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Looks fine.\n{\"blockers\": [], \"warnings\": [\"naming\"]}","total_cost_usd":0.02,"usage":{"input_tokens":3,"output_tokens":4}}'
    ;;
  *)
    echo "built by the fake" > built.txt
    printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}'
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
    ;;
esac
"##;

/// A fake `claude` that starts, then hangs for a while (long enough for a test to act, short
/// enough that one orphaned by a killed `nk` goes away on its own).
const CLAUDE_HANGS: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"thinking for a long time"}]}}'
sleep 20
"##;

/// A fake `claude` that reports tokens and the model but no cost, so a price table decides.
const CLAUDE_NOCOST: &str = r##"#!/bin/sh
cat > /dev/null
printf '%s\n' '{"type":"system","subtype":"init","session_id":"s","model":"claude-sonnet-5-5","claude_code_version":"2.1.322"}'
echo "built by the fake" > built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{"input_tokens":1000,"output_tokens":2000}}'
"##;

/// A fake planner: answers with a mission in a fenced block.
const CLAUDE_PLAN: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Here is the plan.\n```\nPHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n```","total_cost_usd":0.03,"usage":{"input_tokens":2,"output_tokens":3}}'
"##;

/// A fake `claude` that chats but never writes a mission.
const CLAUDE_CHAT: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"I would be glad to help with that.","total_cost_usd":0.01}'
"##;

/// A fake `nika`: records its arguments, one call per line, and answers with a message id.
const NIKA_FAKE: &str = r##"#!/bin/sh
printf '%s\n' "$*" >> "$0.calls"
printf '%s\n' '{"id":"msg-1"}'
"##;

struct Fakes {
    dir: tempfile::TempDir,
}

impl Fakes {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// Writes every fake program once, before any test starts a process, so no script is being
/// written while another test is spawning children.
fn fakes() -> &'static Fakes {
    static FAKES: OnceLock<Fakes> = OnceLock::new();
    FAKES.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let all = [
            ("claude-ok", CLAUDE_OK),
            ("claude-hangs", CLAUDE_HANGS),
            ("claude-nocost", CLAUDE_NOCOST),
            ("claude-plan", CLAUDE_PLAN),
            ("claude-chat", CLAUDE_CHAT),
            ("crew-fake", NIKA_FAKE),
        ];
        for (name, body) in all {
            let path = dir.path().join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Fakes { dir }
    })
}

/// A private world for one test: its own runs and worktrees folders, a git repo, and a
/// folder for mission files.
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
        for sub in ["runs", "worktrees", "personas", "missions", "room"] {
            fs::create_dir_all(world.dir.path().join(sub)).unwrap();
        }
        // The world's own room: plenty of slots and a calm Mac, so that no check waits and no test reads the memory pressure of the
        // machine it runs on.
        fs::write(world.dir.path().join("room").join("room.json"), r#"{"heavy_slots": 64, "wait_secs": 5}"#).unwrap();
        fs::create_dir_all(world.repo()).unwrap();
        git(&world.repo(), &["init", "-q", "-b", "main"]);
        fs::write(world.repo().join("README.md"), "hello\n").unwrap();
        git(&world.repo(), &["add", "-A"]);
        git(&world.repo(), &["commit", "-q", "-m", "first"]);
        world
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn runs(&self) -> PathBuf {
        self.dir.path().join("runs")
    }

    fn mission(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.path().join("missions").join(name);
        fs::write(&path, text).unwrap();
        path
    }

    /// A command for `nk` with every place inside this world.
    fn command(&self, claude: &str) -> Command {
        let mut cmd = Command::new(NK);
        cmd.env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.dir.path())
            .env("NK_RUNS_DIR", self.runs())
            .env("NK_WORKTREES_DIR", self.dir.path().join("worktrees"))
            .env("NK_PERSONAS_DIR", self.dir.path().join("personas"))
            .env("NK_CLAUDE_BIN", fakes().path(claude))
            .env("NK_CODEX_BIN", self.dir.path().join("no-codex-here"))
            .env("NK_CREW_BIN", fakes().path("crew-fake"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            // The checks of these runs take room in this world's own room (64 slots, see `World::new`) on a calm Mac, so
            // none waits and none reads the memory pressure of the machine the tests run on.
            .env("NK_ROOM_DIR", self.dir.path().join("room"))
            .env("NK_ROOM_SIGNALS", "fixed")
            .stdin(Stdio::null());
        cmd
    }

    fn nk(&self, args: &[&str]) -> Ran {
        self.nk_with("claude-ok", args)
    }

    fn nk_with(&self, claude: &str, args: &[&str]) -> Ran {
        ran(self.command(claude).args(args))
    }

    /// Starts `nk run` on a mission whose worker hangs, and waits until its first attempt
    /// has started. Returns the child and the path of the run's log.
    fn start_hanging_run(&self) -> (Child, PathBuf) {
        let mission = self.mission("hang.md", "PHASE: build | OBJECTIVE: Create built.txt | CHECK: test -f built.txt\n");
        let child = self
            .command("claude-hangs")
            .args(["run", mission.to_str().unwrap(), "--repo", &repo_arg(self)])
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let log = loop {
            if let Some(id) = self.run_ids().first() {
                let log = self.runs().join(id).join("events.jsonl");
                if fs::read_to_string(&log).is_ok_and(|text| text.contains("\"type\":\"attempt_started\"")) {
                    break log;
                }
            }
            assert!(started.elapsed() < Duration::from_secs(30), "the attempt never started");
            std::thread::sleep(Duration::from_millis(50));
        };
        (child, log)
    }

    /// The ids of the runs on disk, oldest first.
    fn run_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = fs::read_dir(self.runs()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        ids.sort();
        ids
    }
}

fn ran(cmd: &mut Command) -> Ran {
    let out = cmd.output().unwrap();
    Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let waited = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(waited.elapsed() < Duration::from_secs(30), "nk did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
}

const PASSING: &str = "\
---
title: Fake pass
---
PHASE: build | OBJECTIVE: Create built.txt | CHECK: test -f built.txt
PHASE: review | OBJECTIVE: Review the change | PERSONA: staff-code-reviewer | DEPENDS: build
";

const FAILING: &str = "\
---
title: Fake fail
---
PHASE: build | OBJECTIVE: Create never.txt | CHECK: tests=test -f never.txt | ATTEMPTS: 2
PHASE: ship | OBJECTIVE: Ship it | DEPENDS: build | CHECK: true
";

const SINGLE: &str = "PHASE: build | OBJECTIVE: Create built.txt | CHECK: test -f built.txt\n";

fn repo_arg(world: &World) -> String {
    world.repo().display().to_string()
}

/// Runs the passing mission and returns its run id.
fn run_passing(world: &World) -> String {
    let mission = world.mission("pass.md", PASSING);
    let ran = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(world)]);
    assert_eq!(ran.code, 0, "stderr:\n{}", ran.stderr);
    world.run_ids().last().unwrap().clone()
}

fn run_failing(world: &World) -> String {
    let mission = world.mission("fail.md", FAILING);
    let ran = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(world)]);
    assert_eq!(ran.code, 1, "stderr:\n{}", ran.stderr);
    world.run_ids().last().unwrap().clone()
}

// ------------------------------------------------------------------ usage and check

#[test]
fn help_prints_usage_and_a_bad_command_line_exits_2() {
    let world = World::new();
    let help = world.nk(&["--help"]);
    assert_eq!(help.code, 0);
    for expected in ["usage:", "nk eval compare", "nk resume <run>", "nk plan", "nk adopt <mission.md>", "nk runs [--json]", "--prices", "--only CASE"] {
        assert!(help.stdout.contains(expected), "missing `{expected}`:\n{}", help.stdout);
    }

    let missing = world.nk(&["run"]);
    assert_eq!(missing.code, 2);
    assert!(missing.stderr.contains("nk run needs a mission file"), "{}", missing.stderr);

    let unknown = world.nk(&["frobnicate"]);
    assert_eq!(unknown.code, 2);
    assert!(unknown.stderr.contains("unknown command `frobnicate`"), "{}", unknown.stderr);
}

#[test]
fn check_prints_the_phases_in_run_order_with_their_checks() {
    let world = World::new();
    let mission = world.mission(
        "order.md",
        "PHASE: ship | OBJECTIVE: Ship | DEPENDS: build | CHECK: true\nPHASE: build | OBJECTIVE: Build it | CHECK: cargo test -p x\n",
    );
    let ran = world.nk(&["check", mission.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let build = ran.stdout.find("1. build").expect("build is first");
    let ship = ran.stdout.find("2. ship").expect("ship is second");
    assert!(build < ship, "{}", ran.stdout);
    assert!(ran.stdout.contains("check check-1: cargo test -p x (timeout 10m00s)"), "{}", ran.stdout);
    assert!(ran.stdout.contains("depends on: build"), "{}", ran.stdout);
}

#[test]
fn check_shows_a_commands_script_as_written_not_the_shell_wrapped_around_it() {
    let world = World::new();
    let mission = world.mission("pipe.md", "PHASE: a | OBJECTIVE: Do it | CHECK: cargo test | tail -n 5 | CHECK: lint=cargo clippy --all-targets\n");
    let ran = world.nk(&["check", mission.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("check check-1: cargo test | tail -n 5 (timeout 10m00s)"), "{}", ran.stdout);
    assert!(ran.stdout.contains("check lint: cargo clippy --all-targets (timeout 10m00s)"), "{}", ran.stdout);
    assert!(!ran.stdout.contains("pipefail") && !ran.stdout.contains("bash"), "{}", ran.stdout);
}

#[test]
fn check_on_an_invalid_mission_exits_2_with_the_parsers_message() {
    let world = World::new();
    let mission = world.mission("bad.md", "PHASE: a | OBJECTIVE: x | DEPENDS: nope | CHECK: true\n");
    let ran = world.nk(&["check", mission.to_str().unwrap()]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("invalid mission") && ran.stderr.contains("`nope`, which is not a phase"), "{}", ran.stderr);
    assert!(ran.stdout.is_empty(), "{}", ran.stdout);
}

#[test]
fn run_on_an_invalid_mission_exits_2_and_starts_nothing() {
    let world = World::new();
    let mission = world.mission("bad.md", "PHASE: a | OBJECTIVE: x | DEPENDS: nope | CHECK: true\n");
    let ran = world.nk(&["run", mission.to_str().unwrap()]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("invalid mission"), "{}", ran.stderr);
    assert!(world.run_ids().is_empty(), "no run should have been created");
}

#[test]
fn a_missing_mission_file_exits_2() {
    let world = World::new();
    let ran = world.nk(&["run", "/no/such/mission.md"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("cannot read mission file"), "{}", ran.stderr);
}

// ----------------------------------------------------------------------------- run

#[test]
fn a_passing_mission_exits_0_and_prints_one_line_per_step() {
    let world = World::new();
    let mission = world.mission("pass.md", PASSING);
    let ran = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let lines: Vec<&str> = ran.stderr.lines().collect();
    assert!(lines[0].starts_with("run: run_"), "the run id comes first: {lines:?}");
    assert!(lines[1].starts_with("log: ") && lines[1].ends_with("events.jsonl"), "{lines:?}");
    let all = ran.stderr.as_str();
    for expected in [
        "run started: Fake pass (2 phases)",
        "workspace ready: branch nk/run_",
        "phase build started (work)",
        "attempt 1 of build: claude-sonnet-5-5 (work, claude)",
        "change recorded:",
        "check check-1 passed (",
        "phase build passed in",
        "phase review started (review)",
        "review passed (1 warning)",
        "phase review passed in",
        "run finished: accepted in",
        "2 attempts, $0.0300",
    ] {
        assert!(all.contains(expected), "missing `{expected}` in:\n{all}");
    }
    assert!(!all.contains("worker:"), "worker chatter is off by default:\n{all}");
    assert_eq!(world.run_ids().len(), 1);
    // The branch stays after the workspace folder is released.
    let branches = Command::new("git").args(["branch", "--list", "nk/*"]).current_dir(world.repo()).output().unwrap();
    assert!(String::from_utf8_lossy(&branches.stdout).contains("nk/run_"));
}

#[test]
fn verbose_adds_worker_text_and_check_starts_with_their_script_and_quiet_removes_progress() {
    let world = World::new();
    let mission = world.mission("pass.md", PASSING);
    let loud = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--verbose"]);
    assert_eq!(loud.code, 0, "{}", loud.stderr);
    assert!(loud.stderr.contains("worker: working"), "{}", loud.stderr);
    assert!(loud.stderr.contains("check check-1 started: test -f built.txt"), "{}", loud.stderr);
    assert!(!loud.stderr.contains("pipefail"), "{}", loud.stderr);

    let quiet = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--quiet"]);
    assert_eq!(quiet.code, 0, "{}", quiet.stderr);
    let lines: Vec<&str> = quiet.stderr.lines().collect();
    assert_eq!(lines.len(), 3, "run id, log path and the final line only: {lines:?}");
    assert!(lines[2].contains("run finished: accepted"), "{lines:?}");
}

#[test]
fn the_quiet_final_line_still_has_the_runs_real_attempts_cost_and_time() {
    // The bug: with --quiet the printer never gave the narrator the events it hid, so the
    // final line said "accepted in 0ms, 0 attempts, $0.0000" for a run of 2 attempts and $0.03.
    let world = World::new();
    let mission = world.mission("pass.md", PASSING);
    let quiet = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--quiet"]);
    assert_eq!(quiet.code, 0, "{}", quiet.stderr);
    let last = quiet.stderr.lines().last().unwrap();
    assert!(last.contains("run finished: accepted in "), "{last}");
    assert!(last.ends_with(", 2 attempts, $0.0300"), "{last}");
    assert!(!last.contains(" in 0ms") && !last.contains("$0.0000"), "{last}");

    let loud = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]);
    let loud_last = loud.stderr.lines().last().unwrap();
    let totals = |line: &str| line.split(", ").skip(1).collect::<Vec<_>>().join(", ");
    assert_eq!(totals(last), totals(loud_last), "quiet and loud agree on attempts and cost");
}

#[test]
fn a_mission_whose_check_never_passes_exits_1_and_skips_what_depends_on_it() {
    let world = World::new();
    let mission = world.mission("fail.md", FAILING);
    let ran = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]);
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    let all = ran.stderr.as_str();
    assert!(all.contains("attempt 1 of build: claude-sonnet-5-5 (work, claude)"), "{all}");
    assert!(all.contains("attempt 2 of build: claude-opus-5-5 (think, claude)"), "the retry climbs a tier:\n{all}");
    assert!(all.contains("check tests FAILED (exit 1,"), "{all}");
    assert!(all.contains("phase build FAILED"), "{all}");
    assert!(all.contains("phase ship skipped: dependency `build` did not pass"), "{all}");
    assert!(all.contains("run finished: failed at `build`: check `tests` failed"), "{all}");
}

#[test]
fn an_unchecked_work_phase_needs_the_allow_unchecked_flag() {
    let world = World::new();
    let mission = world.mission("loose.md", "# Loose\nPHASE: build | OBJECTIVE: Create built.txt\n");
    let refused = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]);
    assert_eq!(refused.code, 2);
    assert!(refused.stderr.contains("has no CHECK"), "{}", refused.stderr);
    let allowed = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--allow-unchecked"]);
    assert_eq!(allowed.code, 0, "{}", allowed.stderr);
    assert!(allowed.stderr.contains("run finished: accepted"), "{}", allowed.stderr);
}

#[test]
fn a_mission_with_no_repo_runs_in_an_empty_folder() {
    let world = World::new();
    let mission = world.mission("norepo.md", SINGLE);
    let ran = world.nk(&["run", mission.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

#[test]
fn ctrl_c_cancels_the_run_records_it_and_exits_130() {
    let world = World::new();
    let (mut child, log) = world.start_hanging_run();
    let signalled = Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap();
    assert!(signalled.success());

    let status = wait_for_exit(&mut child);
    assert_eq!(status.code(), Some(130));
    let text = fs::read_to_string(&log).unwrap();
    assert!(text.contains("\"type\":\"cancel_requested\"") && text.contains("\"by\":\"ctrl-c\""), "{text}");
    let last = text.lines().last().unwrap();
    assert!(last.contains("\"type\":\"run_finished\"") && last.contains("\"outcome\":\"cancelled\""), "{last}");
    let shown = world.nk(&["status", "run_"]);
    assert!(shown.stdout.contains("finished, cancelled"), "{}", shown.stdout);
    assert!(shown.stdout.contains("cancelled: requested by ctrl-c"), "{}", shown.stdout);
}

#[test]
fn nika_channel_posts_the_run_through_the_nika_program() {
    let world = World::new();
    let mission = world.mission("pass.md", PASSING);
    let calls = format!("{}.calls", fakes().path("crew-fake").display());
    let _ = fs::remove_file(&calls);
    let ran = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--crew-channel", "#runs"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let recorded = fs::read_to_string(&calls).unwrap_or_default();
    assert!(recorded.lines().any(|l| l.starts_with("send #runs") && l.contains("Fake pass")), "crew calls:\n{recorded}");
    assert!(recorded.lines().any(|l| l.starts_with("state")), "crew calls:\n{recorded}");
}

// -------------------------------------------------------------------------- prices

#[test]
fn a_price_table_fills_in_a_cost_the_agent_did_not_report() {
    let world = World::new();
    let mission = world.mission("single.md", SINGLE);
    let prices = world.dir.path().join("prices.json");
    fs::write(&prices, r#"{"claude-sonnet-5-5": {"input": 3.0, "output": 15.0, "cache_read": 0.0, "cache_write": 0.0}}"#).unwrap();

    let without = world.nk_with("claude-nocost", &["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]);
    assert_eq!(without.code, 0, "{}", without.stderr);
    assert!(without.stderr.contains("attempt 1 of build ended: completed, cost unknown"), "{}", without.stderr);
    assert!(without.stderr.contains("1 attempt, cost unknown"), "{}", without.stderr);

    // 1000 input tokens at $3 and 2000 output tokens at $15 per million: $0.033.
    let by_flag = world.nk_with("claude-nocost", &["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--prices", prices.to_str().unwrap()]);
    assert_eq!(by_flag.code, 0, "{}", by_flag.stderr);
    assert!(by_flag.stderr.contains("attempt 1 of build ended: completed, $0.0330"), "{}", by_flag.stderr);
    assert!(by_flag.stderr.contains("1 attempt, $0.0330"), "{}", by_flag.stderr);

    let by_env = ran(world.command("claude-nocost").env("NK_PRICES", &prices).args(["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]));
    assert_eq!(by_env.code, 0, "{}", by_env.stderr);
    assert!(by_env.stderr.contains("1 attempt, $0.0330"), "{}", by_env.stderr);
}

#[test]
fn the_default_price_file_is_used_when_it_exists() {
    let world = World::new();
    let mission = world.mission("single.md", SINGLE);
    let default = world.dir.path().join(".alluka/engine/prices.json");
    fs::create_dir_all(default.parent().unwrap()).unwrap();
    fs::write(&default, r#"{"claude-sonnet-5-5": {"input": 3.0, "output": 15.0, "cache_read": 0.0, "cache_write": 0.0}}"#).unwrap();
    let ran = world.nk_with("claude-nocost", &["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stderr.contains("1 attempt, $0.0330"), "{}", ran.stderr);
}

#[test]
fn a_bad_or_missing_price_file_is_a_usage_error_and_starts_nothing() {
    let world = World::new();
    let mission = world.mission("single.md", SINGLE);
    let bad = world.dir.path().join("bad-prices.json");
    fs::write(&bad, r#"{"claude-sonnet-5-5": {"input": 3.0}}"#).unwrap();

    let by_flag = world.nk(&["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world), "--prices", bad.to_str().unwrap()]);
    assert_eq!(by_flag.code, 2, "{}", by_flag.stderr);
    assert!(by_flag.stderr.contains("bad-prices.json"), "the file is named: {}", by_flag.stderr);
    assert!(world.run_ids().is_empty(), "no run should have started");

    let by_env = ran(world.command("claude-ok").env("NK_PRICES", &bad).args(["run", mission.to_str().unwrap(), "--repo", &repo_arg(&world)]));
    assert_eq!(by_env.code, 2, "{}", by_env.stderr);

    let missing = world.nk(&["run", mission.to_str().unwrap(), "--prices", "/no/such/prices.json"]);
    assert_eq!(missing.code, 2, "{}", missing.stderr);

    let plan = world.nk(&["plan", "add a file", "--prices", bad.to_str().unwrap()]);
    assert_eq!(plan.code, 2, "{}", plan.stderr);
    assert!(plan.stderr.contains("bad-prices.json"), "{}", plan.stderr);
}

// ------------------------------------------- status, watch, timeline, runs on real runs

#[test]
fn status_shows_a_finished_run_and_emits_json() {
    let world = World::new();
    let id = run_passing(&world);
    let prefix = &id[..id.len() - 4];

    let text = world.nk(&["status", prefix]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    let run_line = format!("run:       {id}");
    for expected in [run_line.as_str(), "title:     Fake pass", "status:    finished, accepted", "cost:      $0.0300", "attempts:  2", "build", "review: passed, 1 warning"] {
        assert!(text.stdout.contains(expected), "missing `{expected}` in:\n{}", text.stdout);
    }
    // The run wrote down where it worked: the repository's folder name stands for the repository
    // (no Nanika named one), it started from `main` and meant to land there.
    let place = text.stdout.lines().find(|l| l.starts_with("place:")).unwrap_or_else(|| panic!("no place line in:\n{}", text.stdout));
    assert!(place.starts_with("place:     works in repo, from main at ") && place.contains("; meant to land in main (at "), "{place}");

    let json = world.nk(&["status", &id, "--json"]);
    assert_eq!(json.code, 0);
    let state: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(state["outcome"]["outcome"], "accepted");
    assert_eq!(state["phases"].as_array().unwrap().len(), 2);
    assert_eq!(state["attempts"], 2);
    assert_eq!(state["place"]["base_ref"], "main");
    assert_eq!(state["place"]["target"], "main");
    assert_eq!(state["place"]["target_commit"], state["workspace"]["base_commit"], "the target had not moved when the run started");
}

#[test]
fn status_accepts_a_path_to_the_run_folder_or_its_log() {
    let world = World::new();
    let id = run_passing(&world);
    let folder = world.runs().join(&id);
    for path in [folder.clone(), folder.join("events.jsonl")] {
        let ran = world.nk(&["status", path.to_str().unwrap()]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(ran.stdout.contains("finished, accepted"));
    }
}

#[test]
fn a_prefix_that_matches_two_runs_or_none_exits_2() {
    let world = World::new();
    run_passing(&world);
    run_passing(&world);
    let ambiguous = world.nk(&["status", "run_"]);
    assert_eq!(ambiguous.code, 2);
    assert!(ambiguous.stderr.contains("matches 2 runs"), "{}", ambiguous.stderr);
    let unknown = world.nk(&["timeline", "nope"]);
    assert_eq!(unknown.code, 2);
    assert!(unknown.stderr.contains("no run matches `nope`"), "{}", unknown.stderr);
}

#[test]
fn watch_json_replays_every_event_of_a_finished_run_in_order() {
    let world = World::new();
    let id = run_passing(&world);
    let ran = world.nk(&["watch", &id, "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let events: Vec<serde_json::Value> = ran.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let on_disk = fs::read_to_string(world.runs().join(&id).join("events.jsonl")).unwrap();
    assert_eq!(events.len(), on_disk.lines().count());
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>(), "no gaps, from the first event");
    assert_eq!(events[0]["type"], "run_started");
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    assert!(events.iter().any(|e| e["type"] == "review_finished"));
    let at = events.iter().position(|e| e["type"] == "workspace_ready").unwrap();
    assert!(at > 0 && events[at - 1]["type"] == "place_recorded", "the place is written right before the workspace is announced");
    assert_eq!(events.iter().filter(|e| e["type"] == "place_recorded").count(), 1);
}

#[test]
fn watch_prints_the_same_lines_as_run_and_exits_with_the_runs_outcome() {
    let world = World::new();
    let passed = run_passing(&world);
    let failed = run_failing(&world);

    let ok = world.nk(&["watch", &passed]);
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(ok.stdout.lines().next().unwrap().starts_with("[+0ms] run started: Fake pass (2 phases)"), "{}", ok.stdout);
    assert!(ok.stdout.lines().last().unwrap().contains("run finished: accepted"), "{}", ok.stdout);
    assert!(ok.stdout.contains("review passed (1 warning)"));

    let bad = world.nk(&["watch", &failed]);
    assert_eq!(bad.code, 1, "{}", bad.stderr);
    assert!(bad.stdout.contains("phase ship skipped"), "{}", bad.stdout);
}

#[test]
fn timeline_nests_attempts_checks_and_reviews_under_their_phases() {
    let world = World::new();
    let passed = run_passing(&world);
    let failed = run_failing(&world);

    let ok = world.nk(&["timeline", &passed]);
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    let lines: Vec<&str> = ok.stdout.lines().collect();
    assert!(lines[0].starts_with(&format!("{passed}  Fake pass  [accepted, ")) && lines[0].ends_with("$0.0300]"), "{}", lines[0]);
    // The run wrote down where it worked, and the timeline says so under its heading.
    assert!(lines[1].starts_with("place: works in repo, from main at ") && lines[1].contains("; meant to land in main (at "), "{lines:?}");
    assert!(lines[2].starts_with("├─ build [work] passed in "), "{lines:?}");
    assert!(lines[3].starts_with("│  └─ attempt 1 on claude-sonnet-5-5 (work, claude): completed, ") && lines[3].ends_with(", $0.0100"), "{lines:?}");
    assert!(lines[4].starts_with("│     ├─ change "), "{lines:?}");
    assert!(lines[5].starts_with("│     └─ check check-1: passed, ") && lines[5].ends_with(" (failed before the work)"), "{lines:?}");
    assert!(lines[6].starts_with("└─ review [review] passed in "), "{lines:?}");
    assert!(lines[7].starts_with("   └─ attempt 1 on claude-sonnet-5-5 (work, claude): completed, "), "{lines:?}");
    assert!(lines[8].starts_with("      └─ review: passed, 1 warning, verdict read "), "{lines:?}");
    assert_eq!(lines[9], "         └─ warning: naming", "{lines:?}");
    assert_eq!(lines.len(), 10, "{lines:?}");

    let bad = world.nk(&["timeline", &failed]);
    assert!(bad.stdout.contains("├─ build [work] FAILED in "), "{}", bad.stdout);
    assert!(bad.stdout.contains("check tests: FAILED (exit 1), "), "{}", bad.stdout);
    assert!(bad.stdout.contains("attempt 2 on claude-opus-5-5 (think, claude): completed"), "{}", bad.stdout);
    assert!(bad.stdout.contains("└─ ship skipped: dependency `build` did not pass"), "{}", bad.stdout);
}

/// Every node of a timeline JSON tree has the six fields a drawing program needs.
fn count_nodes(node: &serde_json::Value) -> usize {
    for key in ["kind", "name", "status", "start_ms", "duration_ms", "children"] {
        assert!(node.get(key).is_some(), "node without `{key}`: {node}");
    }
    1 + node["children"].as_array().unwrap().iter().map(count_nodes).sum::<usize>()
}

#[test]
fn timeline_json_is_the_same_tree_with_exact_times() {
    let world = World::new();
    let id = run_passing(&world);
    let ran = world.nk(&["timeline", &id, "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let tree: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();

    let events: Vec<serde_json::Value> = world.nk(&["watch", &id, "--json"]).stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let first = events.first().unwrap()["at_ms"].as_u64().unwrap();
    let last = events.last().unwrap()["at_ms"].as_u64().unwrap();
    assert_eq!((tree["kind"].as_str(), tree["run"].as_str(), tree["status"].as_str()), (Some("run"), Some(id.as_str()), Some("accepted")));
    assert_eq!(tree["start_ms"].as_u64(), Some(first));
    assert_eq!(tree["duration_ms"].as_u64(), Some(last - first));
    assert!((tree["cost_usd"].as_f64().unwrap() - 0.03).abs() < 1e-9);
    assert_eq!((tree["place"]["base_ref"].as_str(), tree["place"]["target"].as_str()), (Some("main"), Some("main")));

    // run + 2 phases + 2 attempts + (change, check) + review verdict + its one warning
    assert_eq!(count_nodes(&tree), 1 + 2 + 2 + 2 + 1 + 1);
    let phases = tree["children"].as_array().unwrap();
    assert_eq!((phases[0]["name"].as_str(), phases[1]["name"].as_str()), (Some("build"), Some("review")));
    let attempt = &phases[0]["children"][0];
    assert_eq!((attempt["kind"].as_str(), attempt["model"].as_str(), attempt["status"].as_str()), (Some("attempt"), Some("claude-sonnet-5-5"), Some("completed")));
    let started_at = |kind: &str, phase: &str| {
        events.iter().find(|e| e["type"] == kind && e["phase"] == phase).unwrap()["at_ms"].as_u64().unwrap()
    };
    assert_eq!(phases[0]["start_ms"].as_u64(), Some(started_at("phase_started", "build")));
    assert_eq!(attempt["start_ms"].as_u64(), Some(started_at("attempt_started", "build")));
    let check = &attempt["children"][1];
    assert_eq!((check["kind"].as_str(), check["name"].as_str(), check["status"].as_str()), (Some("check"), Some("check-1"), Some("passed")));
    assert_eq!(check["baseline"], "failed", "the check failed before the work");
    assert_eq!(check["start_ms"].as_u64(), Some(started_at("check_started", "build")));
    let reported = events.iter().find(|e| e["type"] == "check_finished").unwrap()["duration_ms"].as_u64();
    assert_eq!(check["duration_ms"].as_u64(), reported, "the check's own measured time");
    let verdict = &phases[1]["children"][0]["children"][0];
    assert_eq!(verdict["kind"], "review");
    assert_eq!((verdict["children"][0]["kind"].as_str(), verdict["children"][0]["name"].as_str()), (Some("warning"), Some("naming")));
}

#[test]
fn runs_lists_newest_first_with_outcome_duration_and_cost() {
    let world = World::new();
    let empty = world.nk(&["runs"]);
    assert_eq!(empty.code, 0);
    assert_eq!(empty.stdout.trim(), "no runs yet");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&world.nk(&["runs", "--json"]).stdout).unwrap(), serde_json::json!([]));

    let passed = run_passing(&world);
    let failed = run_failing(&world);
    let ran = world.nk(&["runs"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{}", ran.stdout);
    assert!(lines[0].starts_with("RUN") && lines[0].contains("OUTCOME") && lines[0].ends_with("COST"), "{}", lines[0]);
    assert!(lines[1].starts_with(&failed) && lines[1].contains("Fake fail") && lines[1].contains("failed at `build`"), "{}", lines[1]);
    assert!(lines[2].starts_with(&passed) && lines[2].contains("Fake pass") && lines[2].contains("accepted") && lines[2].ends_with("$0.0300"), "{}", lines[2]);
}

#[test]
fn runs_json_has_one_object_per_run_with_the_seven_fields() {
    let world = World::new();
    let passed = run_passing(&world);
    let failed = run_failing(&world);
    let ran = world.nk(&["runs", "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let rows: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);

    let (newest, oldest) = (&rows[0], &rows[1]);
    assert_eq!((newest["run"].as_str(), newest["title"].as_str(), newest["outcome"].as_str()), (Some(failed.as_str()), Some("Fake fail"), Some("failed")));
    assert_eq!((oldest["run"].as_str(), oldest["title"].as_str(), oldest["outcome"].as_str()), (Some(passed.as_str()), Some("Fake pass"), Some("accepted")));
    for row in rows {
        assert_eq!(row.as_object().unwrap().len(), 7, "{row}");
        assert!(row["started_ms"].is_u64() && row["duration_ms"].is_u64(), "{row}");
        let log = row["log_path"].as_str().unwrap();
        assert!(log.ends_with("events.jsonl") && Path::new(log).is_file(), "{log}");
    }
    assert!((oldest["cost_usd"].as_f64().unwrap() - 0.03).abs() < 1e-9);
    assert!((newest["cost_usd"].as_f64().unwrap() - 0.02).abs() < 1e-9, "two failed attempts at $0.01");
}

// ------------------------------------------------------------------------------ plan

#[test]
fn plan_prints_the_mission_and_its_concerns_saves_it_and_never_runs_it() {
    let world = World::new();
    let out = world.dir.path().join("planned.md");
    let ran = world.nk_with("claude-plan", &["plan", "add a built.txt file", "--repo", &repo_arg(&world), "--out", out.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("PHASE: build | OBJECTIVE: Create built.txt in the repo root"), "{}", ran.stdout);
    assert!(ran.stdout.contains(&format!("repo: {}", world.repo().display())), "the mission points at the requested repo:\n{}", ran.stdout);
    assert!(ran.stderr.contains("planned in 1 try, $0.0300"), "{}", ran.stderr);
    assert!(ran.stderr.contains("concern") && ran.stderr.contains("no review phase after them: `build`"), "{}", ran.stderr);
    assert!(ran.stderr.contains(&format!("saved to {}", out.display())), "{}", ran.stderr);
    assert_eq!(fs::read_to_string(&out).unwrap(), ran.stdout, "the saved file is exactly what was printed");

    // The saved file is a mission `nk check` accepts, and nothing was run.
    let checked = world.nk(&["check", out.to_str().unwrap()]);
    assert_eq!(checked.code, 0, "{}", checked.stderr);
    assert!(checked.stdout.contains("1 phase, in run order:") && checked.stdout.contains("1. build"), "{}", checked.stdout);
    assert!(world.run_ids().is_empty(), "planning must not create a run");
    assert_eq!(fs::read_dir(world.dir.path().join("worktrees")).unwrap().count(), 0, "or a workspace");
}

#[test]
fn plan_without_out_prints_only_and_refuses_to_overwrite_a_file() {
    let world = World::new();
    let plain = world.nk_with("claude-plan", &["plan", "add a built.txt file", "--repo", &repo_arg(&world)]);
    assert_eq!(plain.code, 0, "{}", plain.stderr);
    assert!(!plain.stderr.contains("saved to"), "{}", plain.stderr);

    let existing = world.mission("have.md", "keep me\n");
    let refused = world.nk_with("claude-plan", &["plan", "add a built.txt file", "--out", existing.to_str().unwrap()]);
    assert_eq!(refused.code, 2, "{}", refused.stderr);
    assert!(refused.stderr.contains("already exists"), "{}", refused.stderr);
    assert_eq!(fs::read_to_string(&existing).unwrap(), "keep me\n");
    assert!(refused.stdout.is_empty(), "nothing is printed when the request is refused");
}

#[test]
fn plan_refuses_a_bad_request_and_fails_when_no_valid_mission_comes_back() {
    let world = World::new();
    let no_goal = world.nk_with("claude-plan", &["plan", ""]);
    assert_eq!(no_goal.code, 2, "{}", no_goal.stderr);
    let no_repo = world.nk_with("claude-plan", &["plan", "do it", "--repo", "/no/such/repo"]);
    assert_eq!(no_repo.code, 2, "{}", no_repo.stderr);
    assert!(no_repo.stderr.contains("is not a folder"), "{}", no_repo.stderr);
    let missing = world.nk_with("claude-plan", &["plan"]);
    assert_eq!(missing.code, 2);

    let chatty = world.nk_with("claude-chat", &["plan", "do it", "--repo", &repo_arg(&world)]);
    assert_eq!(chatty.code, 1, "{}", chatty.stderr);
    assert!(chatty.stderr.contains("could not plan a mission"), "{}", chatty.stderr);
    assert!(chatty.stderr.contains("plan: "), "each rejected try is reported: {}", chatty.stderr);
    assert!(chatty.stdout.is_empty(), "{}", chatty.stdout);
}

// ----------------------------------------------------------------------------- resume

#[test]
fn resume_carries_on_a_run_whose_process_was_killed() {
    let world = World::new();
    let (mut child, log) = world.start_hanging_run();
    child.kill().unwrap();
    child.wait().unwrap();
    let before = fs::read_to_string(&log).unwrap();
    assert!(!before.contains("run_finished"), "a killed run has no ending");

    let ran = world.nk(&["resume", "run_"]);
    assert_eq!(ran.code, 0, "stderr:\n{}", ran.stderr);
    let lines: Vec<&str> = ran.stderr.lines().collect();
    assert!(lines[0].starts_with("run: run_") && lines[1].starts_with("log: "), "{lines:?}");
    for expected in ["warning: resumed after interruption", "attempt 2 of build: claude-sonnet-5-5 (work, claude)", "check check-1 passed", "run finished: accepted in"] {
        assert!(ran.stderr.contains(expected), "missing `{expected}` in:\n{}", ran.stderr);
    }
    assert!(!ran.stderr.contains("run started"), "a resumed run does not start again:\n{}", ran.stderr);

    let after = fs::read_to_string(&log).unwrap();
    assert!(after.starts_with(&before), "the old events are untouched");
    assert_eq!(after.matches("\"type\":\"run_started\"").count(), 1);
    assert_eq!(after.matches("\"type\":\"place_recorded\"").count(), 1, "a resumed run does not write its place a second time");
    assert!(after.lines().last().unwrap().contains("\"outcome\":\"accepted\""));
    let shown = world.nk(&["status", "run_"]);
    assert!(shown.stdout.contains("finished, accepted"), "{}", shown.stdout);
}

#[test]
fn resume_refuses_a_run_that_is_still_alive() {
    let world = World::new();
    let (mut child, log) = world.start_hanging_run();
    let before = fs::read_to_string(&log).unwrap();

    let ran = world.nk(&["resume", "run_"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("is still running") && ran.stderr.contains("nothing to resume"), "{}", ran.stderr);
    assert!(!fs::read_to_string(&log).unwrap().contains("resumed after interruption"), "a live run's log is left alone");
    assert!(fs::read_to_string(&log).unwrap().starts_with(&before));

    Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap();
    assert_eq!(wait_for_exit(&mut child).code(), Some(130));
}

#[test]
fn resume_refuses_a_finished_run_and_an_unknown_one() {
    let world = World::new();
    let id = run_passing(&world);
    let finished = world.nk(&["resume", &id]);
    assert_eq!(finished.code, 2, "{}", finished.stderr);
    assert!(finished.stderr.contains("already finished (accepted)"), "{}", finished.stderr);
    let unknown = world.nk(&["resume", "nope"]);
    assert_eq!(unknown.code, 2);
    assert!(unknown.stderr.contains("no run matches `nope`"), "{}", unknown.stderr);
}

// ----------------------------------------------------------------------------- eval

/// Writes an eval case: folder `folder` under `root`, named `name` in its case.json, whose
/// grader looks for `grader_file` in what the run produced.
fn write_case_named(root: &Path, folder: &str, name: &str, grader_file: &str) {
    let case = root.join(folder);
    fs::create_dir_all(case.join("repo")).unwrap();
    fs::write(case.join("repo").join("README.md"), "hello\n").unwrap();
    fs::write(case.join("mission.md"), SINGLE).unwrap();
    let json = format!(
        r#"{{"name":"{name}","description":"make a file","mission":"mission.md","trials":2,"repo":{{"kind":"folder","path":"repo"}},"graders":[{{"name":"has-file","argv":["test","-f","{grader_file}"],"timeout_secs":30}}]}}"#
    );
    fs::write(case.join("case.json"), json).unwrap();
}

fn write_case(root: &Path, grader_file: &str) -> PathBuf {
    write_case_named(root, "add-file", "add-file", grader_file);
    root.to_path_buf()
}

fn case_names(report: &serde_json::Value) -> Vec<&str> {
    report["cases"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect()
}

#[test]
fn eval_run_scores_cases_with_the_real_engine_and_compare_flags_a_regression() {
    let world = World::new();
    let good_cases = write_case(&world.dir.path().join("cases-good"), "built.txt");
    let bad_cases = write_case(&world.dir.path().join("cases-bad"), "missing.txt");
    let good_report = world.dir.path().join("good.json");
    let bad_report = world.dir.path().join("bad.json");

    let good = world.nk(&["eval", "run", good_cases.to_str().unwrap(), "--out", good_report.to_str().unwrap(), "--quiet"]);
    assert_eq!(good.code, 0, "{}", good.stderr);
    assert!(good.stdout.contains("add-file") && good.stdout.contains("overall"), "{}", good.stdout);
    // The final line of each trial's run, even with --quiet, carries the run's real totals
    // (the bug was "in 0ms, 0 attempts, $0.0000" on every one of them).
    let finals: Vec<&str> = good.stderr.lines().filter(|l| l.contains("run finished:")).collect();
    assert_eq!(finals.len(), 2, "one per trial:\n{}", good.stderr);
    for line in finals {
        assert!(line.ends_with(", 1 attempt, $0.0100"), "{line}");
        assert!(!line.contains(" in 0ms"), "{line}");
    }
    let report: serde_json::Value = serde_json::from_str(&fs::read_to_string(&good_report).unwrap()).unwrap();
    assert_eq!(report["overall"]["trials"], 2, "the case asks for two trials");
    assert_eq!(report["overall"]["all_trials_pass"], true);
    assert_eq!(report["cases"][0]["trials"].as_array().unwrap().len(), 2);

    let bad = world.nk(&["eval", "run", bad_cases.to_str().unwrap(), "--trials", "1", "--out", bad_report.to_str().unwrap(), "--quiet"]);
    assert_eq!(bad.code, 0, "an eval that scored badly still completed: {}", bad.stderr);
    let report: serde_json::Value = serde_json::from_str(&fs::read_to_string(&bad_report).unwrap()).unwrap();
    assert_eq!(report["overall"]["trials"], 1, "--trials overrides the case");
    assert_eq!(report["overall"]["all_trials_pass"], false, "the grader fails although the run was accepted");

    let same = world.nk(&["eval", "compare", good_report.to_str().unwrap(), good_report.to_str().unwrap()]);
    assert_eq!(same.code, 0, "{}", same.stderr);
    assert!(same.stdout.contains("same: 1") && same.stdout.contains("worse: 0"), "{}", same.stdout);

    let worse = world.nk(&["eval", "compare", good_report.to_str().unwrap(), bad_report.to_str().unwrap()]);
    assert_eq!(worse.code, 1, "a regression exits 1: {}", worse.stdout);
    assert!(worse.stdout.contains("worse: 1") && worse.stdout.contains("add-file"), "{}", worse.stdout);
}

#[test]
fn eval_run_skips_folders_that_are_not_cases() {
    let world = World::new();
    let root = world.dir.path().join("cases");
    write_case_named(&root, "01-add-file", "add-file", "built.txt");
    fs::create_dir_all(root.join("notes")).unwrap();
    fs::write(root.join("notes").join("todo.md"), "write more cases").unwrap();
    fs::create_dir_all(root.join("scratch")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join("README.md"), "about these cases").unwrap();
    let report_path = world.dir.path().join("report.json");

    let ran = world.nk(&["eval", "run", root.to_str().unwrap(), "--trials", "1", "--out", report_path.to_str().unwrap(), "--quiet"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stderr.contains("skipping notes: no case.json") && ran.stderr.contains("skipping scratch: no case.json"), "{}", ran.stderr);
    assert!(!ran.stderr.contains(".git") && !ran.stderr.contains("README"), "hidden folders and files are not mentioned: {}", ran.stderr);
    let report: serde_json::Value = serde_json::from_str(&fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_eq!(case_names(&report), ["add-file"]);
}

#[test]
fn eval_run_only_runs_the_named_cases_and_names_the_ones_there_are_when_it_is_wrong() {
    let world = World::new();
    let root = world.dir.path().join("cases");
    write_case_named(&root, "01-first", "add-parser", "built.txt");
    write_case_named(&root, "02-second", "fix-bug", "built.txt");
    write_case_named(&root, "03-third", "write-docs", "built.txt");
    let report_path = world.dir.path().join("only.json");

    let one = world.nk(&["eval", "run", root.to_str().unwrap(), "--trials", "1", "--only", "fix-bug", "--out", report_path.to_str().unwrap(), "--quiet"]);
    assert_eq!(one.code, 0, "{}", one.stderr);
    let report: serde_json::Value = serde_json::from_str(&fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_eq!(case_names(&report), ["fix-bug"], "the case name, not the folder name, picks the case");
    assert_eq!(world.run_ids().len(), 1, "the other cases were not run");

    let two_path = world.dir.path().join("two.json");
    let two = world.nk(&["eval", "run", root.to_str().unwrap(), "--trials", "1", "--only", "write-docs", "--only", "add-parser", "--out", two_path.to_str().unwrap(), "--quiet"]);
    assert_eq!(two.code, 0, "{}", two.stderr);
    let report: serde_json::Value = serde_json::from_str(&fs::read_to_string(&two_path).unwrap()).unwrap();
    assert_eq!(case_names(&report), ["add-parser", "write-docs"], "folder order");

    let runs_before = world.run_ids().len();
    let typo = world.nk(&["eval", "run", root.to_str().unwrap(), "--only", "fix-bugg"]);
    assert_eq!(typo.code, 2, "{}", typo.stderr);
    assert!(typo.stderr.contains("no eval case named `fix-bugg`; the cases are: add-parser, fix-bug, write-docs"), "{}", typo.stderr);
    assert_eq!(world.run_ids().len(), runs_before, "nothing ran");
}

#[test]
fn eval_run_on_a_folder_with_no_cases_exits_2() {
    let world = World::new();
    let ran = world.nk(&["eval", "run", world.dir.path().join("missions").to_str().unwrap()]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("no eval cases"), "{}", ran.stderr);
    let report = world.nk(&["eval", "compare", "/no/a.json", "/no/b.json"]);
    assert_eq!(report.code, 2);
}

#[test]
fn check_names_a_check_that_reads_uncommitted_work_or_looks_for_a_process_and_still_exits_0() {
    let world = World::new();
    let mission = world.mission(
        "reads.md",
        "PHASE: edit | OBJECTIVE: The README gains one line | CHECK: untouched=git diff --quiet -- make-line.sh | CHECK: before=diff <(git show HEAD:README.md) <(sed '$d' README.md) | CHECK: running=pgrep -f 'sleep 900' >/dev/null | CHECK: right=git diff --quiet \"$NK_BASE\" -- README.md\n",
    );
    let ran = world.nk(&["check", mission.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "concerns are read, not refused: {}", ran.stderr);
    assert!(ran.stdout.contains("3 concerns:"), "{}", ran.stdout);
    assert!(ran.stdout.contains("check `untouched` runs `git diff` with no commit named"), "{}", ran.stdout);
    assert!(ran.stdout.contains("check `before` reads `HEAD`"), "{}", ran.stdout);
    assert!(ran.stdout.contains("check `running` runs `pgrep`"), "{}", ran.stdout);
    assert!(!ran.stdout.contains("check `right`"), "{}", ran.stdout);
}

#[test]
fn check_prints_no_concerns_line_for_a_mission_whose_checks_read_the_base() {
    let world = World::new();
    let mission = world.mission("right.md", "PHASE: edit | OBJECTIVE: The README gains one line | CHECK: git diff --numstat \"$NK_BASE\" -- README.md | grep -q '^1'\n");
    let ran = world.nk(&["check", mission.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(!ran.stdout.contains("concern"), "{}", ran.stdout);
}
