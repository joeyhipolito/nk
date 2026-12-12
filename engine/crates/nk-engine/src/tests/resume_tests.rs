//! Tests for `Engine::resume`. A run is "killed" by giving its sink a limit: the sink refuses
//! every event after the chosen one, so the first run stops exactly there, leaving a real
//! partial log. A new sink seeded with that log is then handed to `resume`.

use super::*;
use std::sync::atomic::Ordering;

/// Runs `spec` on a harness made by `setup`, killed right after the `nth` (from 0) event
/// labelled `label`. A dry run of the same setup, uninterrupted, finds where that event is.
fn die_after(spec: &MissionSpec, setup: impl Fn(Harness) -> Harness, label: &str, nth: usize) -> Harness {
    let dry = setup(Harness::new());
    dry.run(spec);
    let at = dry.seq().iter().enumerate().filter(|(_, s)| s.as_str() == label).map(|(i, _)| i).nth(nth);
    let at = at.unwrap_or_else(|| panic!("no event {label} #{nth} in {:?}", dry.seq()));
    let h = setup(Harness::build(Some(at + 1), None, false));
    let died = h.run_with(spec, &CancelToken::new()).unwrap_err();
    assert_eq!(died, Fault::io("disk full"));
    assert_eq!(h.events().len(), at + 1, "the run stopped right after {label}");
    h.workspaces.released.lock().unwrap().clear();
    h
}

/// What `resume` returned, the events the dead run left, and the events resume added.
struct Resumed {
    result: Outcome<RunSummary>,
    old: Vec<Event>,
    new: Vec<Event>,
}

impl Resumed {
    fn summary(&self) -> &RunSummary {
        self.result.as_ref().unwrap()
    }
    fn new_labels(&self) -> Vec<String> {
        self.new.iter().map(label).collect()
    }
    fn all_labels(&self) -> Vec<String> {
        self.old.iter().chain(&self.new).map(label).collect()
    }
}

fn resume(h: &Harness) -> Resumed {
    resume_with(h, &CancelToken::new())
}

fn resume_with(h: &Harness, cancel: &CancelToken) -> Resumed {
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let engine = h.engine(sink.clone());
    let result = engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), cancel);
    let all = sink.events.lock().unwrap().clone();
    Resumed { result, old: old.clone(), new: all[old.len()..].to_vec() }
}

fn answers(h: &Harness, answers: &[&str]) {
    *h.gate.answers.lock().unwrap() = answers.iter().map(|a| Ok(a.to_string())).collect();
}

fn labels(events: &[Event]) -> Vec<String> {
    events.iter().map(label).collect()
}

