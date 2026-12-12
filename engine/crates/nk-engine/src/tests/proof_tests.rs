//! Tests for a check that fails the same way before and after the work: the engine asks a
//! person at once instead of spending attempts and climbing tiers on something the work cannot
//! change. Fake agents only.

use super::*;

// ---------------------------------------------------------------- helpers

/// What a heavy test binary printed when it needs hardware the workspace does not have. The
/// thread ids and the time differ from run to run, as they did in the real log.
fn audio_failure(thread: u32, seconds: &str) -> String {
    format!(
        "running 3 tests\n\
test spoken_one ... FAILED\n\
test spoken_two ... FAILED\n\
test word_error ... FAILED\n\
\n\
failures:\n\
\n\
---- spoken_one stdout ----\n\
\n\
thread 'spoken_one' ({thread}) panicked at tests/audio.rs:59:9:\n\
the listener is not built\n\
\n\
failures:\n    spoken_one\n    spoken_two\n    word_error\n\
\n\
test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in {seconds}s\n"
    )
}

/// A harness with a baseline, so the checks are run before the work.
fn recording() -> Harness {
    let mut h = Harness::new();
    h.policy.baseline = Baseline::Record;
    h
}

fn work_with(id: &str, names: &[&str]) -> PhaseSpec {
    let mut p = work(id, &[]);
    p.checks = names.iter().map(|n| check(n)).collect();
    p
}

fn notes(events: &[Event]) -> Vec<(Level, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Note { level, message } => Some((*level, message.clone())),
            _ => None,
        })
        .collect()
}

fn asks(h: &Harness) -> Vec<HumanAsk> {
    h.gate.asks.lock().unwrap().clone()
}

/// A phase `p` with checks `proof` and `suite`. `suite` fails the same way before the work and
/// after the first attempt; `proof` fails before and passes after.
fn same_failure_setup(h: &Harness) {
    h.checker.script("proof", vec![Ok(failing("not yet")), Ok(passing()), Ok(passing())]);
    h.checker.script("suite", vec![Ok(failing(&audio_failure(1, "11.7"))), Ok(failing(&audio_failure(2, "12.7")))]);
}

fn run_p(h: &Harness) -> RunSummary {
    h.run(&mission(vec![work_with("p", &["proof", "suite"])]))
}

// ---------------------------------------------------------------- the same signature stops and asks

#[test]
fn a_check_that_fails_the_same_way_before_and_after_asks_at_once_with_three_answers() {
    let h = recording().with_gate(&["stop"]);
    same_failure_setup(&h);
    let summary = run_p(&h);
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("p".into()), why: FailReason::Rejected { by: "joan".into() } });
    assert_eq!(h.worker.requests_for("p").len(), 1, "no second attempt");
    let asked = asks(&h);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].options, ["accept without it", "try again", "stop"]);
    assert_eq!(asked[0].title, "Check `suite` fails the same way with or without the work");
    let detail = &asked[0].detail;
    assert!(detail.contains("Check `suite` failed before any work was done"), "{detail}");
    assert!(detail.contains("after attempt 1"), "{detail}");
    assert!(detail.contains("failing: spoken_one, spoken_two, word_error"), "{detail}");
}

#[test]
fn the_question_comes_before_any_other_attempt_and_the_events_say_so_in_order() {
    let h = recording().with_gate(&["stop"]);
    same_failure_setup(&h);
    run_p(&h);
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:p",
            "baseline_finished:p",
            "baseline_finished:p",
            "attempt_started:p",
            "attempt_finished:p",
            "check_started:p",
            "check_finished:p",
            "check_started:p",
            "check_finished:p",
            "human_asked:p",
            "human_answered:p",
            "phase_finished:p",
            "run_finished",
        ]
    );
}

#[test]
fn a_failure_that_is_different_after_the_work_is_treated_as_before_with_no_question() {
    let h = recording().with_gate(&["stop"]);
    h.checker.script("proof", vec![Ok(failing("not yet")), Ok(passing()), Ok(passing())]);
    h.checker.script(
        "suite",
        vec![Ok(failing(&audio_failure(1, "11.7"))), Ok(failing("test other ... FAILED\n")), Ok(passing())],
    );
    let summary = run_p(&h);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(asks(&h).is_empty(), "nobody is asked: {:?}", asks(&h));
    assert_eq!(h.worker.tiers_for("p"), [Tier::Work, Tier::Think], "the ladder climbs as it always did");
}

