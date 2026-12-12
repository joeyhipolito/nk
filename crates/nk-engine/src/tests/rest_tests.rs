//! A run can be asked to rest (`CancelToken::rest`). The engine looks at the request at
//! its boundaries only: before a phase, before the checks that come before any work, before an
//! attempt and before a review round. A run that rests writes nothing that says it finished, keeps
//! its workspace, and a later resume starts with the step that was about to start.
//!
//! The request is made by a sink that asks for the rest right after one chosen event is written,
//! which puts it exactly between two steps, or in the middle of one.

use super::*;

/// Writes through to the recorder, asks the token for a rest after the event named `rest_on`
/// (`type` or `type:phase`) and takes the request back after the one named `wake_on`.
struct Resting {
    inner: Arc<Recorder>,
    token: CancelToken,
    rest_on: Option<&'static str>,
    wake_on: Option<&'static str>,
}

impl EventSink for Resting {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let event = self.inner.emit(phase, attempt, kind)?;
        let name = label(&event);
        if self.rest_on == Some(name.as_str()) {
            self.token.rest();
        }
        if self.wake_on == Some(name.as_str()) {
            self.token.wake();
        }
        Ok(event)
    }
}

/// Runs `spec` with a rest asked right after the event `rest_on`.
fn run_resting(h: &Harness, spec: &MissionSpec, rest_on: &'static str) -> RunSummary {
    let token = CancelToken::new();
    let sink = Arc::new(Resting { inner: h.sink.clone(), token: token.clone(), rest_on: Some(rest_on), wake_on: None });
    h.engine(sink).run(spec, &token).unwrap()
}

/// What a resume of the log the first run left wrote, and what it returned.
struct Carried {
    result: Outcome<RunSummary>,
    old: Vec<Event>,
    new: Vec<Event>,
}

fn carry_on(h: &Harness) -> Carried {
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let engine = h.engine(sink.clone());
    let result = engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    let all = sink.events.lock().unwrap().clone();
    Carried { result, old: old.clone(), new: all[old.len()..].to_vec() }
}

fn names(events: &[Event]) -> Vec<String> {
    events.iter().map(label).collect()
}

fn count(events: &[Event], what: &str) -> usize {
    events.iter().filter(|e| label(e) == what).count()
}

fn rest_note(event: &Event) -> bool {
    matches!(&event.kind, EventKind::Note { message, .. } if message == REST_NOTE)
}

/// The run left as a rest leaves it: no end, nothing released, the rest note last.
fn assert_rested(h: &Harness, summary: &RunSummary) {
    assert_eq!(summary.outcome, RunOutcome::Cancelled, "a run that rested says Cancelled to its caller");
    let events = h.events();
    assert_eq!(count(&events, "run_finished"), 0, "nothing says the run finished: {:?}", names(&events));
    assert!(events.last().is_some_and(rest_note), "the log ends with the rest note: {:?}", names(&events));
    assert!(h.workspaces.released.lock().unwrap().is_empty(), "the workspace is kept");
    assert!(!events.iter().any(|e| matches!(e.kind, EventKind::CancelRequested { .. })), "a rest is no cancel");
}

#[test]
fn a_rest_asked_before_the_run_starts_stops_it_before_its_first_phase_and_a_resume_runs_everything() {
    let h = Harness::new();
    let spec = mission(vec![work("one", &[]), work("two", &["one"])]);
    let token = CancelToken::new();
    token.rest();
    let summary = h.engine(h.sink.clone()).run(&spec, &token).unwrap();
    assert_rested(&h, &summary);
    assert_eq!(names(&h.events()), ["run_started", "workspace_ready", "note"], "no phase was started");
    assert!(h.worker.requests_for("one").is_empty());

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(count(&carried.old, "run_started") + count(&carried.new, "run_started"), 1, "never a second RunStarted");
    assert_eq!(h.worker.requests_for("one").len(), 1);
    assert_eq!(h.worker.requests_for("two").len(), 1);
    assert!(matches!(&carried.new[0].kind, EventKind::Note { message, .. } if message == "resumed after a rest"), "{:?}", carried.new[0]);
}