fn asks_in(events: &[Event]) -> Vec<HumanAsk> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::HumanAsked { ask } => Some(ask.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------- the cases

#[test]
fn a_run_that_died_mid_attempt_runs_the_phase_again_from_a_fresh_attempt() {
    let spec = mission(vec![work("build", &[])]);
    let h = die_after(&spec, |h| h, "attempt_started:build", 0);
    // The dead attempt left uncommitted work behind.
    h.workspaces.changes.store(true, Ordering::SeqCst);
    let r = resume(&h);

    assert_eq!(r.summary().outcome, RunOutcome::Accepted);
    assert_eq!(
        labels(&r.old),
        ["run_started", "workspace_ready", "phase_started:build", "attempt_started:build"]
    );
    assert_eq!(
        r.new_labels(),
        [
            "note",
            "change_recorded:build",
            "attempt_started:build",
            "attempt_finished:build",
            "change_recorded:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    assert!(
        matches!(&r.new[0].kind, EventKind::Note { level: Level::Warn, message } if message == "resumed after interruption")
    );
    assert_eq!(r.new[0].seq, r.old.len() as u64 + 1, "the log carries on without a gap");
    assert_eq!(r.all_labels().iter().filter(|l| *l == "run_started").count(), 1, "never a second RunStarted");
    assert_eq!(r.all_labels().iter().filter(|l| *l == "phase_started:build").count(), 1);

    let started = &r.new[2];
    assert_eq!(started.attempt, Some(2), "numbered after the highest attempt seen");
    let request = &h.worker.requests_for("build")[1];
    assert_eq!((request.attempt, request.tier), (2, Tier::Work));
    assert!(request.prompt.contains("interrupted"));
    assert!(request.prompt.contains("What failed last time"));

    // Attempts and cost cover the whole run; the dead attempt never finished, so no cost.
    assert_eq!(r.summary().attempts, 2);
    assert_eq!(r.summary().cost_usd, None);
    assert_eq!(*h.workspaces.released.lock().unwrap(), [false]);
}

#[test]
fn a_run_that_died_between_phases_keeps_the_finished_phase_and_runs_the_next() {
    let spec = mission(vec![work("plan", &[]), work("build", &["plan"])]);
    let h = die_after(
        &spec,
        |h| {
            h.worker.script("plan", vec![Step::says("the plan is X")]);
            h
        },
        "phase_finished:plan",
        0,
    );
    let r = resume(&h);

    assert_eq!(r.summary().outcome, RunOutcome::Accepted);
    assert_eq!(
        r.new_labels(),
        [
            "note",
            "phase_started:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    assert_eq!(h.worker.requests_for("plan").len(), 1, "plan is not run again");
    let prompt = &h.worker.requests_for("build")[0].prompt;
    assert!(prompt.contains("the plan is X"), "what plan said is rebuilt from the log: {prompt}");
    assert!(!prompt.contains("interrupted"), "a phase that never started is not an interruption");
    assert_eq!(h.worker.requests_for("build")[0].attempt, 1);
    assert_eq!(r.summary().attempts, 2);
    assert_eq!(r.summary().cost_usd, Some(1.0), "old and new attempts both count");
}

#[test]
fn a_failed_phase_stays_failed_its_dependents_skip_and_independent_phases_run() {
    let mut a = work("a", &[]);
    a.max_attempts = Some(1);
    let spec = mission(vec![a, work("b", &["a"]), work("c", &[])]);
    let h = die_after(
        &spec,
        |h| {
            h.checker.script("tests", vec![Ok(failing("broken"))]);
            h
        },
        "phase_finished:a",
        0,
    );
    let r = resume(&h);

    assert_eq!(r.summary().outcome, RunOutcome::Failed { phase: Some("a".into()), why: check_failed("tests") });
    assert_eq!(
        r.new_labels(),
        [
            "note",
            "phase_skipped:b",
            "phase_started:c",
            "attempt_started:c",
            "attempt_finished:c",
            "check_started:c",
            "check_finished:c",
            "phase_finished:c",
            "run_finished",
        ]
    );
    assert_eq!(h.worker.requests_for("a").len(), 1);
}

#[test]
fn a_run_that_died_waiting_for_a_person_asks_again_with_a_new_id_and_carries_on_on_try_again() {
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    let spec = mission(vec![p]);
    let setup = |h: Harness| {
        h.checker.script("tests", vec![Ok(failing("nope"))]);
        h.with_gate(&["try again"])
    };
    let h = die_after(&spec, setup, "human_asked:build", 0);
    answers(&h, &["try again"]);
    let r = resume(&h);

    assert_eq!(r.summary().outcome, RunOutcome::Accepted);
    assert_eq!(
        r.new_labels(),
        [
            "note",
            "human_asked:build",
            "human_answered:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
            "run_finished",
        ]
    );
    let (before, again) = (asks_in(&r.old), asks_in(&r.new));
    assert_eq!(before[0].ask_id, "ask-1");
    assert_eq!(again[0].ask_id, "ask-2", "a new ask id");
    assert_eq!((again[0].title.as_str(), &again[0].options), (before[0].title.as_str(), &before[0].options));
    let request = &h.worker.requests_for("build")[1];
    assert_eq!(request.attempt, 2);
    assert_eq!(request.tier, Tier::Think, "the attempt after a failed one climbs, as it would have");
    assert!(request.prompt.contains("asked for another try"));
    assert!(request.prompt.contains("nope"), "what failed is still told to the worker");
    assert_eq!(r.summary().attempts, 2);
    assert_eq!(r.summary().cost_usd, Some(1.0));
}

#[test]
fn a_question_asked_again_after_a_restart_can_be_answered_stop() {
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    let spec = mission(vec![p]);
    let setup = |h: Harness| {
        h.checker.script("tests", vec![Ok(failing("nope"))]);
        h.with_gate(&["try again"])
    };
    let h = die_after(&spec, setup, "human_asked:build", 0);
    answers(&h, &["stop"]);
    let r = resume(&h);
    assert_eq!(
        r.summary().outcome,
        RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Rejected { by: "joan".into() } }
    );
    assert_eq!(h.worker.requests_for("build").len(), 1, "no new attempt after stop");
}

#[test]
fn a_run_that_died_waiting_cannot_carry_on_when_there_is_no_one_to_ask_now() {
    let mut p = work("build", &[]);
    p.max_attempts = Some(1);
    let spec = mission(vec![p]);
    let setup = |h: Harness| {
        h.checker.script("tests", vec![Ok(failing("nope"))]);
        h.with_gate(&["try again"])
    };
    let mut h = die_after(&spec, setup, "human_asked:build", 0);
    h.with_gate = false;
    let r = resume(&h);
    let outcome = &r.summary().outcome;
    assert!(
        matches!(outcome, RunOutcome::Failed { phase: Some(p), why: FailReason::Internal { detail } }
            if p.as_str() == "build" && detail.contains("waiting for a person")),
        "{outcome:?}"
    );
    assert_eq!(h.worker.requests_for("build").len(), 1);
}

#[test]
fn a_review_that_died_waiting_to_accept_blockers_asks_again_and_a_person_can_accept() {
    let setup = |mut h: Harness| {
        h.policy.review_rounds = 0;
        h.worker.script("review", vec![Step::verdict(BLOCKED)]);
        h.with_gate(&["accept anyway"])
    };
    let h = die_after(&build_and_review(), setup, "human_asked:review", 0);
    answers(&h, &["accept anyway"]);
    let r = resume(&h);

    assert_eq!(r.summary().outcome, RunOutcome::Accepted);
    assert_eq!(
        r.new_labels(),
        ["note", "human_asked:review", "human_answered:review", "note:review", "phase_finished:review", "run_finished"]
    );
    assert_eq!(h.worker.requests_for("review").len(), 1, "the review is not run again");
    assert_eq!(asks_in(&r.new)[0].options, ["accept anyway", "stop"]);
    assert_eq!(asks_in(&r.new)[0].ask_id, "ask-2");
}

#[test]
fn a_review_that_died_waiting_fails_closed_with_its_blockers_when_there_is_no_one_to_ask_now() {
    let setup = |mut h: Harness| {
        h.policy.review_rounds = 0;
        h.worker.script("review", vec![Step::verdict(BLOCKED)]);
        h.with_gate(&["accept anyway"])
    };
    let mut h = die_after(&build_and_review(), setup, "human_asked:review", 0);
    h.with_gate = false;
    let r = resume(&h);
    assert_eq!(
        r.summary().outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["missing tests"]) }
    );
}

#[test]
fn a_run_that_died_during_a_review_rework_carries_the_rework_on_with_the_blockers_then_reviews_again() {
    let setup = |h: Harness| {
        h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
        h
    };
    // The second start of build is the rework; the run died right after it started.
    let h = die_after(&build_and_review(), setup, "phase_started:build", 1);
    h.worker.script("review", vec![Step::verdict(CLEAN)]);
    let r = resume(&h);

    assert_eq!(r.summary().outcome, RunOutcome::Accepted);
    assert_eq!(
        r.new_labels(),
        [
            "note",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
            "attempt_started:review",
            "attempt_finished:review",
            "review_finished:review",
            "phase_finished:review",
            "run_finished",
        ]
    );
    assert_eq!(r.all_labels().iter().filter(|l| *l == "phase_started:build").count(), 2, "no extra phase_started");
    let rework = &h.worker.requests_for("build")[1];
    assert_eq!(rework.attempt, 2);
    assert_eq!(rework.tier, Tier::Work, "the rework keeps the tier the work passed on");
    assert!(rework.prompt.contains("missing tests"), "it still knows what the review found");
    assert!(rework.prompt.contains("interrupted"));
    assert_eq!(r.new[1].attempt, Some(2));
    assert_eq!(r.new[6].attempt, Some(2), "the second review is attempt 2 of the review phase");
    assert!(h.worker.requests_for("review")[1].prompt.contains("interrupted"));
    assert_eq!(r.summary().attempts, 4);
    assert_eq!(r.summary().cost_usd, Some(2.0));
}

#[test]
fn a_run_that_died_just_after_a_rework_finished_goes_straight_to_the_review() {
    let setup = |h: Harness| {
        h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
        h
    };
    let h = die_after(&build_and_review(), setup, "phase_finished:build", 1);
    h.worker.script("review", vec![Step::verdict(CLEAN)]);
    let r = resume(&h);

    assert_eq!(r.summary().outcome, RunOutcome::Accepted);
    assert_eq!(
        r.new_labels(),
        [
            "note",
            "attempt_started:review",
            "attempt_finished:review",
            "review_finished:review",
            "phase_finished:review",
            "run_finished",
        ]
    );
    assert_eq!(h.worker.requests_for("build").len(), 2, "the reworked build is not run again");
}

#[test]
fn a_run_that_died_during_a_review_runs_the_review_again_from_a_fresh_attempt() {
    let h = die_after(&build_and_review(), |h| h, "attempt_started:review", 0);
    h.worker.script("review", vec![Step::verdict(CLEAN)]);
    let r = resume(&h);

    assert_eq!(r.summary().outcome, RunOutcome::Accepted);
    assert_eq!(
        r.new_labels(),
        [
            "note",
            "attempt_started:review",
            "attempt_finished:review",
            "review_finished:review",
            "phase_finished:review",
            "run_finished",
        ]
    );
    assert_eq!(r.new[1].attempt, Some(2));
    assert!(h.worker.requests_for("review")[1].prompt.contains("interrupted"));
    assert_eq!(r.summary().cost_usd, None, "the dead review attempt never finished");
}

#[test]
fn a_run_that_died_before_its_workspace_was_ready_makes_one_and_carries_on() {
    let spec = mission(vec![work("build", &[])]);
    let h = die_after(&spec, |h| h, "run_started", 0);
    let r = resume(&h);
    assert_eq!(r.summary().outcome, RunOutcome::Accepted);
    assert_eq!(&r.new_labels()[..3], ["note", "workspace_ready", "phase_started:build"]);
    assert_eq!(r.all_labels().iter().filter(|l| *l == "run_started").count(), 1);
}

#[test]
fn a_run_that_already_finished_is_refused_and_nothing_is_written() {
    let h = Harness::new();
    let finished = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(finished.outcome, RunOutcome::Accepted);
    let r = resume(&h);
    let fault = r.result.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("already finished"), "{fault}");
    assert!(r.new.is_empty(), "no events were written");
    assert_eq!(h.worker.requests_for("build").len(), 1);
}

