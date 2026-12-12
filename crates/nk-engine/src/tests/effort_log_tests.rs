//! The effort of each attempt is written in the log, and a reviewer has an effort of its own.
//!
//! The engine does not pass the argument to the program (`nk-worker` does, from its configuration); it writes down, for each
//! attempt it starts, the word the program is given, and it hands a review phase to the worker made for reviewers when it
//! has one. These tests use fake workers, so what they pin is the record and the choice of worker.

use super::cost_switch_tests::base_policy;
use super::*;

fn with(cost: CostSwitches) -> Policy {
    Policy { cost, ..base_policy() }
}

/// `(phase, attempt, effort)` of every attempt that started, in order.
fn efforts(h: &Harness) -> Vec<(String, u32, Option<String>)> {
    h.events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::AttemptStarted { effort, .. } => Some((e.phase.unwrap().to_string(), e.attempt.unwrap(), effort)),
            _ => None,
        })
        .collect()
}

fn some(word: &str) -> Option<String> {
    Some(word.to_string())
}

/// Runs `spec` with a worker made for reviewers; returns the harness and that worker.
fn run_with_review_worker(policy: Policy, spec: &MissionSpec, review_steps: Vec<Step>) -> (Harness, Arc<ScriptWorker>) {
    let mut h = Harness::new();
    h.policy = policy;
    let reviewers: Arc<ScriptWorker> = Arc::default();
    reviewers.script("review", review_steps);
    let engine = h.engine(h.sink.clone()).with_review_worker(reviewers.clone());
    let summary = engine.run(spec, &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Accepted, "{:?}", h.seq());
    (h, reviewers)
}

#[test]
fn a_writers_attempt_and_a_reviewers_record_the_effort_each_was_started_with() {
    let cost = CostSwitches { effort: "low", review_effort: "medium", ..CostSwitches::default() };
    let (h, _) = run_with_review_worker(with(cost), &build_and_review(), vec![Step::says(CLEAN)]);
    assert_eq!(efforts(&h), [("build".into(), 1, some("low")), ("review".into(), 1, some("medium"))]);
}

#[test]
fn with_effort_low_alone_the_reviewer_records_no_effort() {
    let cost = CostSwitches { effort: "low", ..CostSwitches::default() };
    let (h, _) = run_with_review_worker(with(cost), &build_and_review(), vec![Step::says(CLEAN)]);
    assert_eq!(efforts(&h), [("build".into(), 1, some("low")), ("review".into(), 1, None)]);
}

#[test]
fn with_review_effort_alone_a_writer_records_no_effort() {
    let cost = CostSwitches { review_effort: "high", ..CostSwitches::default() };
    let (h, _) = run_with_review_worker(with(cost), &build_and_review(), vec![Step::says(CLEAN)]);
    assert_eq!(efforts(&h), [("build".into(), 1, None), ("review".into(), 1, some("high"))]);
}

#[test]
fn an_attempt_started_at_the_default_has_no_effort_key_in_its_written_line() {
    let mut h = Harness::new();
    h.policy = base_policy();
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
    let lines: Vec<String> = h
        .events()
        .iter()
        .filter(|e| matches!(e.kind, EventKind::AttemptStarted { .. }))
        .map(|e| serde_json::to_string(e).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    for line in lines {
        assert!(!line.contains("effort"), "{line}");
    }
}

#[test]
fn a_writers_attempt_started_with_effort_low_has_it_in_its_written_line() {
    let mut h = Harness::new();
    h.policy = with(CostSwitches { effort: "low", ..CostSwitches::default() });
    assert_eq!(h.run(&mission(vec![work("build", &[])])).outcome, RunOutcome::Accepted);
    let line = h
        .events()
        .iter()
        .find(|e| matches!(e.kind, EventKind::AttemptStarted { .. }))
        .map(|e| serde_json::to_string(e).unwrap())
        .unwrap();
    assert!(line.contains("\"effort\":\"low\""), "{line}");
}

#[test]
fn a_retry_and_a_fix_round_are_writers_and_every_review_round_is_the_reviewers() {
    // The first review blocks, so the build is done again as a fix round; the second review is clean.
    let cost = CostSwitches { effort: "low", review_effort: "high", ..CostSwitches::default() };
    let (h, reviewers) = run_with_review_worker(with(cost), &build_and_review(), vec![Step::says(BLOCKED), Step::says(CLEAN)]);
    let started = efforts(&h);
    let phases: Vec<&str> = started.iter().map(|(p, _, _)| p.as_str()).collect();
    assert_eq!(phases, ["build", "review", "build", "review"], "{started:?}");
    let words: Vec<Option<String>> = started.into_iter().map(|(_, _, e)| e).collect();
    assert_eq!(words, [some("low"), some("high"), some("low"), some("high")]);
    // And the programs: the writers' worker ran both builds, the reviewers' worker ran both reviews and nothing else.
    assert_eq!(h.worker.requests_for("build").len(), 2);
    assert!(h.worker.requests_for("review").is_empty(), "no review went to the writers' worker");
    assert_eq!(reviewers.requests_for("review").len(), 2);
    assert!(reviewers.requests_for("build").is_empty(), "no build went to the reviewers' worker");
}

#[test]
fn without_a_worker_for_reviewers_the_one_worker_runs_every_phase_and_the_record_says_the_writers_effort() {
    let mut h = Harness::new();
    h.policy = with(CostSwitches { effort: "low", review_effort: "medium", ..CostSwitches::default() });
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("review").len(), 1);
    // W1: the one worker runs the review with the writers' effort, and that is the word the log holds.
    assert_eq!(efforts(&h), [("build".into(), 1, some("low")), ("review".into(), 1, some("low"))], "the record follows the worker that ran");
}

