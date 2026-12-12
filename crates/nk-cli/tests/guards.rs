//! End-to-end tests for `nk doctor`, the sandbox settings (`--sandbox`, `--writable`,
//! `--readable`, `NK_SANDBOX`, ...) and the baseline setting (`--baseline`, `NK_BASELINE`).
//! The real `nk` binary runs in a throwaway world with fake `claude`, `nika` and `gh`
//! programs; nothing reaches a real agent, Nanika or GitHub.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Ran, World, ran};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// A fake `claude`. `--version` prints `$FAKE_CLAUDE_VERSION` (default 2.1.322). Every call's
/// arguments are appended to `$FAKE_LOG` when it is set. Otherwise it does the work: it dumps
/// its arguments, one per line, to `$NK_TEST_ARGS` when set, and creates `built.txt`.
const CLAUDE: &str = r##"#!/bin/sh
[ -n "$FAKE_LOG" ] && echo "claude $*" >> "$FAKE_LOG"
if [ "$1" = "--version" ]; then echo "${FAKE_CLAUDE_VERSION:-2.1.322} (Claude Code)"; exit 0; fi
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
if [ -n "$NK_TEST_ARGS" ]; then for a in "$@"; do printf '%s\n' "$a"; done > "$NK_TEST_ARGS"; fi
echo "built by the fake" > built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01}'
"##;

/// A fake `nika`: `--version` works, `members` prints an empty list unless `$FAKE_CREW_FAIL`.
const NIKA: &str = r##"#!/bin/sh
case "$1" in
  --version) echo "crew 0.1.0" ;;
  members) if [ -n "$FAKE_CREW_FAIL" ]; then echo "crew: not logged in" >&2; exit 1; fi; echo '[]' ;;
  *) echo '{}' ;;
esac
"##;

const GH: &str = "#!/bin/sh\necho 'gh version 2.51.0 (fake)'\n";

/// One phase whose check fails until the work is done.
const WORKING: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";
/// One phase whose check already passes before any work.
const ALREADY_PASSING: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f README.md\n";

fn fake(world: &World, name: &str, body: &str) -> PathBuf {
    let path = world.path().join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

struct Fakes {
    claude: PathBuf,
    nika: PathBuf,
    gh: PathBuf,
}

fn fakes_in(world: &World) -> Fakes {
    Fakes { claude: fake(world, "fake-claude", CLAUDE), nika: fake(world, "fake-crew", NIKA), gh: fake(world, "fake-gh", GH) }
}

impl Fakes {
    fn env<'a>(&'a self, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut env = vec![
            ("NK_CLAUDE_BIN", self.claude.to_str().unwrap()),
            ("NK_CREW_BIN", self.nika.to_str().unwrap()),
            ("NK_GH_BIN", self.gh.to_str().unwrap()),
        ];
        env.extend_from_slice(extra);
        env
    }
}

fn nk(world: &World, fakes: &Fakes, extra: &[(&str, &str)], args: &[&str]) -> Ran {
    ran(world.command("claude-all", &fakes.env(extra)).args(args))
}

fn run_args<'a>(world: &World, mission: &'a Path, more: &[&'a str]) -> Vec<String> {
    let mut args = vec!["run".to_string(), mission.to_str().unwrap().to_string(), "--repo".to_string(), world.repo().to_str().unwrap().to_string()];
    args.extend(more.iter().map(|s| s.to_string()));
    args
}

fn nk_run(world: &World, fakes: &Fakes, mission_text: &str, extra_env: &[(&str, &str)], more: &[&str]) -> Ran {
    let mission = world.write("missions/m.md", mission_text);
    let args = run_args(world, &mission, more);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    nk(world, fakes, extra_env, &refs)
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

fn row<'a>(rows: &'a Value, name: &str) -> &'a Value {
    rows.as_array().unwrap().iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("no row {name} in {rows}"))
}

