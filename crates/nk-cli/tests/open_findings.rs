//! With the real `nk` binary: the words a person reads for a run that ended accepted with findings that reviews of a fix left
//! open (`nk watch`, `nk status`, `nk status --json`, `nk runs`, `nk runs --json`), each unchanged for a run with none, and the switch
//! `--later-reviews` / `NK_LATER_REVIEWS` as the command line takes it. The logs are written with the real run log; no agent runs.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::World;
use nk_core::{EventKind, EventSink, MissionSpec, PhaseOutcome, RunId, RunOutcome};
use nk_log::RunLog;
use serde_json::Value;

/// Writes a finished run through the real log: a review that blocks, then one that passes and lists what it left open.
fn write_run(world: &World, id: &str, work: &[&str], elsewhere: &[&str]) {
    let log = RunLog::create(world.runs(), &RunId::from(id)).unwrap();
    let spec = MissionSpec { title: "Review run".into(), repo: None, base: None, allow_unchecked: false, phases: vec![] };
    log.emit(None, None, EventKind::RunStarted { title: "Review run".into(), repo: None, phases: vec!["review".into()], spec, effort_recorded: false }).unwrap();
    let review = nk_core::PhaseId::from("review");
    log.emit(Some(&review), None, EventKind::PhaseStarted { kind: nk_core::PhaseKind::Review }).unwrap();
    let verdict = |blockers: &[&str], work: &[&str], elsewhere: &[&str]| EventKind::ReviewFinished {
        passed: blockers.is_empty(),
        blockers: blockers.iter().map(|s| s.to_string()).collect(),
        warnings: Vec::new(),
        earlier: Vec::new(),
        open_in_work: work.iter().map(|s| s.to_string()).collect(),
        open_elsewhere: elsewhere.iter().map(|s| s.to_string()).collect(),
    };
    log.emit(Some(&review), Some(1), verdict(&["null deref in a.rs:3"], &[], &[])).unwrap();
    log.emit(Some(&review), Some(2), verdict(&[], work, elsewhere)).unwrap();
    log.emit(Some(&review), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }).unwrap();
    log.emit(None, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }).unwrap();
}