#[test]
fn events_with_no_run_in_them_are_refused() {
    let h = Harness::new();
    let sink = Arc::new(Recorder { events: Mutex::default(), fail_after: None });
    let result = h.engine(sink.clone()).resume(&[], sink.clone(), "x.jsonl".into(), &CancelToken::new());
    assert_eq!(result.unwrap_err().kind, FaultKind::Invalid);
    assert!(sink.events.lock().unwrap().is_empty());
}

#[test]
fn a_run_whose_workspace_is_gone_fails_with_internal_and_says_so() {
    let spec = mission(vec![work("build", &[])]);
    let h = die_after(&spec, |h| h, "attempt_started:build", 0);
    // The run's workspace is an empty folder in this harness; take it away.
    std::fs::remove_dir(h.dir.path()).unwrap();
    let r = resume(&h);

    let summary = r.summary();
    assert!(
        matches!(&summary.outcome, RunOutcome::Failed { phase: None, why: FailReason::Internal { detail } }
            if detail.contains("no longer exists")),
        "{:?}",
        summary.outcome
    );
    assert_eq!(r.new_labels(), ["note", "note", "run_finished"]);
    assert!(matches!(&r.new[1].kind, EventKind::Note { level: Level::Error, message } if message.contains("no longer exists")));
    assert_eq!(h.worker.requests_for("build").len(), 1, "nothing was run");
    assert!(h.workspaces.released.lock().unwrap().is_empty());
    assert_eq!(summary.attempts, 1, "the old attempt still counts");
}