fn nothing_written(world: &World) {
    assert_eq!(fs::read_dir(world.runs()).unwrap().count(), 0, "doctor writes no run");
    assert_eq!(fs::read_dir(world.path().join("worktrees")).unwrap().count(), 0, "doctor makes no worktree");
}

// ------------------------------------------------------------------------- doctor

#[test]
fn doctor_reports_the_programs_folders_sandbox_and_nika_and_exits_zero_with_only_warnings() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let log = world.path().join("calls.log");
    let ran = nk(&world, &fakes, &[("FAKE_LOG", log.to_str().unwrap())], &["doctor", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    for expected in [
        "ok       claude",
        "(2.1.322 (Claude Code)); the sandbox needs 2.1.314 or newer",
        "warn     codex",
        "not found",
        "ok       nika",
        "(crew 0.1.0)",
        "ok       git",
        "ok       gh",
        "ok       bash",
        "ok       runs folder",
        "ok       worktrees folder",
        "ok       personas folder",
        "ok       budget",
        "no limit",
        "ok       sandbox ",
        "on: claude writers are confined, codex writers are confined (a Codex permission profile)",
        "ok       writable folders",
        "ok       unreadable paths",
        "ok       git paths denied",
        "ok       nika answers",
    ] {
        assert!(ran.stdout.contains(expected), "missing `{expected}` in:\n{}", ran.stdout);
    }
    assert!(ran.stdout.lines().last().unwrap().starts_with("no problems; "), "{}", ran.stdout);
    nothing_written(&world);
    let calls = fs::read_to_string(&log).unwrap();
    assert!(calls.lines().all(|l| l == "claude --version"), "doctor only asks for the version, it starts no agent:\n{calls}");
}

#[test]
fn doctor_json_is_the_rows_with_snake_case_statuses() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let ran = nk(&world, &fakes, &[], &["doctor", "--json", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let rows = json(&ran.stdout);
    assert_eq!(row(&rows, "claude")["status"], "ok");
    assert_eq!(row(&rows, "codex")["status"], "warn");
    assert!(row(&rows, "codex")["advice"].as_str().unwrap().contains("NK_CODEX_BIN"));
    assert!(row(&rows, "claude")["advice"].is_null());
    for r in rows.as_array().unwrap() {
        assert!(["ok", "warn", "problem"].contains(&r["status"].as_str().unwrap()), "{r}");
    }
}

#[test]
fn a_missing_claude_is_a_problem_and_a_missing_optional_program_is_only_a_warning() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let missing = world.path().join("no-claude-here");
    let ran = nk(&world, &fakes, &[("NK_CLAUDE_BIN", missing.to_str().unwrap()), ("NK_CREW_BIN", missing.to_str().unwrap())], &["doctor", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(ran.code, 1);
    assert!(ran.stdout.contains("PROBLEM  claude"), "{}", ran.stdout);
    assert!(ran.stdout.contains("warn     nika"), "{}", ran.stdout);
    assert!(ran.stdout.contains("set NK_CLAUDE_BIN"), "{}", ran.stdout);
    assert!(!ran.stdout.contains("nika answers"), "no call is made to a nika that is not there:\n{}", ran.stdout);
    assert!(ran.stdout.lines().last().unwrap().starts_with("1 problem to fix first"), "{}", ran.stdout);
}

#[test]
fn an_old_claude_is_a_problem_with_the_sandbox_on_and_fine_with_it_off() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let old = [("FAKE_CLAUDE_VERSION", "2.1.300")];
    let repo = world.repo();
    let on = nk(&world, &fakes, &old, &["doctor", "--repo", repo.to_str().unwrap()]);
    assert_eq!(on.code, 1, "{}", on.stdout);
    assert!(on.stdout.contains("PROBLEM  claude") && on.stdout.contains("2.1.314"), "{}", on.stdout);
    assert!(on.stdout.contains("--sandbox off"), "the advice names the way out:\n{}", on.stdout);
    let off = nk(&world, &fakes, &old, &["doctor", "--sandbox", "off", "--repo", repo.to_str().unwrap()]);
    assert_eq!(off.code, 0, "{}", off.stdout);
    assert!(off.stdout.contains("not needed: the sandbox is off"), "{}", off.stdout);
    assert!(off.stdout.contains("warn     sandbox") && off.stdout.contains("OFF:"), "{}", off.stdout);
    assert!(!off.stdout.contains("unreadable paths"), "with the sandbox off the details do not apply:\n{}", off.stdout);
}

#[test]
fn a_runs_folder_that_cannot_be_written_is_a_problem() {
    let world = World::new();
    let fakes = fakes_in(&world);
    fs::set_permissions(world.runs(), fs::Permissions::from_mode(0o555)).unwrap();
    let ran = nk(&world, &fakes, &[], &["doctor", "--repo", world.repo().to_str().unwrap()]);
    fs::set_permissions(world.runs(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(ran.code, 1, "{}", ran.stdout);
    assert!(ran.stdout.contains("PROBLEM  runs folder") && ran.stdout.contains("cannot be written"), "{}", ran.stdout);
    assert!(ran.stdout.contains("NK_RUNS_DIR"), "{}", ran.stdout);
}

#[test]
fn a_folder_that_does_not_exist_yet_is_fine_when_its_parent_can_be_written_and_nothing_is_made() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let later = world.path().join("later/runs");
    let ran = nk(&world, &fakes, &[("NK_RUNS_DIR", later.to_str().unwrap())], &["doctor", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stdout);
    assert!(ran.stdout.contains("does not exist yet; the first run makes it"), "{}", ran.stdout);
    assert!(!world.path().join("later").exists());
}

#[test]
fn a_bad_budget_or_sandbox_variable_is_a_problem_naming_it() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let budget = nk(&world, &fakes, &[("NK_BUDGET", "lots")], &["doctor", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(budget.code, 1);
    assert!(budget.stdout.contains("PROBLEM  budget") && budget.stdout.contains("NK_BUDGET: not a positive amount"), "{}", budget.stdout);
    let sandbox = nk(&world, &fakes, &[("NK_SANDBOX", "maybe")], &["doctor", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(sandbox.code, 1);
    assert!(sandbox.stdout.contains("PROBLEM  sandbox") && sandbox.stdout.contains("NK_SANDBOX: must be on or off"), "{}", sandbox.stdout);
    let set = nk(&world, &fakes, &[("NK_BUDGET", "2.5")], &["doctor", "--repo", world.repo().to_str().unwrap()]);
    assert!(set.stdout.contains("$2.50 per run (from NK_BUDGET)"), "{}", set.stdout);
}

#[test]
fn a_named_price_file_that_is_broken_is_a_problem() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let bad = world.write("prices.json", "{ nope");
    let ran = nk(&world, &fakes, &[], &["doctor", "--prices", bad.to_str().unwrap(), "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(ran.code, 1);
    assert!(ran.stdout.contains("PROBLEM  prices file"), "{}", ran.stdout);
}

#[test]
fn a_nika_that_does_not_answer_is_a_warning_not_a_problem() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let ran = nk(&world, &fakes, &[("FAKE_CREW_FAIL", "1")], &["doctor", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stdout);
    assert!(ran.stdout.contains("warn     nika answers") && ran.stdout.contains("`nika members` failed"), "{}", ran.stdout);
    assert!(ran.stdout.contains("Nanika is optional"), "{}", ran.stdout);
}

#[test]
fn doctor_describes_the_sandbox_settings_it_was_given() {
    let world = World::new();
    let fakes = fakes_in(&world);
    fs::create_dir_all(world.path().join(".ssh")).unwrap();
    fs::create_dir_all(world.path().join(".config/gh")).unwrap();
    let build = world.path().join("shared-build");
    fs::create_dir_all(&build).unwrap();
    let gone = world.path().join("not-there");
    let gh = world.path().join(".config/gh");
    let ran = nk(
        &world,
        &fakes,
        &[],
        &[
            "doctor",
            "--repo",
            world.repo().to_str().unwrap(),
            "--writable",
            build.to_str().unwrap(),
            "--writable",
            gone.to_str().unwrap(),
            "--readable",
            gh.to_str().unwrap(),
            "--readable",
            "/definitely/not/on/the/list",
            "--json",
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let rows = json(&ran.stdout);
    let writable = row(&rows, "writable folders")["detail"].as_str().unwrap();
    assert!(writable.contains("2 extra") && writable.contains("shared-build"), "{writable}");
    assert_eq!(row(&rows, "writable folder")["status"], "warn");
    assert!(row(&rows, "writable folder")["detail"].as_str().unwrap().contains("not-there does not exist"));
    let hidden = row(&rows, "unreadable paths")["detail"].as_str().unwrap();
    assert!(hidden.contains(".ssh") && !hidden.contains(".config/gh"), "the readable path came off the list: {hidden}");
    assert_eq!(row(&rows, "sandbox setting")["status"], "warn");
    assert!(row(&rows, "sandbox setting")["detail"].as_str().unwrap().starts_with("/definitely/not/on/the/list is not on the list"));
}

#[test]
fn doctor_for_a_folder_that_is_not_a_repo_or_not_a_folder() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let plain = world.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    let not_repo = nk(&world, &fakes, &[], &["doctor", "--repo", plain.to_str().unwrap()]);
    assert_eq!(not_repo.code, 0, "{}", not_repo.stdout);
    assert!(not_repo.stdout.contains("warn     sandbox for") && not_repo.stdout.contains("not a git repository"), "{}", not_repo.stdout);
    let gone = nk(&world, &fakes, &[], &["doctor", "--repo", world.path().join("nowhere").to_str().unwrap()]);
    assert_eq!(gone.code, 1);
    assert!(gone.stdout.contains("PROBLEM  sandbox for") && gone.stdout.contains("is not a folder"), "{}", gone.stdout);
}

#[test]
fn doctor_uses_the_current_folder_without_repo() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let mut cmd = world.command("claude-all", &fakes.env(&[]));
    let ran = ran(cmd.current_dir(world.repo()).args(["doctor", "--json"]));
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let rows = json(&ran.stdout);
    let shown = row(&rows, "sandbox for")["detail"].as_str().unwrap();
    assert!(shown.contains("repo") && shown.contains("a git repository"), "{shown}");
}

// ---------------------------------------------------------------- sandbox settings

fn lines(ran: &Ran) -> Vec<&str> {
    ran.stderr.lines().collect()
}

#[test]
fn nk_run_says_the_sandbox_mode_on_the_line_after_the_run_id_and_log() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let ran = nk_run(&world, &fakes, WORKING, &[], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let l = lines(&ran);
    assert!(l[0].starts_with("run: run_") && l[1].starts_with("log: "), "{l:?}");
    assert!(l[2].starts_with("sandbox: on (writing workers are confined to their workspace"), "{l:?}");
    assert_eq!(ran.stderr.matches("sandbox:").count(), 1, "one line, once:\n{}", ran.stderr);
}

#[test]
fn sandbox_off_is_said_in_capitals_even_with_quiet_and_on_with_quiet_says_nothing() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let off = nk_run(&world, &fakes, WORKING, &[], &["--sandbox", "off"]);
    assert_eq!(off.code, 0, "{}", off.stderr);
    assert_eq!(lines(&off)[2], "sandbox: OFF (writing workers can change and read anything you can)");
    let quiet_off = nk_run(&world, &fakes, WORKING, &[], &["--sandbox", "off", "--quiet"]);
    assert!(quiet_off.stderr.contains("sandbox: OFF"), "{}", quiet_off.stderr);
    let quiet_on = nk_run(&world, &fakes, WORKING, &[], &["--quiet"]);
    assert!(!quiet_on.stderr.contains("sandbox:"), "{}", quiet_on.stderr);
}

#[test]
fn the_variable_works_and_a_flag_wins_over_it() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let by_env = nk_run(&world, &fakes, WORKING, &[("NK_SANDBOX", "off")], &[]);
    assert!(by_env.stderr.contains("sandbox: OFF"), "{}", by_env.stderr);
    let flag_wins = nk_run(&world, &fakes, WORKING, &[("NK_SANDBOX", "off")], &["--sandbox", "on"]);
    assert!(flag_wins.stderr.contains("sandbox: on ("), "{}", flag_wins.stderr);
    assert!(!flag_wins.stderr.contains("OFF"));
}

#[test]
fn a_bad_sandbox_value_is_a_usage_error_and_starts_nothing() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let flag = nk_run(&world, &fakes, WORKING, &[], &["--sandbox", "maybe"]);
    assert_eq!(flag.code, 2);
    assert!(flag.stderr.contains("--sandbox must be on or off, not `maybe`"), "{}", flag.stderr);
    let var = nk_run(&world, &fakes, WORKING, &[("NK_SANDBOX", "maybe")], &[]);
    assert_eq!(var.code, 2);
    assert!(var.stderr.contains("NK_SANDBOX: must be on or off"), "{}", var.stderr);
    assert!(world.run_ids().is_empty(), "no run was started");
}

/// The `--settings` JSON the fake `claude` was started with, or `None` when it was not given.
fn settings_seen(args_file: &Path) -> Option<Value> {
    let text = fs::read_to_string(args_file).ok()?;
    let args: Vec<&str> = text.lines().collect();
    let at = args.iter().position(|a| *a == "--settings")?;
    Some(json(args[at + 1]))
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

#[test]
fn the_sandbox_settings_reach_the_command_line_of_the_worker() {
    let world = World::new();
    let fakes = fakes_in(&world);
    fs::create_dir_all(world.path().join(".ssh")).unwrap();
    fs::create_dir_all(world.path().join(".config/gh")).unwrap();
    let build = world.path().join("shared-build");
    fs::create_dir_all(&build).unwrap();
    let seen = world.path().join("args.txt");
    let env = [("NK_TEST_ARGS", seen.to_str().unwrap())];

    // The defaults: confined, both credential stores hidden.
    assert_eq!(nk_run(&world, &fakes, WORKING, &env, &[]).code, 0);
    let settings = settings_seen(&seen).expect("a confined writer is started with --settings");
    let hidden = strings(&settings["sandbox"]["filesystem"]["denyRead"]);
    assert!(hidden.iter().any(|p| p.ends_with("/.ssh")) && hidden.iter().any(|p| p.ends_with("/.config/gh")), "{hidden:?}");
    assert!(!strings(&settings["sandbox"]["filesystem"]["allowWrite"]).iter().any(|p| p.ends_with("shared-build")));

    // --writable adds a folder to what the shell and the file tools may write; --readable takes a path off the wall.
    let gh = world.path().join(".config/gh");
    let more = ["--writable", build.to_str().unwrap(), "--readable", gh.to_str().unwrap()];
    let shaped = nk_run(&world, &fakes, WORKING, &env, &more);
    assert_eq!(shaped.code, 0, "{}", shaped.stderr);
    let settings = settings_seen(&seen).unwrap();
    assert!(strings(&settings["sandbox"]["filesystem"]["allowWrite"]).iter().any(|p| p.ends_with("shared-build")), "{settings}");
    assert!(strings(&settings["permissions"]["additionalDirectories"]).iter().any(|p| p.ends_with("shared-build")), "{settings}");
    let hidden = strings(&settings["sandbox"]["filesystem"]["denyRead"]);
    assert!(hidden.iter().any(|p| p.ends_with("/.ssh")) && !hidden.iter().any(|p| p.ends_with("/.config/gh")), "{hidden:?}");

    // The variables say the same, and are used when no flag is given.
    let by_env = [("NK_TEST_ARGS", seen.to_str().unwrap()), ("NK_WRITABLE_DIRS", build.to_str().unwrap()), ("NK_READABLE", gh.to_str().unwrap())];
    assert_eq!(nk_run(&world, &fakes, WORKING, &by_env, &[]).code, 0);
    let from_env = settings_seen(&seen).unwrap();
    // (`denyWrite` names the run's own workspace and git folder, and each run has its own, so only their number is compared.)
    let without_walls = |s: &serde_json::Value| {
        let mut filesystem = s["sandbox"]["filesystem"].clone();
        filesystem.as_object_mut().map(|m| m.remove("denyWrite"));
        filesystem
    };
    assert_eq!(without_walls(&from_env), without_walls(&settings));
    assert_eq!(strings(&from_env["sandbox"]["filesystem"]["denyWrite"]).len(), strings(&settings["sandbox"]["filesystem"]["denyWrite"]).len());

    // Off: no sandbox settings at all.
    assert_eq!(nk_run(&world, &fakes, WORKING, &env, &["--sandbox", "off"]).code, 0);
    assert!(settings_seen(&seen).is_none(), "with the sandbox off the worker gets no --settings");
}

#[test]
fn a_readable_path_that_hides_nothing_is_a_warning_on_stderr_and_the_run_goes_on() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let ran = nk_run(&world, &fakes, WORKING, &[], &["--readable", "/definitely/not/on/the/list"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stderr.contains("warning: /definitely/not/on/the/list is not on the list"), "{}", ran.stderr);
}

#[test]
fn the_sandbox_flags_are_accepted_by_resume_and_eval_run_and_refused_elsewhere() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let bad_resume = nk(&world, &fakes, &[("NK_SANDBOX", "maybe")], &["resume", "run_none"]);
    assert_eq!(bad_resume.code, 2);
    assert!(bad_resume.stderr.contains("NK_SANDBOX"), "{}", bad_resume.stderr);
    let eval = nk(&world, &fakes, &[], &["eval", "run", world.path().join("no-cases").to_str().unwrap(), "--sandbox", "off", "--baseline", "off"]);
    assert!(!eval.stderr.contains("unknown flag"), "{}", eval.stderr);
    for args in [&["status", "run_a", "--sandbox", "off"][..], &["runs", "--writable", "/x"], &["stats", "--readable", "/x"], &["plan", "x", "--sandbox", "on"]] {
        let refused = nk(&world, &fakes, &[], args);
        assert_eq!(refused.code, 2, "{args:?}");
        assert!(refused.stderr.contains("unknown flag"), "{args:?}: {}", refused.stderr);
    }
}

#[test]
fn nk_serve_check_shows_the_settings_files_sandbox_and_baseline_keys() {
    let world = World::new();
    let dir = world.path().join("crew-fake");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("members.json"), r#"[{"id":"mem_nk","username":"nk","owner_id":null}]"#).unwrap();
    let config = world.write("serve.json", r#"{"agent": "nk", "sandbox": "off", "writable": ["/cache"], "readable": ["/h/.config/gh"], "baseline": "require"}"#);
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    for expected in [
        "sandbox:      OFF (writing workers can change and read anything you can)",
        "writable:     /cache",
        "readable:     /h/.config/gh",
        "baseline:     require; a phase whose checks all pass before any work fails",
    ] {
        assert!(ran.stdout.contains(expected), "missing `{expected}` in:\n{}", ran.stdout);
    }
    let broken = world.write("bad.json", r#"{"agent": "nk", "sandbox": "maybe", "baseline": "strict"}"#);
    let bad = world.nk(&["serve", "check", "--config", broken.to_str().unwrap()]);
    assert_eq!(bad.code, 2);
    assert!(bad.stderr.contains("\"sandbox\" must be on or off") && bad.stderr.contains("\"baseline\" must be off, record or require"), "{}", bad.stderr);
}

// ------------------------------------------------------------------------ baseline

#[test]
fn by_default_the_checks_are_run_before_the_work_and_recorded() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let ran = nk_run(&world, &fakes, WORKING, &[], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stderr.contains("before any work, check check-1 fails"), "{}", ran.stderr);
    let id = world.run_ids().pop().unwrap();
    let log = fs::read_to_string(world.runs().join(id).join("events.jsonl")).unwrap();
    assert!(log.contains("\"type\":\"baseline_finished\""), "the baseline is in the log");
}

#[test]
fn baseline_off_skips_the_checks_before_the_work_by_flag_or_variable() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let by_flag = nk_run(&world, &fakes, WORKING, &[], &["--baseline", "off"]);
    assert_eq!(by_flag.code, 0, "{}", by_flag.stderr);
    assert!(!by_flag.stderr.contains("before any work"), "{}", by_flag.stderr);
    let id = world.run_ids().pop().unwrap();
    assert!(!fs::read_to_string(world.runs().join(id).join("events.jsonl")).unwrap().contains("baseline_finished"));
    let by_env = nk_run(&world, &fakes, WORKING, &[("NK_BASELINE", "off")], &[]);
    assert!(!by_env.stderr.contains("before any work"), "{}", by_env.stderr);
    let flag_wins = nk_run(&world, &fakes, WORKING, &[("NK_BASELINE", "off")], &["--baseline", "record"]);
    assert!(flag_wins.stderr.contains("before any work, check check-1 fails"), "{}", flag_wins.stderr);
}

#[test]
fn require_fails_a_phase_whose_checks_all_pass_before_any_work_and_starts_no_worker() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let log = world.path().join("calls.log");
    let env = [("FAKE_LOG", log.to_str().unwrap())];
    let ran = nk_run(&world, &fakes, ALREADY_PASSING, &env, &["--baseline", "require"]);
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert!(ran.stderr.contains("no evidence: 1 check already passed before any work"), "{}", ran.stderr);
    assert!(!log.exists(), "no worker was started: {:?}", fs::read_to_string(&log));

    let by_env = nk_run(&world, &fakes, ALREADY_PASSING, &[("FAKE_LOG", log.to_str().unwrap()), ("NK_BASELINE", "require")], &[]);
    assert_eq!(by_env.code, 1, "{}", by_env.stderr);
    assert!(by_env.stderr.contains("no evidence"), "{}", by_env.stderr);

    // The same mission is accepted when the baseline is only recorded, or off.
    for setting in ["record", "off"] {
        let ok = nk_run(&world, &fakes, ALREADY_PASSING, &[], &["--baseline", setting]);
        assert_eq!(ok.code, 0, "{setting}: {}", ok.stderr);
    }
}

#[test]
fn require_lets_a_phase_through_when_a_check_fails_before_the_work() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let ran = nk_run(&world, &fakes, WORKING, &[], &["--baseline", "require"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

#[test]
fn a_bad_baseline_is_a_usage_error_and_starts_nothing() {
    let world = World::new();
    let fakes = fakes_in(&world);
    let flag = nk_run(&world, &fakes, WORKING, &[], &["--baseline", "strict"]);
    assert_eq!(flag.code, 2);
    assert!(flag.stderr.contains("--baseline must be off, record or require, not `strict`"), "{}", flag.stderr);
    let var = nk_run(&world, &fakes, WORKING, &[("NK_BASELINE", "strict")], &[]);
    assert_eq!(var.code, 2);
    assert!(var.stderr.contains("NK_BASELINE: must be off, record or require"), "{}", var.stderr);
    assert!(world.run_ids().is_empty(), "no run was started");
    let doctor = nk(&world, &fakes, &[], &["doctor", "--baseline", "off"]);
    assert_eq!(doctor.code, 2, "the baseline is not a doctor setting");
    assert!(doctor.stderr.contains("unknown flag --baseline"), "{}", doctor.stderr);
}