#[test]
fn watch_status_and_runs_say_the_open_findings_of_an_accepted_run() {
    let world = World::new();
    write_run(&world, "run_with-open", &["src/a.rs:1 first", "src/b.rs:2 second"], &["lib/z.rs:3 far"]);

    let watch = world.nk(&["watch", "run_with-open"]);
    assert_eq!(watch.code, 0, "{}", watch.stderr);
    let last = watch.stdout.lines().last().unwrap_or_default();
    assert!(last.contains("run finished: accepted with 3 open findings (2 in this run's work, 1 in code it did not change) in "), "{}", watch.stdout);

    let status = world.nk(&["status", "run_with-open"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    assert!(status.stdout.contains("status:    finished, accepted with 3 open findings (2 in this run's work, 1 in code it did not change)"), "{}", status.stdout);
    assert!(status.stdout.contains("Open findings in this run's work:\n  1. src/a.rs:1 first\n  2. src/b.rs:2 second\n"), "{}", status.stdout);
    assert!(status.stdout.contains("Open findings in code this run did not change:\n  1. lib/z.rs:3 far"), "{}", status.stdout);

    let json = world.nk(&["status", "run_with-open", "--json"]);
    let state: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(state["open_in_work"], serde_json::json!(["src/a.rs:1 first", "src/b.rs:2 second"]));
    assert_eq!(state["open_elsewhere"], serde_json::json!(["lib/z.rs:3 far"]));

    let runs = world.nk(&["runs"]);
    assert!(runs.stdout.contains("accepted, 3 open"), "{}", runs.stdout);
    let runs_json: Value = serde_json::from_str(&world.nk(&["runs", "--json"]).stdout).unwrap();
    assert_eq!((runs_json[0]["open_in_work"].as_u64(), runs_json[0]["open_elsewhere"].as_u64()), (Some(2), Some(1)));
    assert_eq!(runs_json[0]["outcome"], "accepted");
}

#[test]
fn a_run_with_no_open_finding_reads_as_it_always_did_in_every_command() {
    let world = World::new();
    write_run(&world, "run_none", &[], &[]);

    let watch = world.nk(&["watch", "run_none"]);
    let last = watch.stdout.lines().last().unwrap_or_default();
    assert!(last.contains("run finished: accepted in ") && !last.contains("open finding"), "{last}");

    let status = world.nk(&["status", "run_none"]);
    assert!(status.stdout.contains("status:    finished, accepted\n") && !status.stdout.contains("Open findings"), "{}", status.stdout);
    let state: Value = serde_json::from_str(&world.nk(&["status", "run_none", "--json"]).stdout).unwrap();
    assert!(state.get("open_in_work").is_none() && state.get("open_elsewhere").is_none(), "no new key: {state}");

    let runs = world.nk(&["runs"]);
    assert!(runs.stdout.contains("accepted") && !runs.stdout.contains("open"), "{}", runs.stdout);
    let runs_json: Value = serde_json::from_str(&world.nk(&["runs", "--json"]).stdout).unwrap();
    assert!(runs_json[0].get("open_in_work").is_none() && runs_json[0].get("open_elsewhere").is_none(), "no new key: {runs_json}");
}

const MISSION: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";

fn run(world: &World, env: &[(&str, &str)], extra: &[&str]) -> common::Ran {
    let mission = world.write("missions/m.md", MISSION);
    let repo = world.repo();
    let mut args = vec!["run", mission.to_str().unwrap(), "--repo", repo.to_str().unwrap(), "--ask", "none"];
    args.extend_from_slice(extra);
    world.nk_env("claude-all", env, &args)
}

#[test]
fn the_switch_is_taken_by_run_and_a_bad_word_is_a_usage_error_from_the_flag_and_from_the_variable() {
    let world = World::new();
    for (env, extra) in [(vec![], vec!["--later-reviews", "full"]), (vec![("NK_LATER_REVIEWS", "full")], vec![]), (vec![], vec![])] {
        let ran = run(&world, &env, &extra);
        assert_eq!(ran.code, 0, "{env:?} {extra:?}: {}", ran.stderr);
    }
    let flag = run(&world, &[], &["--later-reviews", "never"]);
    assert_eq!(flag.code, 2);
    assert!(flag.stderr.contains("--later-reviews must be fix or full, not `never`"), "{}", flag.stderr);
    let env = run(&world, &[("NK_LATER_REVIEWS", "sometimes")], &[]);
    assert_eq!(env.code, 2);
    assert!(env.stderr.contains("NK_LATER_REVIEWS: must be fix or full, not `sometimes`"), "{}", env.stderr);
    let beaten = run(&world, &[("NK_LATER_REVIEWS", "sometimes")], &["--later-reviews", "fix"]);
    assert_eq!(beaten.code, 0, "a flag decides, so the bad variable is not read: {}", beaten.stderr);
    let doctor = world.nk(&["doctor", "--later-reviews", "fix"]);
    assert_eq!(doctor.code, 2);
    assert!(doctor.stderr.contains("unknown flag --later-reviews"), "{}", doctor.stderr);
}

#[test]
fn help_names_the_switch_the_variable_and_the_settings_key() {
    let world = World::new();
    let shown = world.nk(&["--help"]);
    let text = format!("{}{}", shown.stdout, shown.stderr);
    assert!(text.contains("--later-reviews fix|full") && text.contains("NK_LATER_REVIEWS") && text.contains("\"later_reviews\""), "{text}");
}

/// A fake `claude` for a mission with a review: the first review blocks once, whatever its prompt; the second answers in the shape its
/// prompt asks for (a review of a fix, or the old verdict). It keeps the prompt of every review in `$NK_TEST_STATE`.
const CLAUDE_REVIEWER: &str = r###"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
prompt=$(cat)
case "$prompt" in
  *"## How to report"*)
    n=$(cat "$NK_TEST_STATE/count" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$NK_TEST_STATE/count"
    printf '%s' "$prompt" > "$NK_TEST_STATE/review-$n.txt"
    case "$prompt" in
      *"This is a review of a FIX"*) verdict='{\"earlier\":[{\"n\":1,\"fixed\":true}],\"broken_by_fix\":[],\"open_in_this_work\":[],\"open_elsewhere\":[]}' ;;
      *) if [ "$n" = 1 ]; then verdict='{\"blockers\":[\"missing tests\"],\"warnings\":[]}'; else verdict='{\"blockers\":[],\"warnings\":[]}'; fi ;;
    esac
    printf '{"type":"result","subtype":"success","is_error":false,"result":"%s","total_cost_usd":0.01}\n' "$verdict"
    ;;
  *)
    echo "built by the fake" > built.txt
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01}'
    ;;