#[test]
fn a_codex_attempt_records_no_effort_whatever_is_set() {
    let mut spec = build_and_review();
    for phase in &mut spec.phases {
        phase.runtime = Some(nk_core::Runtime::Codex);
    }
    let mut h = Harness::new();
    h.policy = with(CostSwitches { effort: "high", review_effort: "high", ..CostSwitches::default() });
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert_eq!(h.run(&spec).outcome, RunOutcome::Accepted);
    assert_eq!(efforts(&h), [("build".into(), 1, None), ("review".into(), 1, None)]);
}

#[test]
fn the_start_note_always_names_the_review_effort_once_a_switch_is_used() {
    let mut h = Harness::new();
    h.policy = with(CostSwitches { terse: true, review_effort: "low", ..CostSwitches::default() });
    h.run(&mission(vec![work("build", &[])]));
    let said = h
        .events()
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::Note { message, .. } if message.starts_with(COST_NOTE) => Some(message),
            _ => None,
        })
        .unwrap();
    assert_eq!(said, "cost switches: terse on, lean-code off, effort default, carry-chars 1500, resume-retry off, review-effort low");
}

#[test]
fn a_run_this_build_starts_marks_its_start_as_recording_the_effort_and_a_resume_writes_no_second_start() {
    let mut h = Harness::new();
    h.policy = base_policy();
    assert_eq!(h.run(&mission(vec![work("build", &[])])).outcome, RunOutcome::Accepted);
    let started: Vec<bool> = h
        .events()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::RunStarted { effort_recorded, .. } => Some(*effort_recorded),
            _ => None,
        })
        .collect();
    assert_eq!(started, [true], "even at the defaults: an attempt with no effort then means the program's default");
    let line = h.events().iter().find(|e| matches!(e.kind, EventKind::RunStarted { .. })).map(|e| serde_json::to_string(e).unwrap()).unwrap();
    assert!(line.contains("\"effort_recorded\":true"), "{line}");
}

#[test]
fn a_carried_on_run_says_when_the_reviewers_effort_went_back_to_the_default_and_when_it_was_set() {
    use super::cost_switch_effect_tests::{carried_on_under, died_under, differing_lines};
    // B1: started with `review-effort high`, carried on with nothing given.
    let mut h = died_under(CostSwitches { review_effort: "high", ..CostSwitches::default() });
    let said = differing_lines(&carried_on_under(&mut h, CostSwitches::default()));
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("review-effort: high -> default"), "{said:?}");
    // The other way: started at the defaults, carried on with a review effort.
    let mut h = died_under(CostSwitches::default());
    let said = differing_lines(&carried_on_under(&mut h, CostSwitches { review_effort: "medium", ..CostSwitches::default() }));
    assert!(said.len() == 1 && said[0].contains("review-effort: default -> medium"), "{said:?}");
    // The same value says nothing.
    let mut h = died_under(CostSwitches { review_effort: "high", ..CostSwitches::default() });
    assert!(differing_lines(&carried_on_under(&mut h, CostSwitches { review_effort: "high", ..CostSwitches::default() })).is_empty());
}

#[test]
fn a_carried_on_run_hands_its_review_to_the_reviewers_worker_and_not_to_the_writers() {
    // The review's attempt starts and the run dies before it is written down; the carry-on must run the review on the
    // reviewers' worker (a `resume_mission` that passed no review worker would send it to the writers').
    let spec = build_and_review();
    let cost = CostSwitches { effort: "low", review_effort: "medium", ..CostSwitches::default() };
    let mut dry = Harness::new();
    dry.policy = with(cost);
    dry.worker.script("review", vec![Step::says(CLEAN)]);
    dry.run(&spec);
    let at = dry.seq().iter().position(|s| s == "attempt_started:review").expect("a review attempt");
    let mut h = Harness::build(Some(at + 1), None, false);
    h.policy = with(cost);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert!(h.run_with(&spec, &CancelToken::new()).is_err());
    assert_eq!(h.worker.requests_for("review").len(), 1, "the first run had no reviewers' worker");

    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let reviewers: Arc<ScriptWorker> = Arc::default();
    reviewers.script("review", vec![Step::says(CLEAN)]);
    let engine = h.engine(sink.clone()).with_review_worker(reviewers.clone());
    let summary = engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(reviewers.requests_for("review").len(), 1, "the carried-on review ran on the reviewers' worker");
    assert_eq!(h.worker.requests_for("review").len(), 1, "and not on the writers': still only the first run's");
    let all = sink.events.lock().unwrap().clone();
    let carried: Vec<Option<String>> = all[old.len()..]
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AttemptStarted { effort, .. } => Some(effort.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(carried, [some("medium")], "and its record says the reviewers' effort");
}
