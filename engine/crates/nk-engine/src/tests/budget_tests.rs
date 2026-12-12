//! Tests for the engine's own enforcement, which it does not leave to prompts or flags:
//! a review changes nothing (6b), what is accepted is what was committed (6b), the budget (6b),
//! and no more attempts when a failure repeats exactly (6c).
//!
//! `discard_changes` answers come from a script, in the order the engine calls it: once after
//! each work attempt's checks, and once after each reviewer run.

use super::*;

/// A chain of work phases, each depending on the one before.
fn chain(ids: &[&str]) -> MissionSpec {
    let mut phases: Vec<PhaseSpec> = Vec::new();
    for id in ids {
        let deps: Vec<&str> = phases.last().map(|p| p.id.as_str()).into_iter().collect();
        phases.push(work(id, &deps));
    }
    mission(phases)
}

fn warn_notes(h: &Harness, needle: &str) -> usize {
    h.events()
        .iter()
        .filter(|e| matches!(&e.kind, EventKind::Note { level: Level::Warn, message } if message.contains(needle)))
        .count()
}

fn error_notes(h: &Harness) -> usize {
    h.events().iter().filter(|e| matches!(&e.kind, EventKind::Note { level: Level::Error, .. })).count()
}

// ---------------------------------------------------------------- a review changes nothing

#[test]
fn a_reviewer_that_changed_files_has_them_thrown_away_and_its_verdict_is_not_used() {
    let h = Harness::new();
    // Calls: build's checks, reviewer run 1 (changed files), reviewer run 2 (clean tree).
    h.script_discards(vec![Ok(false), Ok(true), Ok(false)]);
    // Run 1's verdict blocks, but it must not be used, so no rework happens.
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.discard_calls(), 3);
    assert_eq!(h.worker.requests_for("build").len(), 1, "the blockers of the discarded run did not send work back");
    assert_eq!(h.verdicts(), [(vec![], vec![])], "only the second run's verdict was read");
    let seq = h.seq();
    let at = seq.iter().position(|s| s == "note:review").expect("a note");
    assert_eq!(
        &seq[at - 1..at + 2],
        ["attempt_finished:review", "note:review", "attempt_started:review"],
        "the note comes between the two reviewer runs: {seq:?}"
    );
    assert_eq!(warn_notes(&h, "changed files"), 1);
    let requests = h.worker.requests_for("review");
    assert_eq!(requests.len(), 2);
    assert!(requests[1].prompt.contains("changed files in the workspace"), "the retry says why");
    assert!(requests[1].prompt.contains("thrown away"));
    assert!(!h.dir.path().join(".nk/review.json").exists(), "the discarded run's verdict file is gone");
}

#[test]
fn a_reviewer_that_changes_files_every_time_fails_the_review_as_unreadable() {
    let h = Harness::new();
    h.script_discards(vec![Ok(false), Ok(true), Ok(true)]);
    h.worker.script("review", vec![Step::verdict(CLEAN), Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable });
    assert_eq!(h.worker.requests_for("review").len(), 2, "one more try, then fail");
    assert!(h.verdicts().is_empty(), "a clean-looking verdict from a run that changed files is never used");
    assert_eq!(warn_notes(&h, "changed files"), 2);
}

#[test]
fn a_fault_while_throwing_away_a_reviewers_changes_fails_the_review_as_internal() {
    let h = Harness::new();
    h.script_discards(vec![Ok(false), Err(Fault::io("git broke"))]);
    h.worker.script("review", vec![Step::verdict(CLEAN), Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());

    let outcome = &summary.outcome;
    assert!(
        matches!(outcome, RunOutcome::Failed { phase: Some(p), why: FailReason::Internal { detail } }
            if p.as_str() == "review" && detail.contains("git broke")),
        "{outcome:?}"
    );
    assert_eq!(h.worker.requests_for("review").len(), 1, "no second try on a fault");
    assert!(h.verdicts().is_empty(), "the verdict is not used as if the tree were clean");
    assert_eq!(error_notes(&h), 1);
}

#[test]
fn a_clean_review_that_changed_nothing_is_unaffected() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.discard_calls(), 2, "once after build's checks, once after the reviewer");
    assert_eq!(warn_notes(&h, "changed files"), 0);
}