#[test]
fn a_rest_asked_while_a_phase_runs_lets_it_finish_and_stops_the_run_before_the_next_phase() {
    let h = Harness::new();
    let spec = mission(vec![work("one", &[]), work("two", &["one"])]);
    // Asked while the first attempt is in progress: the attempt, its change and its checks are recorded.
    let summary = run_resting(&h, &spec, "attempt_started:one");
    assert_rested(&h, &summary);
    let events = h.events();
    assert_eq!(count(&events, "attempt_finished:one"), 1, "the step in progress finished");
    assert_eq!(count(&events, "check_finished:one"), 1, "and its checks ran");
    assert_eq!(finished_outcomes(&events), [("one".to_string(), PhaseOutcome::Passed)], "and the phase was recorded");
    assert_eq!(count(&events, "phase_started:two"), 0, "the second phase was not started");
    assert!(h.worker.requests_for("two").is_empty());

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("one").len(), 1, "a phase that was recorded is not run again");
    assert_eq!(h.worker.requests_for("two").len(), 1);
    assert_eq!(count(&carried.new, "phase_started:one"), 0);
    assert_eq!(count(&carried.new, "phase_started:two"), 1);
    assert_eq!(count(&carried.new, "run_finished"), 1);
}

#[test]
fn a_run_whose_last_step_passes_while_a_rest_is_asked_simply_finishes() {
    let h = Harness::new();
    let summary = run_resting(&h, &mission(vec![work("only", &[])]), "attempt_started:only");
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let events = h.events();
    assert_eq!(count(&events, "run_finished"), 1);
    assert!(!events.iter().any(rest_note), "nothing rested: there was no next step");
    assert_eq!(*h.workspaces.released.lock().unwrap(), [false], "and the workspace was released as usual");
}

#[test]
fn a_rest_asked_after_a_failed_attempt_stops_before_the_next_one_and_the_resume_climbs_a_tier_without_saying_interrupted() {
    let h = Harness::new();
    h.checker.script("tests", vec![Ok(failing("1 failed"))]);
    let spec = mission(vec![work("build", &[])]);
    let summary = run_resting(&h, &spec, "check_finished:build");
    assert_rested(&h, &summary);
    let events = h.events();
    assert_eq!(count(&events, "attempt_started:build"), 1, "the second attempt did not start");
    assert_eq!(count(&events, "phase_finished:build"), 0, "the phase is still open");
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work]);

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    let requests = h.worker.requests_for("build");
    assert_eq!(requests.len(), 2);
    assert_eq!((requests[1].attempt, requests[1].tier), (2, Tier::Think), "the attempt that was about to start, one tier up");
    assert!(!requests[1].prompt.contains("interrupted"), "nothing was interrupted: {}", requests[1].prompt);
    assert_eq!(count(&carried.new, "phase_started:build"), 0, "the phase is carried on, not started again");
}

#[test]
fn a_rest_asked_before_the_first_attempt_of_a_phase_with_no_baseline_starts_it_on_the_same_tier() {
    let h = Harness::new();
    let spec = mission(vec![work("one", &[]), work("two", &["one"])]);
    // Asked right after the second phase starts: the next thing is its first attempt.
    let summary = run_resting(&h, &spec, "phase_started:two");
    assert_rested(&h, &summary);
    assert_eq!(count(&h.events(), "attempt_started:two"), 0);

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    let requests = h.worker.requests_for("two");
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].attempt, requests[0].tier), (1, Tier::Work));
    assert!(!requests[0].prompt.contains("interrupted"), "{}", requests[0].prompt);
}

#[test]
fn a_rest_asked_before_the_checks_that_come_before_any_work_stops_there_and_the_resume_takes_the_baseline() {
    let mut h = Harness::new();
    h.policy.baseline = Baseline::Record;
    let spec = mission(vec![work("build", &[])]);
    let summary = run_resting(&h, &spec, "phase_started:build");
    assert_rested(&h, &summary);
    let events = h.events();
    assert_eq!(count(&events, "baseline_finished:build"), 0, "no check was run before the work");
    assert_eq!(count(&events, "check_started:build"), 0);
    assert!(h.worker.requests_for("build").is_empty());

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(count(&carried.new, "baseline_finished:build"), 1, "the baseline is taken by the resume");
    assert_eq!(h.worker.requests_for("build").len(), 1);
}

