//! End to end: the cost switches of `nk run` and `nk eval run`, and `nk eval compare`, with the real `nk`
//! binary in a throwaway world and a fake `claude` that records what it is started with. Nothing reaches a real agent.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Ran, World, ran};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// A fake `claude`: dumps its arguments, one per line, to `$NK_TEST_ARGS` and its prompt to `$NK_TEST_PROMPT` (when set),
/// makes `built.txt`, and ends with a result that carries token counts.
const CLAUDE: &str = r##"#!/bin/sh
if [ "$1" = "--version" ]; then echo "2.1.322 (Claude Code)"; exit 0; fi
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
if [ -n "$NK_TEST_ARGS" ]; then for a in "$@"; do printf '%s\n' "$a"; done > "$NK_TEST_ARGS"; fi
if [ -n "$NK_TEST_PROMPT" ]; then cat > "$NK_TEST_PROMPT"; else cat > /dev/null; fi
echo "built by the fake" > built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6,"cache_read_input_tokens":100,"cache_creation_input_tokens":20}}'
"##;

const NIKA: &str = "#!/bin/sh\necho '{}'\n";
const WORKING: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";

fn fake(world: &World, name: &str, body: &str) -> PathBuf {
    let path = world.path().join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// `nk` with the fake `claude`, and `extra` in its environment (the `NK_TEST_*` ones reach the fake).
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

fn run_args(world: &World, mission: &Path, more: &[&str]) -> Vec<String> {
    let mut args = words(&["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--quiet"]);
    args.extend(more.iter().map(|s| s.to_string()));
    args
}

/// Runs the one-phase mission and returns (what nk said, the claude arguments, the prompt).
fn run_with(world: &World, more: &[&str], env: &[(&str, &str)]) -> (Ran, String, String) {
    let mission = world.write("missions/m.md", WORKING);
    let (args_file, prompt_file) = (world.path().join("claude.args"), world.path().join("claude.prompt"));
    let mut all: Vec<(&str, &str)> = vec![("NK_TEST_ARGS", args_file.to_str().unwrap()), ("NK_TEST_PROMPT", prompt_file.to_str().unwrap())];
    all.extend_from_slice(env);
    let ran = nk(world, &all, &run_args(world, &mission, more));
    let read = |p: &Path| fs::read_to_string(p).unwrap_or_default();
    (ran, read(&args_file), read(&prompt_file))
}

#[test]
fn a_run_with_no_switch_says_nothing_of_them_starts_claude_as_it_always_did_and_sends_the_plain_prompt() {
    let world = World::new();
    let (ran, args, prompt) = run_with(&world, &[], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(!args.contains("--effort"), "{args}");
    assert!(!ran.stderr.contains("cost switches"), "{}", ran.stderr);
    assert!(prompt.contains("## Standing rules") && !prompt.contains("short plain sentences") && !prompt.contains("least code"), "{prompt}");
}

#[test]
fn the_switches_reach_the_program_and_the_prompt_and_the_run_says_which_are_on() {
    let world = World::new();
    let (ran, args, prompt) = run_with(&world, &["--terse", "on", "--lean-code", "on", "--effort", "high", "--carry-chars", "300", "--resume-retry", "on"], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let lines: Vec<&str> = args.lines().collect();
    let at = lines.iter().position(|a| *a == "--effort").unwrap_or_else(|| panic!("no --effort in {args}"));
    assert_eq!(lines[at + 1], "high");
    assert!(prompt.contains("short plain sentences") && prompt.contains("least code that makes the acceptance checks pass"), "{prompt}");
    assert!(ran.stderr.contains("cost switches: terse on, lean-code on, effort high, carry-chars 300, resume-retry on"), "said even with --quiet: {}", ran.stderr);
}

#[test]
fn the_variables_do_the_same_and_a_flag_wins_over_them() {
    let world = World::new();
    let (ran, args, prompt) = run_with(&world, &["--effort", "low"], &[("NK_EFFORT", "high"), ("NK_TERSE", "on")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let lines: Vec<&str> = args.lines().collect();
    let at = lines.iter().position(|a| *a == "--effort").unwrap();
    assert_eq!(lines[at + 1], "low", "the flag won over NK_EFFORT");
    assert!(prompt.contains("short plain sentences"), "NK_TERSE: {prompt}");
}

#[test]
fn a_bad_value_is_refused_before_anything_starts() {
    let world = World::new();
    let mission = world.write("missions/m.md", WORKING);
    for (more, env, said) in [
        (vec!["--effort", "max"], vec![], "--effort must be default, low, medium or high"),
        (vec!["--terse", "maybe"], vec![], "--terse must be on or off, not `maybe`"),
        (vec!["--carry-chars", "5"], vec![], "--carry-chars must be a number from 200 to 20000, not `5`"),
        (vec![], vec![("NK_CARRY_CHARS", "99999")], "NK_CARRY_CHARS: must be a number from 200 to 20000, not `99999`"),
        (vec![], vec![("NK_EFFORT", "xhigh")], "NK_EFFORT: must be default, low, medium or high"),
    ] {
        let ran = nk(&world, &env, &run_args(&world, &mission, &more));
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
    fs::write(case.join("mission.md"), WORKING).unwrap();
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
    let value: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    (out, value)
}

#[test]
fn an_eval_report_holds_the_settings_and_the_tokens_and_compare_says_what_differs() {
    let world = World::new();
    let cases = write_case(&world.path().join("cases"));
    let (before_path, before) = report_of(&world, &cases, "before.json", &[]);
    let (after_path, after) = report_of(&world, &cases, "after.json", &["--terse", "on", "--carry-chars", "300"]);

    // The settings: the real ones, the five switches included.
    let s = &before["settings"];
    assert_eq!((s["baseline"].as_str(), s["sandbox"].as_str(), s["runtime"].as_str()), (Some("record"), Some("on"), Some("claude")));
    assert_eq!(s["models"]["work"], "claude-sonnet-5-5");
    assert_eq!(s["switches"]["terse"], "off");
    assert_eq!((s["switches"]["lean_code"].as_str(), s["switches"]["effort"].as_str()), (Some("off"), Some("default")));
    assert_eq!((s["switches"]["carry_chars"].as_str(), s["switches"]["resume_retry"].as_str()), (Some("1500"), Some("off")));
    assert_eq!((after["settings"]["switches"]["terse"].as_str(), after["settings"]["switches"]["carry_chars"].as_str()), (Some("on"), Some("300")));

    // The tokens: summed over the run's attempts from its own events, for the trial, the case and the total.
    let tokens = &before["cases"][0]["trials"][0]["tokens"];
    assert_eq!((tokens["input"].as_u64(), tokens["output"].as_u64(), tokens["cache_read"].as_u64(), tokens["cache_write"].as_u64()), (Some(5), Some(6), Some(100), Some(20)), "{tokens}");
    assert_eq!(before["cases"][0]["stats"]["tokens"], *tokens);
    assert_eq!(before["overall"]["tokens"], *tokens);

    // compare: names the one switch that differs (the carry-chars one, too), above a table with the token columns.
    let compared = nk(&world, &[], &words(&["eval", "compare", before_path.to_str().unwrap(), after_path.to_str().unwrap()]));
    assert_eq!(compared.code, 0, "{}", compared.stderr);
    let text = compared.stdout;
    let head = &text[..text.find("per case").expect("a table")];
    assert!(head.contains("terse: off -> on") && head.contains("carry-chars: 1500 -> 300"), "{text}");
    assert!(head.contains("differ in these recorded settings"), "{text}");
    for row in ["tokens read", "output tokens", "mean cost", "mean time", "pass rate"] {
        assert!(text.contains(row), "{row}: {text}");
    }
    let read = text.lines().find(|l| l.contains("tokens read")).unwrap();
    assert!(read.contains("125 -> 125"), "5 + 100 + 20 tokens read, both times: {read}");
}

// ----------------------------------------------------------------------------- the planner

#[test]
fn a_real_nk_plan_with_the_prompt_switches_and_the_effort_on_gets_neither_the_rules_nor_the_effort() {
    let world = World::new();
    let (args_file, prompt_file) = (world.path().join("claude.args"), world.path().join("claude.prompt"));
    let env = [
        ("NK_TEST_ARGS", args_file.to_str().unwrap()),
        ("NK_TEST_PROMPT", prompt_file.to_str().unwrap()),
        ("NK_TERSE", "on"),
        ("NK_LEAN_CODE", "on"),
        ("NK_EFFORT", "high"),
    ];
    // The fake does not plan, so `nk plan` fails: what it was asked is what matters.
    let _ = nk(&world, &env, &words(&["plan", "add a file named built.txt", "--repo", world.repo().to_str().unwrap()]));
    let prompt = fs::read_to_string(&prompt_file).unwrap_or_default();
    let args = fs::read_to_string(&args_file).unwrap_or_default();
    assert!(prompt.contains("add a file named built.txt"), "the planner was asked: {prompt}");
    assert!(!prompt.contains("short plain sentences") && !prompt.contains("least code that makes the acceptance checks pass"), "{prompt}");
    assert!(!args.contains("--effort"), "the planner is started without the effort: {args}");
}