// ---------------------------------------------------------------- what is accepted is what was committed

#[test]
fn files_the_checks_left_behind_are_thrown_away_and_reported_when_the_checks_pass() {
    let h = Harness::new();
    h.script_discards(vec![Ok(true)]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.discard_calls(), 1);
    let seq = h.seq();
    assert_eq!(&seq[seq.len() - 4..], ["check_finished:build", "note:build", "phase_finished:build", "run_finished"]);
    let note = h.events().into_iter().find(|e| matches!(e.kind, EventKind::Note { .. })).unwrap();
    let EventKind::Note { level, message } = &note.kind else { unreachable!() };
    assert_eq!(*level, Level::Info);
    assert!(message.contains("left behind by the checks"), "{message}");
    assert_eq!(note.attempt, Some(1));
}

#[test]
fn files_the_checks_left_behind_are_thrown_away_when_a_check_fails_too() {
    let h = Harness::new();
    h.script_discards(vec![Ok(true), Ok(false)]);
    h.checker.script("tests", vec![Ok(failing("nope")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.discard_calls(), 2, "after each attempt's checks, pass or fail");
    let seq = h.seq();
    let at = seq.iter().position(|s| s == "note:build").unwrap();
    assert_eq!(&seq[at - 1..at + 2], ["check_finished:build", "note:build", "attempt_started:build"]);
}

#[test]
fn nothing_is_said_when_nothing_was_left_behind() {
    let h = Harness::new();
    h.run(&mission(vec![work("build", &[])]));
    assert_eq!(h.discard_calls(), 1);
    assert!(!h.seq().contains(&"note:build".to_string()));
}

#[test]
fn when_the_checks_leftovers_cannot_be_thrown_away_a_passing_attempt_fails_and_the_next_one_tries_again() {
    let h = Harness::new();
    h.script_discards(vec![Err(Fault::io("git broke")), Ok(false)]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(summary.attempts, 2);
    assert_eq!(error_notes(&h), 1);
    let second = &h.worker.requests_for("build")[1];
    assert!(second.prompt.contains("Could not throw away what the checks left behind"), "{}", second.prompt);
    assert_eq!(second.tier, Tier::Think, "a failed attempt climbs");
}

#[test]
fn when_the_leftovers_cannot_be_thrown_away_a_failing_attempt_keeps_its_own_reason() {
    let h = Harness::new();
    h.script_discards(vec![Err(Fault::io("git broke"))]);
    h.checker.script("tests", vec![Ok(failing("nope"))]);
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert_eq!(error_notes(&h), 1);
}

#[test]
fn nothing_is_thrown_away_when_the_checks_never_ran() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    h.worker.script("build", vec![Step::crash("segfault")]);
    h.run(&mission(vec![p]));
    assert_eq!(h.discard_calls(), 0);
}

// ---------------------------------------------------------------- the budget

#[test]
fn without_a_gate_a_phase_that_would_start_at_the_limit_fails_over_budget_without_running() {
    let mut h = Harness::new();
    h.policy.max_cost_cents = Some(100);
    let summary = h.run(&chain(&["a", "b", "c"]));

    assert_eq!(
        summary.outcome,
        RunOutcome::Failed {
            phase: Some("c".into()),
            why: FailReason::OverBudget { limit_cents: 100, spent_cents: 100 }
        }
    );
    assert!(h.worker.requests_for("c").is_empty(), "no attempt was started");
    assert_eq!(summary.attempts, 2);
    let seq = h.seq();
    assert_eq!(&seq[seq.len() - 3..], ["phase_started:c", "phase_finished:c", "run_finished"]);
}

#[test]
fn a_person_can_keep_going_and_each_time_the_limit_rises_by_its_original_amount() {
    let mut h = Harness::new().with_gate(&["keep going", "keep going"]);
    h.policy.max_cost_cents = Some(100);
    let summary = h.run(&chain(&["a", "b", "c", "d", "e", "f"]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(summary.cost_usd, Some(3.0));
    let asks = h.gate.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 2, "$1.00 spent at the first limit, $2.00 at the second, $3.00 never reaches $3.00 before f");
    assert!(asks.iter().all(|a| a.options == ["keep going", "stop"]));
    assert!(asks[0].detail.contains("$1.00 is spent of the $1.00 budget"), "{}", asks[0].detail);
    assert!(asks[1].detail.contains("$2.00 is spent of the $2.00 budget"), "{}", asks[1].detail);
    let asked_in: Vec<String> = h
        .events()
        .iter()
        .filter(|e| matches!(e.kind, EventKind::HumanAsked { .. }))
        .map(|e| e.phase.clone().unwrap().to_string())
        .collect();
    assert_eq!(asked_in, ["c", "e"]);
}

#[test]
fn a_person_saying_stop_rejects_the_phase_and_later_phases_stop_without_asking_again() {
    let mut h = Harness::new().with_gate(&["stop"]);
    h.policy.max_cost_cents = Some(100);
    // Four independent phases: the first two spend the budget.
    let summary = h.run(&mission(vec![work("a", &[]), work("b", &[]), work("c", &[]), work("d", &[])]));

    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("c".into()), why: FailReason::Rejected { by: "joan".into() } }
    );
    assert_eq!(h.gate.asks.lock().unwrap().len(), 1, "d is not asked again");
    assert!(h.worker.requests_for("c").is_empty() && h.worker.requests_for("d").is_empty());
    let outcomes = finished_outcomes(&h.events());
    assert_eq!(outcomes[3], ("d".to_string(), PhaseOutcome::Failed { why: FailReason::Rejected { by: "joan".into() } }));
}

#[test]
fn attempts_with_no_known_cost_do_not_count_and_that_is_said_once() {
    let mut h = Harness::new();
    h.policy.max_cost_cents = Some(50);
    for id in ["a", "b", "c"] {
        h.worker.script(id, vec![Step { cost: None, ..Step::done() }]);
    }
    let summary = h.run(&chain(&["a", "b", "c"]));

    assert_eq!(summary.outcome, RunOutcome::Accepted, "unknown costs never reach the limit");
    assert_eq!(summary.cost_usd, None);
    assert_eq!(warn_notes(&h, "no cost"), 1, "said once, when it first happened");
    let seq = h.seq();
    let first = seq.iter().position(|s| s == "note:a").expect("the note comes with the first unknown cost");
    assert_eq!(seq[first - 1], "attempt_finished:a");
}

#[test]
fn unknown_costs_are_not_mentioned_when_there_is_no_budget() {
    let h = Harness::new();
    h.worker.script("a", vec![Step { cost: None, ..Step::done() }]);
    h.run(&mission(vec![work("a", &[])]));
    assert_eq!(warn_notes(&h, "no cost"), 0);
}

#[test]
fn the_budget_is_checked_before_a_reviewer_runs_too() {
    let mut h = Harness::new();
    h.policy.max_cost_cents = Some(50);
    let summary = h.run(&build_and_review());

    assert_eq!(
        summary.outcome,
        RunOutcome::Failed {
            phase: Some("review".into()),
            why: FailReason::OverBudget { limit_cents: 50, spent_cents: 50 }
        }
    );
    assert!(h.worker.requests_for("review").is_empty());
}

#[test]
fn a_rework_stopped_by_the_budget_names_the_budget_in_the_run_outcome() {
    let mut h = Harness::new();
    h.policy.max_cost_cents = Some(100);
    h.worker.script("review", vec![Step::verdict(BLOCKED)]);
    let summary = h.run(&build_and_review());

    // build 50c + review 50c = the limit, so the rework build is refused before it starts.
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed {
            phase: Some("build".into()),
            why: FailReason::OverBudget { limit_cents: 100, spent_cents: 100 }
        }
    );
    assert_eq!(h.worker.requests_for("build").len(), 1);
}