#[test]
fn a_rest_asked_before_a_review_round_stops_there_and_the_resume_runs_the_review_without_saying_interrupted() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(CLEAN)]);
    let summary = run_resting(&h, &build_and_review(), "phase_started:review");
    assert_rested(&h, &summary);
    assert!(h.worker.requests_for("review").is_empty(), "the reviewer was not started");
    assert_eq!(count(&h.events(), "phase_finished:review"), 0);

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    let requests = h.worker.requests_for("review");
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].prompt.contains("interrupted"), "{}", requests[0].prompt);
    assert_eq!(h.worker.requests_for("build").len(), 1, "the work that was accepted is not done again");
}

#[test]
fn a_rest_asked_when_a_review_sends_the_work_back_stops_before_the_rework_and_the_resume_reworks_with_the_blockers() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    let summary = run_resting(&h, &build_and_review(), "review_finished:review");
    assert_rested(&h, &summary);
    assert_eq!(h.worker.requests_for("build").len(), 1, "the rework did not start");

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    let builds = h.worker.requests_for("build");
    assert_eq!(builds.len(), 2, "the rework ran after the resume");
    assert!(builds[1].prompt.contains("missing tests"), "with the reviewer's blockers: {}", builds[1].prompt);
    assert_eq!(h.worker.requests_for("review").len(), 2);
    assert_eq!(count(&carried.new, "run_finished"), 1);
}

#[test]
fn a_rest_asked_when_a_person_answers_try_again_stops_before_the_attempt_that_answer_leads_to() {
    let mut h = Harness::new().with_gate(&["try again"]);
    h.policy.max_attempts = 1;
    h.checker.script("tests", vec![Ok(failing("1 failed"))]);
    let spec = mission(vec![work("build", &[])]);
    let summary = run_resting(&h, &spec, "human_answered:build");
    assert_rested(&h, &summary);
    assert_eq!(h.worker.requests_for("build").len(), 1, "no attempt followed the answer");
    assert_eq!(count(&h.events(), "human_answered:build"), 1, "the answer itself is recorded");

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("build").len(), 2);
    assert_eq!(count(&carried.new, "attempt_started:build"), 1, "the attempt the answer led to ran after the resume");
    assert_eq!(count(&carried.new, "human_asked:build"), 0, "the answered question is not asked again");
    assert_eq!(h.gate.asks.lock().unwrap().len(), 1, "and not lost: one question, one answer, one more attempt");
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Think], "the answer's attempt is one tier up, as it would have been");
}

#[test]
fn a_rest_that_is_taken_back_before_the_next_boundary_changes_nothing() {
    let h = Harness::new();
    let spec = mission(vec![work("one", &[]), work("two", &["one"])]);
    let token = CancelToken::new();
    let sink = Arc::new(Resting { inner: h.sink.clone(), token: token.clone(), rest_on: Some("attempt_started:one"), wake_on: Some("attempt_finished:one") });
    let summary = h.engine(sink).run(&spec, &token).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(!h.events().iter().any(rest_note));
    assert_eq!(count(&h.events(), "run_finished"), 1);
}

#[test]
fn a_cancel_wins_over_a_rest_and_ends_the_run_as_cancelled_in_the_log() {
    let h = Harness::new();
    let token = CancelToken::new();
    token.rest();
    token.cancel();
    let summary = h.engine(h.sink.clone()).run(&mission(vec![work("one", &[])]), &token).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    let events = h.events();
    assert_eq!(count(&events, "run_finished"), 1, "a cancel is an end: {:?}", names(&events));
    assert!(!events.iter().any(rest_note), "and a cancelled run does not say it rests");

    // Cancelled while it rested at a boundary: the cancel is what the run does.
    let h = Harness::new();
    let token = CancelToken::new();
    let sink = Arc::new(Resting { inner: h.sink.clone(), token: token.clone(), rest_on: Some("phase_finished:one"), wake_on: None });
    let cancel = token.clone();
    h.worker.script("two", vec![Step::done()]);
    let spec = mission(vec![work("one", &[]), work("two", &["one"])]);
    let first = h.engine(sink).run(&spec, &token).unwrap();
    assert_eq!(first.outcome, RunOutcome::Cancelled);
    assert!(h.events().last().is_some_and(rest_note), "it rested first");
    cancel.cancel();
    // A resume with a token that is cancelled ends the run as cancelled, as it always did.
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let resumed = h.engine(sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &cancel).unwrap();
    assert_eq!(resumed.outcome, RunOutcome::Cancelled);
    assert_eq!(count(&sink.events.lock().unwrap(), "run_finished"), 1);
}

