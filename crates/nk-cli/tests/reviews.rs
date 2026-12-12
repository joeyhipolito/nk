//! `--reviews read-only|run` and `NK_REVIEWS`: what a reviewer may do, and the refusal of reviewers that
//! may run things when the sandbox is off. The real `nk` binary runs against a fake `claude`; nothing
//! reaches a real agent.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Ran, World};

const MISSION: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";

fn run(world: &World, env: &[(&str, &str)], extra: &[&str]) -> Ran {
    let mission = world.write("missions/m.md", MISSION);
    let repo = world.repo();
    let mut args = vec!["run", mission.to_str().unwrap(), "--repo", repo.to_str().unwrap(), "--ask", "none"];
    args.extend_from_slice(extra);
    world.nk_env("claude-all", env, &args)
}

fn third_line(ran: &Ran) -> String {
    ran.stderr.lines().nth(2).unwrap_or_default().to_string()
}

#[test]
fn by_default_with_the_sandbox_on_reviewers_may_run_things_and_the_line_says_so() {
    let world = World::new();
    let ran = run(&world, &[], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let line = third_line(&ran);
    assert!(line.starts_with("sandbox: on ("), "{line}");
    assert!(line.ends_with("; reviews: run (a reviewer may run the project's tests, confined like a writer)"), "{line}");
}

#[test]
fn read_only_reviews_can_be_asked_for_by_flag_or_variable_and_the_flag_wins() {
    let world = World::new();
    let by_flag = run(&world, &[], &["--reviews", "read-only"]);
    assert_eq!(by_flag.code, 0, "{}", by_flag.stderr);
    assert!(third_line(&by_flag).ends_with("; reviews: read-only"), "{}", third_line(&by_flag));

    let world = World::new();
    let by_env = run(&world, &[("NK_REVIEWS", "read-only")], &[]);
    assert!(third_line(&by_env).ends_with("; reviews: read-only"), "{}", third_line(&by_env));

    let world = World::new();
    let flag_wins = run(&world, &[("NK_REVIEWS", "read-only")], &["--reviews=run"]);
    assert!(third_line(&flag_wins).contains("; reviews: run ("), "--reviews run beats NK_REVIEWS=read-only: {}", third_line(&flag_wins));
}

#[test]
fn with_the_sandbox_off_the_line_says_off_and_reviewers_stay_read_only_without_a_fuss() {
    let world = World::new();
    let ran = run(&world, &[], &["--sandbox", "off"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(third_line(&ran), "sandbox: OFF (writing workers can change and read anything you can)");
    let explicit = run(&World::new(), &[], &["--sandbox", "off", "--reviews", "read-only"]);
    assert_eq!(explicit.code, 0, "{}", explicit.stderr);
}

#[test]
fn reviewers_that_may_run_things_with_the_sandbox_off_are_refused_before_anything_starts() {
    for (env, extra) in [
        (vec![], vec!["--sandbox", "off", "--reviews", "run"]),
        (vec![("NK_REVIEWS", "run")], vec!["--sandbox", "off"]),
        (vec![("NK_SANDBOX", "off")], vec!["--reviews", "run"]),
        (vec![("NK_SANDBOX", "off"), ("NK_REVIEWS", "run")], vec![]),
    ] {
        let world = World::new();
        let ran = run(&world, &env, &extra);
        assert_eq!(ran.code, 2, "{env:?} {extra:?}: {}", ran.stderr);
        assert!(ran.stderr.contains("need the sandbox on") && ran.stderr.contains("must be confined"), "{}", ran.stderr);
        assert!(world.run_ids().is_empty(), "nothing was started: {:?}", world.run_ids());
    }
}

#[test]
fn a_bad_reviews_word_is_a_usage_error_from_the_flag_and_from_the_variable() {
    let world = World::new();
    let flag = run(&world, &[], &["--reviews", "readonly"]);
    assert_eq!(flag.code, 2);
    assert!(flag.stderr.contains("--reviews must be read-only or run, not `readonly`"), "{}", flag.stderr);
    let env = run(&world, &[("NK_REVIEWS", "sometimes")], &[]);
    assert_eq!(env.code, 2);
    assert!(env.stderr.contains("NK_REVIEWS: must be read-only or run"), "{}", env.stderr);
    assert!(world.run_ids().is_empty());
}

#[test]
fn the_flag_is_taken_by_resume_and_eval_run_and_refused_by_commands_that_start_no_reviewer() {
    let world = World::new();
    let refused = world.nk(&["status", "run_x", "--reviews", "run"]);
    assert_eq!(refused.code, 2);
    assert!(refused.stderr.contains("unknown flag --reviews"), "{}", refused.stderr);
    let doctor = world.nk(&["doctor", "--reviews", "run"]);
    assert_eq!(doctor.code, 2);
    // `resume` and `eval run` accept it: they fail later, for a run or a folder that is not there, not for the flag.
    let resume = world.nk(&["resume", "run_nope", "--reviews", "read-only"]);
    assert!(!resume.stderr.contains("unknown flag"), "{}", resume.stderr);
    let eval = world.nk(&["eval", "run", world.path().join("no-cases").to_str().unwrap(), "--reviews", "read-only"]);
    assert!(!eval.stderr.contains("unknown flag"), "{}", eval.stderr);
}

#[test]
fn help_names_the_flag_the_variable_and_the_settings_key() {
    let world = World::new();
    let shown = world.nk(&["--help"]);
    let text = format!("{}{}", shown.stdout, shown.stderr);
    assert!(text.contains("--reviews read-only|run") && text.contains("NK_REVIEWS") && text.contains("\"reviews\""), "{text}");
}