esac
"###;

const REVIEWED: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n\
                        PHASE: review | OBJECTIVE: Review built.txt | DEPENDS: build | KIND: review\n";

/// Runs the mission with the fake reviewer under the given switch settings. Returns the exit code, the prompt of the second review,
/// and the `review_finished` lines of the run's log.
fn reviewed_run(env: &[(&str, &str)], extra: &[&str]) -> (i32, String, Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    let fake = world.write("fake-claude", CLAUDE_REVIEWER);
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let state = world.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let mission = world.write("missions/reviewed.md", REVIEWED);
    let repo = world.repo();
    let mut vars: Vec<(&str, &str)> = vec![("NK_CLAUDE_BIN", fake.to_str().unwrap()), ("NK_TEST_STATE", state.to_str().unwrap())];
    vars.extend_from_slice(env);
    let mut args = vec!["run", mission.to_str().unwrap(), "--repo", repo.to_str().unwrap(), "--ask", "none", "--sandbox", "off", "--reviews", "read-only"];
    args.extend_from_slice(extra);
    let ran = world.nk_env("claude-all", &vars, &args);
    let second = std::fs::read_to_string(state.join("review-2.txt")).unwrap_or_default();
    let ids = world.run_ids();
    let log = std::fs::read_to_string(world.runs().join(ids.first().cloned().unwrap_or_default()).join("events.jsonl")).unwrap_or_default();
    let lines = log.lines().filter(|l| l.contains("\"type\":\"review_finished\"")).map(str::to_string).collect();
    (ran.code, second, lines)
}

#[test]
fn the_switch_reaches_the_engine_a_second_review_judges_the_fix_under_fix_and_under_full_is_the_first_review_again() {
    const FIX: &str = "This is a review of a FIX";
    // Under `fix`: by the default, the flag and the variable. Under `full`: by the flag and the variable.
    for (name, env, extra, fix) in [
        ("the default", vec![], vec![], true),
        ("--later-reviews fix", vec![], vec!["--later-reviews", "fix"], true),
        ("NK_LATER_REVIEWS=fix", vec![("NK_LATER_REVIEWS", "fix")], vec![], true),
        ("--later-reviews full", vec![], vec!["--later-reviews", "full"], false),
        ("NK_LATER_REVIEWS=full", vec![("NK_LATER_REVIEWS", "full")], vec![], false),
        ("the flag beats the variable", vec![("NK_LATER_REVIEWS", "full")], vec!["--later-reviews", "fix"], true),
    ] {
        let (code, second, lines) = reviewed_run(&env, &extra);
        assert_eq!(code, 0, "{name}");
        assert_eq!(second.contains(FIX), fix, "{name}: the second review's prompt: {second}");
        assert_eq!(second.contains("\"blockers\": ["), !fix, "{name}: the old verdict is asked for only under full");
        assert_eq!(lines.len(), 2, "{name}: {lines:?}");
        assert_eq!(lines[1].contains("\"earlier\":"), fix, "{name}: the log's second verdict: {}", lines[1]);
        assert!(!lines[0].contains("\"earlier\":"), "{name}: the first verdict is today's: {}", lines[0]);
    }
}