#[test]
fn a_run_that_rested_twice_is_carried_on_each_time_from_where_it_was() {
    let h = Harness::new();
    let spec = mission(vec![work("one", &[]), work("two", &["one"]), work("three", &["two"])]);
    let summary = run_resting(&h, &spec, "phase_finished:one");
    assert_rested(&h, &summary);

    // The first resume rests again, right after the second phase.
    let old = h.events();
    let recorder = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let token = CancelToken::new();
    let sink = Arc::new(Resting { inner: Arc::clone(&recorder), token: token.clone(), rest_on: Some("phase_finished:two"), wake_on: None });
    let second = h.engine(sink.clone()).resume(&old, sink, h.dir.path().join("events.jsonl"), &token).unwrap();
    assert_eq!(second.outcome, RunOutcome::Cancelled);
    *h.sink.events.lock().unwrap() = recorder.events.lock().unwrap().clone();
    assert!(h.events().last().is_some_and(rest_note));
    assert_eq!(h.worker.requests_for("three").len(), 0);

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    for phase in ["one", "two", "three"] {
        assert_eq!(h.worker.requests_for(phase).len(), 1, "{phase} ran once in all");
    }
}

// ------------------------------------------------------------------------- round 2, item 5

#[test]
fn a_rest_asked_before_the_run_is_out_of_attempts_stops_before_asking_a_person_and_the_resume_asks() {
    let mut h = Harness::new().with_gate(&["try again"]);
    h.policy.max_attempts = 1;
    h.checker.script("tests", vec![Ok(failing("1 failed"))]);
    let spec = mission(vec![work("build", &[])]);
    let summary = run_resting(&h, &spec, "check_finished:build");
    assert_rested(&h, &summary);
    assert_eq!(count(&h.events(), "human_asked:build"), 0, "nobody was asked while the hold is on");
    assert!(h.gate.asks.lock().unwrap().is_empty());

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(h.gate.asks.lock().unwrap().len(), 1, "the question is asked when the run is carried on");
}

#[test]
fn a_rest_asked_while_a_person_is_asked_stops_before_what_the_answer_allows_but_a_stop_answer_still_ends_the_phase() {
    // "try again" starts an attempt: the rest wins and nothing starts.
    let mut h = Harness::new().with_gate(&["try again"]);
    h.policy.max_attempts = 1;
    h.checker.script("tests", vec![Ok(failing("1 failed"))]);
    let spec = mission(vec![work("build", &[])]);
    let summary = run_resting(&h, &spec, "human_asked:build");
    assert_rested(&h, &summary);
    assert_eq!(count(&h.events(), "human_answered:build"), 1, "the answer is recorded");
    assert_eq!(h.worker.requests_for("build").len(), 1, "and what it allows did not start");

    // "stop" starts nothing: it ends the phase as it always did, rest or not.
    let mut h = Harness::new().with_gate(&["stop"]);
    h.policy.max_attempts = 1;
    h.checker.script("tests", vec![Ok(failing("1 failed"))]);
    let summary = run_resting(&h, &spec, "human_asked:build");
    assert!(matches!(summary.outcome, RunOutcome::Failed { .. }), "{:?}", summary.outcome);
    assert_eq!(count(&h.events(), "run_finished"), 1);
}

// ------------------------------------------------------------------------- round 2, item 12

#[test]
fn a_budget_a_person_raised_stays_raised_after_a_rest_and_a_resume() {
    let mut h = Harness::new().with_gate(&["keep going"]);
    h.policy.max_cost_cents = Some(40); // an attempt costs 50 cents in these fakes
    h.checker.script("tests", vec![Ok(failing("1 failed"))]);
    let spec = mission(vec![work("build", &[])]);
    let summary = run_resting(&h, &spec, "human_answered:build");
    assert_rested(&h, &summary);
    assert_eq!(h.gate.asks.lock().unwrap().len(), 1, "asked once, answered `keep going`");

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted, "the raised limit still stands");
    assert_eq!(h.gate.asks.lock().unwrap().len(), 1, "nobody is asked about the same budget again");
}

/// Asks for the rest after the `nth` (from 1) event named `rest_on`.
struct RestingNth {
    inner: Arc<Recorder>,
    token: CancelToken,
    rest_on: &'static str,
    nth: usize,
    seen: std::sync::atomic::AtomicUsize,
}