#[test]
fn fractions_of_a_cent_round_down_so_the_limit_is_reached_only_at_the_whole_cent() {
    let mut h = Harness::new();
    h.policy.max_cost_cents = Some(50);
    h.worker.script("a", vec![Step { cost: Some(0.499), ..Step::done() }]);
    h.worker.script("b", vec![Step { cost: Some(0.002), ..Step::done() }]);
    let summary = h.run(&chain(&["a", "b", "c"]));

    // 49.9 cents is not yet 50, so b runs; 50.1 cents is, so c does not.
    assert_eq!(h.worker.requests_for("b").len(), 1);
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed {
            phase: Some("c".into()),
            why: FailReason::OverBudget { limit_cents: 50, spent_cents: 50 }
        }
    );
}

#[test]
fn with_no_budget_there_is_no_limit() {
    let h = Harness::new();
    for id in ["a", "b", "c"] {
        h.worker.script(id, vec![Step { cost: Some(500.0), ..Step::done() }]);
    }
    let summary = h.run(&chain(&["a", "b", "c"]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(summary.cost_usd, Some(1500.0));
}

// ---------------------------------------------------------------- skills

#[test]
fn a_phases_skills_go_to_the_worker_for_work_and_for_review() {
    let h = Harness::new();
    let mut build = work("build", &[]);
    build.skills = vec!["golang-cli".into(), "impeccable".into()];
    let mut check = review("review", &["build"]);
    check.skills = vec!["code-review".into()];
    h.worker.script("review", vec![Step::verdict(CLEAN)]);
    h.run(&mission(vec![build, check]));

    assert_eq!(h.worker.requests_for("build")[0].skills, ["golang-cli", "impeccable"]);
    assert_eq!(h.worker.requests_for("review")[0].skills, ["code-review"]);
}

#[test]
fn a_phase_with_no_skills_sends_none() {
    let h = Harness::new();
    h.run(&mission(vec![work("build", &[])]));
    assert!(h.worker.requests_for("build")[0].skills.is_empty());
}

// ---------------------------------------------------------------- the same failure twice

fn repeated_warnings(h: &Harness) -> usize {
    warn_notes(h, "failure repeated exactly")
}

fn asked_titles(h: &Harness) -> Vec<String> {
    h.gate.asks.lock().unwrap().iter().map(|a| a.title.clone()).collect()
}

/// A check that ran out of time: it fails, but it is never "the same" failure.
fn slow() -> CheckResult {
    CheckResult { passed: false, exit_code: None, duration_ms: 5, timed_out: true, output_tail: "still running".into(), place: None, notes: Vec::new() }
}

#[test]
fn the_same_check_output_twice_without_a_gate_stops_the_phase_early_with_the_last_reason() {
    let h = Harness::new();
    h.checker.script(
        "tests",
        vec![Ok(failing("grep: no such file")), Ok(failing("grep: no such file")), Ok(passing())],
    );
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think], "no third attempt on a stronger model");
    assert_eq!(summary.attempts, 2);
    assert_eq!(repeated_warnings(&h), 1);
    let seq = h.seq();
    assert_eq!(&seq[seq.len() - 4..], ["check_finished:build", "note:build", "phase_finished:build", "run_finished"]);
}

