//! End to end: `--effort` is the writers' and `--review-effort` the reviewers', with the real `nk` binary in a
//! throwaway world and a fake `claude` that records, for every attempt, what it is started with. The log of the run says
//! the same words. Nothing reaches a real agent.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Ran, World, ran};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// A fake `claude`: appends its arguments, on one line, to `$NK_TEST_ARGS`, makes `built.txt`, and answers every call with a
/// clean review verdict (a writer ignores it, a reviewer reads it).
const CLAUDE: &str = r##"#!/bin/sh
if [ "$1" = "--version" ]; then echo "2.1.322 (Claude Code)"; exit 0; fi
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
if [ -n "$NK_TEST_ARGS" ]; then { printf '%s ' "$@"; printf '\n'; } >> "$NK_TEST_ARGS"; fi
cat > /dev/null
echo "built by the fake" > built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"{\"blockers\": [], \"warnings\": []}","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6,"cache_read_input_tokens":100,"cache_creation_input_tokens":20}}'
"##;

const NIKA: &str = "#!/bin/sh\necho '{}'\n";
const MISSION: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n\
PHASE: look | OBJECTIVE: Review the change | KIND: review | DEPENDS: build\n";

fn fake(world: &World, name: &str, body: &str) -> PathBuf {
    let path = world.path().join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn nk(world: &World, extra: &[(&str, &str)], args: &[String]) -> Ran {
    let claude = fake(world, "fake-claude", CLAUDE);
    let nika = fake(world, "fake-crew", NIKA);
    let mut env: Vec<(&str, &str)> = vec![("NK_CLAUDE_BIN", claude.to_str().unwrap()), ("NK_CREW_BIN", nika.to_str().unwrap())];
    env.extend_from_slice(extra);
    ran(world.command("claude-all", &env).args(args))
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// What each attempt of `build` then `look` was started with (the arguments of its fake `claude`), and the effort the log
/// wrote down for each (`attempt_started`).
fn attempts(world: &World, more: &[&str], env: &[(&str, &str)]) -> (Ran, Vec<String>, Vec<Option<String>>) {
    let mission = world.write("missions/m.md", MISSION);
    let args_file = world.path().join("claude.args");
    let mut all: Vec<(&str, &str)> = vec![("NK_TEST_ARGS", args_file.to_str().unwrap())];
    all.extend_from_slice(env);
    let mut args = words(&["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--quiet"]);
    args.extend(more.iter().map(|s| s.to_string()));
    let ran = nk(world, &all, &args);
    let lines: Vec<String> = fs::read_to_string(&args_file).unwrap_or_default().lines().map(str::to_string).collect();
    let runs = world.run_ids();
    let log = fs::read_to_string(world.runs().join(runs.last().expect("a run")).join("events.jsonl")).unwrap_or_default();
    let efforts = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["type"] == "attempt_started")
        .map(|v| v["effort"].as_str().map(str::to_string))
        .collect();
    (ran, lines, efforts)
}

fn effort_of(line: &str) -> Option<&str> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    parts.iter().position(|a| *a == "--effort").map(|at| parts[at + 1])
}