#[test]
fn a_check_that_prints_nothing_gives_no_evidence_of_the_same_failure() {
    let h = recording().with_gate(&["stop"]);
    h.checker.script("tests", vec![Ok(failing("")), Ok(failing("")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("p", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(asks(&h).is_empty());
    assert_eq!(h.worker.requests_for("p").len(), 2);
}

#[test]
fn a_check_that_passed_at_the_baseline_and_then_fails_is_not_a_repeat() {
    let h = recording().with_gate(&["stop"]);
    h.checker.script("tests", vec![Ok(passing()), Ok(failing("broke it")), Ok(passing())]);
    let summary = h.run(&mission(vec![work("p", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(asks(&h).is_empty());
}

#[test]
fn without_a_baseline_nothing_is_compared() {
    let mut h = Harness::new().with_gate(&["stop"]);
    h.policy.baseline = Baseline::Off;
    h.checker.script("tests", vec![Ok(failing(&audio_failure(1, "1.0"))), Ok(passing())]);
    let summary = h.run(&mission(vec![work("p", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(asks(&h).is_empty());
}

// ---------------------------------------------------------------- the three answers

#[test]
fn accept_without_it_sets_the_check_aside_and_judges_the_phase_on_the_others() {
    let h = recording().with_gate(&["accept without it"]);
    same_failure_setup(&h);
    let summary = run_p(&h);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("p").len(), 1, "the work is judged again, not redone");
    assert_eq!(summary.attempts, 1);
    let log = notes(&h.events());
    let aside: Vec<&String> = log.iter().filter(|(l, m)| *l == Level::Warn && m.contains("set aside")).map(|(_, m)| m).collect();
    assert_eq!(aside.len(), 1, "{log:?}");
    assert!(aside[0].contains("check `suite` was set aside by joan"), "{}", aside[0]);
    assert!(aside[0].contains("failed the same way before any work was done"), "{}", aside[0]);
    // The other check ran again after the answer; the set-aside one did not.
    let seq = h.seq();
    let tail: Vec<&str> = seq.iter().skip_while(|s| *s != "human_answered:p").map(String::as_str).collect();
    assert_eq!(tail, ["human_answered:p", "note:p", "check_started:p", "check_finished:p", "phase_finished:p", "run_finished"]);
}

#[test]
fn a_set_aside_check_is_named_to_the_reviewer_through_the_phases_final_text() {
    let h = recording().with_gate(&["accept without it"]);
    same_failure_setup(&h);
    h.run(&mission(vec![work_with("p", &["proof", "suite"]), review("r", &["p"])]));
    let prompt = &h.worker.requests_for("r")[0].prompt;
    assert!(prompt.contains("judged without `suite` (by joan)"), "{prompt}");
}

#[test]
fn a_set_aside_check_is_not_run_again_by_the_next_attempt_of_the_phase() {
    let h = recording().with_gate(&["accept without it"]);
    // After the answer `proof` is judged again and fails, so a second attempt runs. It must not
    // run `suite`, which would fail again and ask again.
    h.checker.script("proof", vec![Ok(failing("not yet")), Ok(passing()), Ok(failing("regressed")), Ok(passing())]);
    h.checker.script("suite", vec![Ok(failing(&audio_failure(1, "11.7"))), Ok(failing(&audio_failure(2, "12.7")))]);
    let summary = run_p(&h);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("p").len(), 2);
    assert_eq!(asks(&h).len(), 1, "asked once only");
    let names: Vec<String> = h
        .events()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::CheckStarted { check, .. } if e.attempt == Some(2) => Some(check.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["proof"], "attempt 2 never runs the set-aside check");
}

#[test]
fn the_other_checks_still_have_to_pass_after_a_check_is_set_aside() {
    let h = recording().with_gate(&["accept without it"]);
    // After the answer, `proof` is judged again and fails.
    h.checker.script("proof", vec![Ok(failing("not yet")), Ok(passing()), Ok(failing("regressed"))]);
    h.checker.script("suite", vec![Ok(failing(&audio_failure(1, "11.7"))), Ok(failing(&audio_failure(2, "12.7")))]);
    let mut p = work_with("p", &["proof", "suite"]);
    p.max_attempts = Some(1);
    let summary = h.run(&mission(vec![p]));
    // One attempt only, so the phase is out of attempts: nobody left to say try again.
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("p".into()), why: FailReason::Rejected { by: "joan".into() } });
    assert_eq!(asks(&h).len(), 2);
    assert_eq!(asks(&h)[1].title, "Phase p is out of attempts");
}

#[test]
fn try_again_counts_the_attempt_and_runs_one_more_on_the_next_tier() {
    let h = recording().with_gate(&["try again"]);
    h.checker.script("proof", vec![Ok(failing("not yet")), Ok(passing()), Ok(passing())]);
    h.checker.script(
        "suite",
        vec![Ok(failing(&audio_failure(1, "11.7"))), Ok(failing(&audio_failure(2, "12.7"))), Ok(passing())],
    );
    let summary = run_p(&h);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("p"), [Tier::Work, Tier::Think]);
    assert_eq!(asks(&h).len(), 1);
}

#[test]
fn try_again_is_available_even_when_the_attempts_were_used_up() {
    let h = recording().with_gate(&["try again"]);
    h.checker.script("proof", vec![Ok(failing("not yet")), Ok(passing()), Ok(passing())]);
    h.checker.script(
        "suite",
        vec![Ok(failing(&audio_failure(1, "11.7"))), Ok(failing(&audio_failure(2, "12.7"))), Ok(passing())],
    );
    let mut p = work_with("p", &["proof", "suite"]);
    p.max_attempts = Some(1);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("p").len(), 2);
}

#[test]
fn stop_ends_the_phase_rejected_by_the_person() {
    let h = recording().with_gate(&["stop"]);
    same_failure_setup(&h);
    let summary = run_p(&h);
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("p".into()), why: FailReason::Rejected { by: "joan".into() } });
    assert_eq!(finished_outcomes(&h.events()), [("p".to_string(), PhaseOutcome::Failed { why: FailReason::Rejected { by: "joan".into() } })]);
}

#[test]
fn an_answer_in_free_text_is_a_stop() {
    let h = recording().with_gate(&["please do something else"]);
    same_failure_setup(&h);
    let summary = run_p(&h);
    assert!(matches!(summary.outcome, RunOutcome::Failed { why: FailReason::Rejected { .. }, .. }), "{:?}", summary.outcome);
}

#[test]
fn with_nobody_to_ask_the_phase_fails_at_once_with_the_check_and_no_more_attempts() {
    let h = recording();
    same_failure_setup(&h);
    let summary = run_p(&h);
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("p".into()), why: check_failed("suite") });
    assert_eq!(h.worker.requests_for("p").len(), 1);
    assert_eq!(summary.attempts, 1);
    let log = notes(&h.events());
    let stopped: Vec<&String> = log.iter().filter(|(l, m)| *l == Level::Warn && m.starts_with("stopped early")).map(|(_, m)| m).collect();
    assert_eq!(stopped.len(), 1, "{log:?}");
    assert!(stopped[0].contains("the failure repeated exactly"), "nk-stats counts a stop by this phrase: {}", stopped[0]);
    assert!(stopped[0].contains("check `suite` failed the same way before any work"), "{}", stopped[0]);
    assert!(stopped[0].contains("failing: spoken_one, spoken_two, word_error"), "{}", stopped[0]);
}

#[test]
fn a_cancel_while_the_question_is_open_ends_the_run_cancelled() {
    struct CancellingGate;
    impl HumanGate for CancellingGate {
        fn ask(&self, _run: &RunId, _ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
            cancel.cancel();
            Err(Fault::new(FaultKind::Cancelled, "cancelled"))
        }
    }
    let h = recording();
    same_failure_setup(&h);
    let sink: Arc<dyn EventSink> = h.sink.clone();
    let log = h.dir.path().join("events.jsonl");
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker: h.checker.clone(),
        gate: Some(Arc::new(CancellingGate)),
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    let summary = engine.run(&mission(vec![work_with("p", &["proof", "suite"])]), &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
}

// ---------------------------------------------------------------- it composes with what was already there

#[test]
fn the_ordinary_same_twice_rule_still_stops_two_identical_failures_that_were_new() {
    let h = recording().with_gate(&["stop"]);
    // Passing at the baseline, then the same failure twice: the old rule, not the new one.
    h.checker.script("tests", vec![Ok(passing()), Ok(failing("boom")), Ok(failing("boom"))]);
    let summary = h.run(&mission(vec![work("p", &[])]));
    assert!(matches!(summary.outcome, RunOutcome::Failed { why: FailReason::Rejected { .. }, .. }));
    assert_eq!(asks(&h)[0].title, "Phase p failed the same way twice");
}

#[test]
fn a_rework_after_review_blockers_is_judged_on_the_checks_a_person_set_aside() {
    let h = recording().with_gate(&["accept without it"]);
    same_failure_setup(&h);
    h.worker.script("r", vec![Step::says(r#"{"blockers": ["needs a test"], "warnings": []}"#), Step::says(CLEAN)]);
    let summary = h.run(&mission(vec![work_with("p", &["proof", "suite"]), review("r", &["p"])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    // `suite` would fail again if it were run (it is scripted to), and nobody is asked twice.
    assert_eq!(asks(&h).len(), 1, "{:?}", asks(&h));
    assert_eq!(h.worker.requests_for("p").len(), 2);
}

// ---------------------------------------------------------------- a run that died while the question was open

/// Runs `p` and kills the run right after its first question is written (the sink refuses the
/// next event), leaving a real partial log. The gate's answers are reset for the resumed run.
fn died_at_the_question() -> Harness {
    let build = |fail_after| {
        let mut h = Harness::build(fail_after, None, false).with_gate(&["stop"]);
        h.policy.baseline = Baseline::Record;
        same_failure_setup(&h);
        h
    };
    let dry = build(None);
    run_p(&dry);
    let at = dry.seq().iter().position(|s| s == "human_asked:p").expect("a question is asked");
    let h = build(Some(at + 1));
    let died = h.run_with(&mission(vec![work_with("p", &["proof", "suite"])]), &CancelToken::new()).unwrap_err();
    assert_eq!(died, Fault::io("disk full"));
    h.workspaces.released.lock().unwrap().clear();
    h
}

fn resume_with(h: &Harness, answers: &[&str]) -> (Outcome<RunSummary>, Vec<Event>) {
    *h.gate.answers.lock().unwrap() = answers.iter().map(|a| Ok(a.to_string())).collect();
    h.gate.asks.lock().unwrap().clear();
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let engine = h.engine(sink.clone());
    let result = engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    let all = sink.events.lock().unwrap().clone();
    (result, all[old.len()..].to_vec())
}

#[test]
fn a_restart_while_the_question_is_open_asks_it_again_with_all_three_answers() {
    let h = died_at_the_question();
    let (result, _) = resume_with(&h, &["stop"]);
    assert_eq!(result.unwrap().outcome, RunOutcome::Failed { phase: Some("p".into()), why: FailReason::Rejected { by: "joan".into() } });
    let asked = asks(&h);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].options, ["accept without it", "try again", "stop"]);
    assert_eq!(asked[0].title, "Check `suite` fails the same way with or without the work");
}

#[test]
fn accepting_after_a_restart_sets_the_check_aside_and_the_next_attempt_does_not_run_it() {
    let h = died_at_the_question();
    let (result, new) = resume_with(&h, &["accept without it"]);
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    let log = notes(&new);
    assert!(log.iter().any(|(l, m)| *l == Level::Warn && m.contains("check `suite` was set aside by joan")), "{log:?}");
    let ran: Vec<String> = new
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::CheckStarted { check, .. } => Some(check.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ran, ["proof"], "the set-aside check is not run again");
    // Round 3: a log that ends with the open question is a run that rested on it, so the attempt that was judged is judged again
    // with no worker (before: one more attempt, on the same tier).
    assert_eq!(h.worker.requests_for("p").len(), 1, "the attempt is judged again, with no new attempt");
    assert_eq!(h.worker.tiers_for("p"), [Tier::Work]);
}

#[test]
fn trying_again_after_a_restart_climbs_a_tier() {
    let h = died_at_the_question();
    let (result, _) = resume_with(&h, &["try again"]);
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("p"), [Tier::Work, Tier::Think]);
}