#[test]
fn a_run_stopped_while_it_was_down_ends_as_cancelled_even_when_its_workspace_is_gone() {
    let spec = mission(vec![work("build", &[])]);
    let h = die_after(&spec, |h| h, "attempt_started:build", 0);
    std::fs::remove_dir(h.dir.path()).unwrap();
    let cancel = CancelToken::new();
    cancel.cancel_by("@joan in Nanika");
    let r = resume_with(&h, &cancel);

    let summary = r.summary();
    assert_eq!(summary.outcome, RunOutcome::Cancelled, "a stop is not turned into a failure");
    assert_eq!(r.new_labels(), ["note", "cancel_requested", "run_finished"]);
    assert!(matches!(&r.new[1].kind, EventKind::CancelRequested { by } if by == "@joan in Nanika"));
    assert_eq!(h.worker.requests_for("build").len(), 1, "nothing was run");
}

#[test]
fn a_run_stopped_while_it_was_down_runs_nothing_more_and_says_who_once() {
    let spec = mission(vec![work("build", &[])]);
    let h = die_after(&spec, |h| h, "attempt_started:build", 0);
    let cancel = CancelToken::new();
    cancel.cancel_by("@joan in Nanika");
    let r = resume_with(&h, &cancel);

    assert_eq!(r.summary().outcome, RunOutcome::Cancelled);
    assert_eq!(h.worker.requests_for("build").len(), 1, "nothing was run again");
    let labels = r.new_labels();
    assert_eq!(labels.last().map(String::as_str), Some("run_finished"), "{labels:?}");
    assert_eq!(labels.iter().filter(|label| label.as_str() == "cancel_requested").count(), 1, "{labels:?}");
    assert_eq!(labels[labels.len() - 2], "cancel_requested", "who asked is said just before the end: {labels:?}");
    assert_eq!(h.workspaces.released.lock().unwrap().len(), 1, "its workspace is released");
}

#[test]
fn restoring_counts_attempts_and_cost_over_the_whole_log() {
    // A finished phase with a known cost, then a second phase killed mid-attempt.
    let spec = mission(vec![work("a", &[]), work("b", &["a"])]);
    let h = die_after(&spec, |h| h, "phase_finished:a", 0);
    let restored = crate::resume::restore(&h.events(), 3).unwrap();
    assert_eq!((restored.tally.attempts, restored.tally.missing, restored.tally.total), (1, false, 0.5));
    assert!(restored.done.contains(&PhaseId::from("a")) && restored.open.is_empty());
    assert_eq!(restored.texts, [(PhaseId::from("a"), "done".to_string())]);
    assert_eq!(restored.last_tier.get(&PhaseId::from("a")), Some(&Tier::Work));
    assert_eq!(restored.asks, 0);
}