#[test]
fn effort_flags_with_no_effort_switch_neither_the_programs_arguments_nor_the_log_hold_an_effort() {
    let world = World::new();
    let (ran, lines, efforts) = attempts(&world, &[], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(lines.len(), 2, "a writer and a reviewer: {lines:?}");
    assert!(lines.iter().all(|l| effort_of(l).is_none()), "{lines:?}");
    assert_eq!(efforts, [None, None]);
}

#[test]
fn effort_flags_effort_low_alone_starts_the_writer_with_it_and_leaves_the_reviewer_at_the_default() {
    let world = World::new();
    let (ran, lines, efforts) = attempts(&world, &["--effort", "low"], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!((effort_of(&lines[0]), effort_of(&lines[1])), (Some("low"), None), "{lines:?}");
    assert_eq!(efforts, [Some("low".to_string()), None], "the log says what the programs were given");
}

#[test]
fn effort_flags_review_effort_medium_starts_the_reviewer_with_it_and_not_the_writer() {
    let world = World::new();
    let (ran, lines, efforts) = attempts(&world, &["--review-effort", "medium"], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!((effort_of(&lines[0]), effort_of(&lines[1])), (None, Some("medium")), "{lines:?}");
    assert_eq!(efforts, [None, Some("medium".to_string())]);
    assert!(ran.stderr.contains("review-effort medium"), "the run says which switch is on: {}", ran.stderr);
}

#[test]
fn effort_flags_both_efforts_at_once_and_the_flag_wins_over_the_variable() {
    let world = World::new();
    let (ran, lines, efforts) = attempts(&world, &["--effort", "low", "--review-effort", "medium"], &[("NK_REVIEW_EFFORT", "high"), ("NK_EFFORT", "high")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!((effort_of(&lines[0]), effort_of(&lines[1])), (Some("low"), Some("medium")), "{lines:?}");
    assert_eq!(efforts, [Some("low".to_string()), Some("medium".to_string())]);
    // The variable alone does the same.
    let world = World::new();
    let (_, lines, _) = attempts(&world, &[], &[("NK_REVIEW_EFFORT", "high")]);
    assert_eq!((effort_of(&lines[0]), effort_of(&lines[1])), (None, Some("high")), "{lines:?}");
}

#[test]
fn effort_flags_a_bad_review_effort_is_refused_by_name_before_anything_starts() {
    let world = World::new();
    let mission = world.write("missions/m.md", MISSION);
    for (more, env, said) in [
        (vec!["--review-effort", "max"], vec![], "--review-effort must be default, low, medium or high"),
        (vec!["--review-effort", "turbo"], vec![], "--review-effort must be default, low, medium or high, not `turbo`"),
        (vec![], vec![("NK_REVIEW_EFFORT", "xhigh")], "NK_REVIEW_EFFORT: must be default, low, medium or high"),
    ] {
        let mut args = words(&["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--quiet"]);
        args.extend(more.iter().map(|s| s.to_string()));
        let ran = nk(&world, &env, &args);
        assert_eq!(ran.code, 2, "{more:?} {env:?}: {}", ran.stderr);
        assert!(ran.stderr.contains(said), "{said}\n{}", ran.stderr);
        assert!(world.run_ids().is_empty(), "nothing was started: {:?}", world.run_ids());
    }
}

// ----------------------------------------------------------------------------- eval

fn write_case(root: &Path) -> PathBuf {
    let case = root.join("add-file");
    fs::create_dir_all(case.join("repo")).unwrap();
    fs::write(case.join("repo").join("README.md"), "hello\n").unwrap();
    fs::write(case.join("mission.md"), MISSION).unwrap();
    let json = r#"{"name":"add-file","description":"make a file","mission":"mission.md","trials":1,"repo":{"kind":"folder","path":"repo"},"graders":[{"name":"has-file","argv":["test","-f","built.txt"],"timeout_secs":30}]}"#;
    fs::write(case.join("case.json"), json).unwrap();
    root.to_path_buf()
}

fn report_of(world: &World, cases: &Path, name: &str, more: &[&str]) -> (PathBuf, Value) {
    let out = world.path().join(name);
    let mut args = words(&["eval", "run", cases.to_str().unwrap(), "--out", out.to_str().unwrap(), "--quiet"]);
    args.extend(more.iter().map(|s| s.to_string()));
    let ran = nk(world, &[], &args);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    (out.clone(), serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap())
}

#[test]
fn effort_flags_an_eval_report_holds_both_efforts_and_compare_names_the_one_that_differs() {
    let world = World::new();
    let cases = write_case(&world.path().join("cases"));
    let (plain_path, plain) = report_of(&world, &cases, "plain.json", &[]);
    let (low_path, low) = report_of(&world, &cases, "low.json", &["--effort", "low"]);
    let (review_path, review) = report_of(&world, &cases, "review.json", &["--effort", "low", "--review-effort", "high"]);
    let efforts = |v: &Value| (v["settings"]["switches"]["effort"].as_str().map(str::to_string), v["settings"]["switches"]["review_effort"].as_str().map(str::to_string));
    assert_eq!(efforts(&plain), (Some("default".into()), Some("default".into())));
    assert_eq!(efforts(&low), (Some("low".into()), Some("default".into())));
    assert_eq!(efforts(&review), (Some("low".into()), Some("high".into())));

    let head = |a: &Path, b: &Path| {
        let ran = nk(&world, &[], &words(&["eval", "compare", a.to_str().unwrap(), b.to_str().unwrap()]));
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        let text = ran.stdout;
        text[..text.find("per case").expect("a table")].to_string()
    };
    let only_writers = head(&plain_path, &low_path);
    assert!(only_writers.contains("effort: default -> low") && !only_writers.contains("review-effort"), "{only_writers}");
    let only_reviewers = head(&low_path, &review_path);
    assert!(only_reviewers.contains("review-effort: default -> high") && !only_reviewers.contains("effort: low"), "{only_reviewers}");
}

// ----------------------------------------------------------------------------- nk effort report

#[test]
fn effort_flags_nk_effort_report_reads_the_logs_of_real_runs_and_groups_them_by_the_effort_each_started_with() {
    let world = World::new();
    let (ran, _, _) = attempts(&world, &["--effort", "low"], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let before: Vec<String> = world.run_ids();

    let json = world.nk(&["effort", "report", "--json"]);
    assert_eq!(json.code, 0, "{}", json.stderr);
    let value: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!((value["runs_read"].as_u64(), value["skipped"].as_u64(), value["not_finished"].as_u64()), (Some(1), Some(0), Some(0)));
    let groups = value["groups"].as_array().unwrap();
    let pick = |role: &str| groups.iter().find(|g| g["role"] == role).unwrap_or_else(|| panic!("no {role} group in {groups:?}"));
    assert_eq!((pick("work")["effort"].as_str(), pick("work")["phases"].as_u64(), pick("work")["passed_first_attempt"].as_u64()), (Some("low"), Some(1), Some(1)));
    assert_eq!(pick("review")["effort"], "default", "the reviewer was started at the default, and this run's start says efforts are recorded");
    // Tokens read: 5 + 100 + 20 for the one attempt, summed from the log's own events.
    assert_eq!(pick("work")["mean_tokens_read"].as_f64(), Some(125.0));
    assert_eq!(pick("work")["mean_cost_usd"].as_f64(), Some(0.01));

    let text = world.nk(&["effort", "report"]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text.stdout.starts_with("effort report: 1 finished run"), "{}", text.stdout);
    assert!(text.stdout.contains("too few to compare") && text.stdout.contains("default"), "{}", text.stdout);
    assert!(text.stdout.lines().count() <= 40, "{}", text.stdout);

    // `--runs-dir` names another folder; a folder with no runs says so; reading changed nothing.
    let empty = world.path().join("elsewhere");
    fs::create_dir_all(&empty).unwrap();
    let other = world.nk(&["--runs-dir", empty.to_str().unwrap(), "effort", "report"]);
    assert_eq!(other.code, 0, "{}", other.stderr);
    assert!(other.stdout.starts_with("no runs in "), "{}", other.stdout);
    assert_eq!(world.run_ids(), before);
    // `--since` with a window that holds the run keeps it.
    let since = world.nk(&["effort", "report", "--since", "1", "--json"]);
    assert_eq!(serde_json::from_str::<Value>(&since.stdout).unwrap()["runs_read"], 1);
    let bad = world.nk(&["effort", "report", "--since", "0"]);
    assert_eq!(bad.code, 2, "{}", bad.stderr);
}