impl EventSink for RestingNth {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let event = self.inner.emit(phase, attempt, kind)?;
        if label(&event) == self.rest_on && self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == self.nth {
            self.token.rest();
        }
        Ok(event)
    }
}

#[test]
fn a_rest_after_a_failed_rework_attempt_resumes_one_tier_up_like_the_attempt_that_would_have_followed() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    // The work passes, the review sends it back, the rework's first attempt fails its check.
    h.checker.script("tests", vec![Ok(passing()), Ok(failing("1 failed"))]);
    let token = CancelToken::new();
    let sink = Arc::new(RestingNth { inner: h.sink.clone(), token: token.clone(), rest_on: "check_finished:build", nth: 2, seen: Default::default() });
    let summary = h.engine(sink).run(&build_and_review(), &token).unwrap();
    assert_rested(&h, &summary);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Work, Tier::Work], "the rework started on the tier the work passed on");

    let carried = carry_on(&h);
    assert_eq!(carried.result.as_ref().unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.tiers_for("build")[2], Tier::Think, "the next attempt of the rework climbs, as it would have without the rest");
}

// ------------------------------------------------------------------------- round 3, items L, M and N

#[test]
fn an_answer_is_applied_before_the_run_rests_so_an_accepted_review_stays_accepted() {
    let mut h = Harness::new().with_gate(&["accept anyway"]);
    h.policy.review_rounds = 0;
    h.worker.script("review", vec![Step::verdict(BLOCKED)]);
    let summary = run_resting(&h, &build_and_review(), "human_answered:review");
    assert_eq!(summary.outcome, RunOutcome::Accepted, "the answer was applied: the review is accepted, nothing is left to start");
    let events = h.events();
    assert!(finished_outcomes(&events).contains(&("review".to_string(), PhaseOutcome::Passed)), "the log has the phase accepted: {:?}", names(&events));
    assert_eq!(count(&events, "run_finished"), 1);
}

#[test]
fn only_an_answer_that_gives_another_attempt_resets_the_attempts_used_not_keep_going_on_the_budget() {
    let mut h = Harness::new().with_gate(&["keep going", "keep going"]);
    h.policy.max_cost_cents = Some(40); // an attempt costs 50 cents
    h.policy.max_attempts = 2;
    h.checker.script("tests", vec![Ok(failing("1 failed")), Ok(failing("2 failed")), Ok(failing("3 failed"))]);
    let spec = mission(vec![work("build", &[])]);
    let summary = run_resting(&h, &spec, "human_answered:build");
    assert_rested(&h, &summary);
    assert_eq!(h.worker.requests_for("build").len(), 1);
    let carried = carry_on(&h);
    // One attempt was used before the budget question; `keep going` gave no new attempts: the second fails and
    // the run is out of attempts (the gate then says `stop`). A reset would have let a third attempt run.
    assert!(matches!(carried.result.as_ref().unwrap().outcome, RunOutcome::Failed { .. }), "{:?}", carried.result);
    assert_eq!(h.worker.requests_for("build").len(), 2, "two attempts in all, not three");
}

/// Cancels the token when the engine writes its rest note: a stop arriving while the rest is written.
struct StopOnRestNote {
    inner: Arc<Recorder>,
    token: CancelToken,
}

impl EventSink for StopOnRestNote {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let event = self.inner.emit(phase, attempt, kind)?;
        if rest_note(&event) {
            self.token.cancel_by("@joan in Nanika");
        }
        Ok(event)
    }
}

#[test]
fn a_stop_that_arrives_while_the_rest_note_is_written_ends_the_run_as_cancelled_after_the_note() {
    let h = Harness::new();
    let token = CancelToken::new();
    token.rest();
    let sink = Arc::new(StopOnRestNote { inner: h.sink.clone(), token: token.clone() });
    let summary = h.engine(sink).run(&mission(vec![work("one", &[])]), &token).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    let events = h.events();
    assert_eq!(count(&events, "run_finished"), 1, "the stop is an end in the log: {:?}", names(&events));
    let note = events.iter().position(rest_note).unwrap();
    let end = events.iter().position(|e| matches!(e.kind, EventKind::RunFinished { .. })).unwrap();
    assert!(end > note, "the end comes after the note");
}