#[test]
fn the_same_check_output_twice_with_a_gate_asks_and_try_again_gives_one_more_attempt_a_tier_up() {
    let h = Harness::new().with_gate(&["try again"]);
    h.checker.script("tests", vec![Ok(failing("same output")), Ok(failing("same output")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think, Tier::Apex]);
    assert_eq!(asked_titles(&h), ["Phase build failed the same way twice"]);
    let ask = h.gate.asks.lock().unwrap()[0].clone();
    assert_eq!(ask.options, ["try again", "stop"]);
    assert!(ask.detail.contains("`tests`"), "names the check: {}", ask.detail);
    assert!(ask.detail.contains("same output"), "shows the output: {}", ask.detail);
    assert_eq!(repeated_warnings(&h), 0, "a person was asked, so there is no early-stop note");
}

#[test]
fn the_same_check_output_twice_with_a_gate_that_says_stop_rejects_the_phase_by_name() {
    let h = Harness::new().with_gate(&["stop"]);
    h.checker.script("tests", vec![Ok(failing("same output")), Ok(failing("same output")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Rejected { by: "joan".into() } }
    );
    assert_eq!(h.worker.requests_for("build").len(), 2);
}

#[test]
fn after_try_again_the_comparison_starts_fresh_so_the_next_identical_failure_is_not_asked_about() {
    let mut h = Harness::new().with_gate(&["try again", "stop"]);
    h.policy.max_attempts = 5;
    h.checker.script("tests", (0..6).map(|_| Ok(failing("x"))).collect());
    let summary = h.run(&mission(vec![work("build", &[])]));

    // Attempts 1 and 2 match: asked. Attempt 3 starts fresh. Attempt 4 matches 3: asked again.
    assert_eq!(h.worker.requests_for("build").len(), 4);
    assert_eq!(asked_titles(&h).len(), 2);
    assert!(matches!(summary.outcome, RunOutcome::Failed { why: FailReason::Rejected { .. }, .. }));
}

#[test]
fn try_again_still_gives_an_attempt_when_the_attempts_were_used_up_by_the_two_identical_failures() {
    let mut h = Harness::new().with_gate(&["try again"]);
    h.policy.max_attempts = 2;
    h.checker.script("tests", vec![Ok(failing("same")), Ok(failing("same")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(asked_titles(&h), ["Phase build failed the same way twice"], "no second question about attempts");
}

#[test]
fn a_gate_that_cannot_be_reached_counts_as_no_gate_for_a_repeated_failure() {
    let h = Harness::new().with_gate(&[]);
    h.gate.answers.lock().unwrap().push_back(Err(Fault::io("crew is down")));
    h.checker.script("tests", vec![Ok(failing("same")), Ok(failing("same")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert_eq!(repeated_warnings(&h), 1);
    assert_eq!(h.worker.requests_for("build").len(), 2);
}

#[test]
fn different_output_on_the_second_failure_keeps_climbing() {
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(failing("error one")), Ok(failing("error two")), Ok(failing("error three"))]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think, Tier::Apex]);
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn only_the_failure_just_before_counts_so_a_b_a_keeps_climbing() {
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(failing("a")), Ok(failing("b")), Ok(failing("a"))]);
    h.run(&mission(vec![work("build", &[])]));
    assert_eq!(h.worker.requests_for("build").len(), 3);
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn a_different_check_failing_the_second_time_is_not_the_same_failure() {
    let h = Harness::new();
    let mut p = work("build", &[]);
    p.checks = vec![check("fmt"), check("tests")];
    h.checker.script("fmt", vec![Ok(failing("x")), Ok(passing())]);
    h.checker.script("tests", vec![Ok(failing("x"))]);
    let summary = h.run(&mission(vec![p]));

    // Attempt 1: fmt fails with "x". Attempt 2: fmt passes, tests fails with "x". Different checks.
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("build").len(), 3);
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn output_is_compared_trimmed() {
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(failing("  boom\n\n")), Ok(failing("boom"))]);
    h.run(&mission(vec![work("build", &[])]));
    assert_eq!(h.worker.requests_for("build").len(), 2, "stopped after the second");
    assert_eq!(repeated_warnings(&h), 1);
}

#[test]
fn only_the_last_600_characters_of_the_output_are_compared() {
    let tail = "C".repeat(600);

    // Different beginnings, same last 600 characters: the same failure.
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(failing(&format!("{}{tail}", "A".repeat(100)))), Ok(failing(&format!("{}{tail}", "B".repeat(100))))]);
    h.run(&mission(vec![work("build", &[])]));
    assert_eq!(h.worker.requests_for("build").len(), 2);
    assert_eq!(repeated_warnings(&h), 1);

    // A difference inside the last 600 characters: not the same.
    let h = Harness::new();
    let (one, two) = (format!("{}1", "C".repeat(599)), format!("{}2", "C".repeat(599)));
    h.checker.script("tests", vec![Ok(failing(&one)), Ok(failing(&two)), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn a_check_that_cannot_start_the_same_way_twice_is_the_same_failure() {
    // The case this rule is for: a broken check can never pass, whatever model is used.
    let h = Harness::new();
    let broken = || Err(Fault::invalid("could not start `!`: No such file or directory"));
    h.checker.script("tests", vec![broken(), broken(), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert_eq!(h.worker.requests_for("build").len(), 2);
    assert_eq!(repeated_warnings(&h), 1);
}

#[test]
fn the_same_crash_twice_stops_the_phase_early() {
    let h = Harness::new();
    h.worker.script("build", vec![Step::crash("segfault"), Step::crash("segfault"), Step::done()]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::WorkerFailed { detail: "segfault".into() } }
    );
    assert_eq!(h.worker.requests_for("build").len(), 2);
    assert_eq!(repeated_warnings(&h), 1);
}

#[test]
fn the_same_crash_twice_with_a_gate_asks_naming_the_detail() {
    let h = Harness::new().with_gate(&["try again"]);
    h.worker.script("build", vec![Step::crash("segfault"), Step::crash("segfault"), Step::done()]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(asked_titles(&h), ["Phase build failed the same way twice"]);
    assert!(h.gate.asks.lock().unwrap()[0].detail.contains("segfault"));
}

#[test]
fn crashes_with_different_details_keep_climbing() {
    let h = Harness::new();
    h.worker.script("build", vec![Step::crash("segfault"), Step::crash("out of memory"), Step::done()]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think, Tier::Apex]);
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn a_timeout_twice_is_never_the_same_and_keeps_climbing() {
    let h = Harness::new();
    let timed_out = || Step { exit: WorkerExit::TimedOut, ..Step::done() };
    h.worker.script("build", vec![timed_out(), timed_out(), Step::done()]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think, Tier::Apex]);
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn a_check_that_times_out_twice_is_never_the_same_and_keeps_climbing() {
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(slow()), Ok(slow()), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("build").len(), 3);
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn a_crash_followed_by_a_check_failure_is_not_the_same_failure() {
    let h = Harness::new();
    h.worker.script("build", vec![Step::crash("x"), Step::done(), Step::done()]);
    h.checker.script("tests", vec![Ok(failing("x")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("build").len(), 3);
}

#[test]
fn a_rework_that_fails_the_same_way_twice_stops_and_the_run_names_the_check() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(BLOCKED)]);
    // build passes; then the rework fails identically twice.
    h.checker.script("tests", vec![Ok(passing()), Ok(failing("same")), Ok(failing("same")), Ok(passing())]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Work, Tier::Think], "first run plus two rework attempts");
    assert_eq!(repeated_warnings(&h), 1);
    let outcomes = finished_outcomes(&h.events());
    assert_eq!(
        outcomes.last().unwrap(),
        &("review".to_string(), PhaseOutcome::Failed { why: FailReason::DependencyFailed { phase: "build".into() } })
    );
}

#[test]
fn the_comparison_never_carries_from_a_phase_into_its_rework() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    // The first run of build fails "x" then passes; the rework fails "x" then passes: never two in a row inside one run of the phase.
    h.checker.script("tests", vec![Ok(failing("x")), Ok(passing()), Ok(failing("x")), Ok(passing())]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("build").len(), 4);
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn the_comparison_never_carries_from_one_phase_to_another() {
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(failing("x")), Ok(passing()), Ok(failing("x")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("a", &[]), work("b", &[])]));

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!((h.worker.requests_for("a").len(), h.worker.requests_for("b").len()), (2, 2));
    assert_eq!(repeated_warnings(&h), 0);
}

#[test]
fn a_first_failure_never_stops_a_phase() {
    let mut h = Harness::new();
    h.policy.max_attempts = 1;
    h.checker.script("tests", vec![Ok(failing("same"))]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: check_failed("tests") });
    assert_eq!(repeated_warnings(&h), 0, "it simply ran out of attempts");
}
