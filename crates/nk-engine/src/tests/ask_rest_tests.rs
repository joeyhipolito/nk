//! A run that asks a person can rest on its question and be carried on.
//!
//! The gate of these tests does not wait. Asked something, it asks the run's token to rest and
//! answers "cancelled" (what the loop's own gate does in `nk-serve`). The engine must then leave the
//! run at rest, with the question open, and a carry-on must ask the question again AS THE
//! QUESTION IT WAS and go on exactly as it would have if the answer had come at once.
//!
//! Each kind of question the engine asks is proved the same way: one run with the answer at once
//! (the reference), one run that rests and is carried on with the same answer, and the two are
//! compared (phases, attempt numbers, tiers, how the phases ended).

use super::*;

/// A gate that does not wait: it remembers the question, asks the token to rest and says "cancelled".
#[derive(Default)]
struct RestGate {
    asks: Mutex<Vec<HumanAsk>>,
}

impl HumanGate for RestGate {
    fn ask(&self, _run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
        self.asks.lock().unwrap().push(ask.clone());
        cancel.rest();
        Err(Fault::new(FaultKind::Cancelled, "the run rests on its question"))
    }
}

/// An engine over this harness's fakes, with the given gate and sink.
pub(super) fn engine_with(h: &Harness, sink: Arc<dyn EventSink>, gate: Arc<dyn HumanGate>) -> Engine {
    let log = h.dir.path().join("events.jsonl");
    Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker: h.checker.clone(),
        gate: Some(gate),
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    })
}

/// The note a rest at a boundary writes (the hold).
pub(super) fn rest_note(event: &Event) -> bool {
    matches!(&event.kind, EventKind::Note { message, .. } if message == REST_NOTE)
}

/// The note a rest because the run asked a person writes.
pub(super) fn asked_rest_note(event: &Event) -> bool {
    matches!(&event.kind, EventKind::Note { message, .. } if message == REST_ASKED_NOTE)
}

/// Either rest note.
pub(super) fn any_rest_note(event: &Event) -> bool {
    rest_note(event) || asked_rest_note(event)
}

pub(super) fn count(events: &[Event], what: &str) -> usize {
    events.iter().filter(|e| label(e) == what).count()
}

/// Every attempt the worker was asked for, in order: phase, attempt number, tier.
pub(super) fn attempts(h: &Harness) -> Vec<(String, u32, Tier)> {
    h.worker.requests.lock().unwrap().iter().map(|r| (r.phase.to_string(), r.attempt, r.tier)).collect()
}

/// Carries on the run the first engine left, with the harness's own gate (which answers).
pub(super) fn carry_on(h: &Harness) -> (Outcome<RunSummary>, Vec<Event>) {
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let result = h.engine(sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    let all = sink.events.lock().unwrap().clone();
    (result, all)
}

/// One kind of question: how to set the scene, the mission, and a piece of the question's title.
struct Case {
    name: &'static str,
    spec: MissionSpec,
    tune: fn(&mut Harness),
    title_has: &'static str,
}

fn built(case: &Case, answer: &str) -> Harness {
    let mut h = Harness::new();
    (case.tune)(&mut h);
    h.with_gate(&[answer])
}

/// The reference run and the run that rests and is carried on are the same run.
fn prove(case: &Case, answer: &str) {
    let ctx = format!("{} answered `{answer}`", case.name);
    // The reference: the answer comes at once.
    let reference = built(case, answer);
    let wanted = reference.run(&case.spec);
    let asked_at_once = reference.gate.asks.lock().unwrap().clone();
    assert_eq!(asked_at_once.len(), 1, "{ctx}: the reference asks once: {asked_at_once:?}");
    assert!(asked_at_once[0].title.contains(case.title_has), "{ctx}: {}", asked_at_once[0].title);

    // The run that rests on its question.
    let h = built(case, answer);
    let gate = Arc::new(RestGate::default());
    let first = engine_with(&h, h.sink.clone(), gate.clone()).run(&case.spec, &CancelToken::new()).unwrap();
    assert_eq!(first.outcome, RunOutcome::Cancelled, "{ctx}: a run at rest says Cancelled to its caller");
    let events = h.events();
    assert_eq!(count(&events, "run_finished"), 0, "{ctx}: nothing says the run finished: {:?}", events.iter().map(label).collect::<Vec<_>>());
    assert!(events.last().is_some_and(asked_rest_note), "{ctx}: the rest note is last: {:?}", events.iter().map(label).collect::<Vec<_>>());
    assert!(!events.iter().any(|e| matches!(e.kind, EventKind::CancelRequested { .. })), "{ctx}: a rest is no cancel");
    assert!(h.workspaces.released.lock().unwrap().is_empty(), "{ctx}: the workspace is kept");
    let asked: Vec<&Event> = events.iter().filter(|e| matches!(e.kind, EventKind::HumanAsked { .. })).collect();
    assert_eq!(asked.len(), 1, "{ctx}: one question");
    assert_eq!(count(&events, "human_answered"), 0, "{ctx}: and it is still open");
    let question = gate.asks.lock().unwrap().clone();
    assert_eq!(question.len(), 1, "{ctx}: the gate was asked once");
    assert_eq!(question[0].title, asked_at_once[0].title, "{ctx}: the same question as when it is answered at once");
    assert_eq!(question[0].options, asked_at_once[0].options, "{ctx}");
    if let Some(open) = &asked[0].phase {
        // Still open: started once more than it was finished (a rework starts a phase again).
        let started = count(&events, &format!("phase_started:{open}"));
        let ended = count(&events, &format!("phase_finished:{open}"));
        assert_eq!(started, ended + 1, "{ctx}: the phase that asked is still open");
    }

    // Carried on with the answer.
    let (result, all) = carry_on(&h);
    let carried = result.unwrap_or_else(|f| panic!("{ctx}: {f}"));
    assert_eq!(carried.outcome, wanted.outcome, "{ctx}: it ends as it would have");
    assert_eq!(attempts(&h), attempts(&reference), "{ctx}: the same attempts, with the same numbers and tiers");
    assert_eq!(finished_outcomes(&all), finished_outcomes(&reference.events()), "{ctx}: the same phases end the same way");
    let again = h.gate.asks.lock().unwrap().clone();
    assert_eq!(again.len(), 1, "{ctx}: the carried-on run asked once more, and not twice: {again:?}");
    assert_eq!(again[0].title, asked_at_once[0].title, "{ctx}: as the question it was");
    assert_eq!(count(&all, "run_finished"), 1, "{ctx}");
    assert_eq!(count(&all, "run_started"), 1, "{ctx}");
    // The budget is raised once (or not at all): the answers in the log are the reference's.
    let said = |events: &[Event]| -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::HumanAnswered { answer } => Some(answer.answer.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(said(&all), said(&reference.events()), "{ctx}: one answer, as in the reference");
}

// ------------------------------------------------------------------- the cases

fn budget_in_work() -> Case {
    Case {
        name: "the budget in a work phase",
        spec: mission(vec![work("build", &[])]),
        tune: |h| {
            h.policy.max_cost_cents = Some(40); // an attempt costs 50 cents
            h.checker.script("tests", vec![Ok(failing("1 failed"))]);
        },
        title_has: "has reached the budget",
    }
}

fn budget_in_a_review() -> Case {
    Case {
        name: "the budget before a review round",
        spec: build_and_review(),
        tune: |h| {
            h.policy.max_cost_cents = Some(40);
            h.worker.script("review", vec![Step::verdict(CLEAN)]);
        },
        title_has: "Phase review has reached the budget",
    }
}

fn budget_in_a_rework() -> Case {
    Case {
        name: "the budget before a rework",
        spec: build_and_review(),
        tune: |h| {
            h.policy.max_cost_cents = Some(80);
            h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
        },
        title_has: "Phase build has reached the budget",
    }
}

fn out_of_attempts() -> Case {
    Case {
        name: "out of attempts",
        spec: mission(vec![work("build", &[])]),
        tune: |h| {
            h.policy.max_attempts = 1;
            h.checker.script("tests", vec![Ok(failing("nope"))]);
        },
        title_has: "is out of attempts",
    }
}

fn failed_the_same_way_twice() -> Case {
    Case {
        name: "failed the same way twice",
        spec: mission(vec![work("build", &[])]),
        tune: |h| {
            h.checker.script("tests", vec![Ok(failing("1 failed")), Ok(failing("1 failed"))]);
        },
        title_has: "failed the same way twice",
    }
}

fn same_as_before_the_work() -> Case {
    let mut phase = work("p", &[]);
    phase.checks = vec![check("suite")];
    Case {
        name: "a check that fails the same way with and without the work",
        spec: mission(vec![phase]),
        tune: |h| {
            h.policy.baseline = Baseline::Record;
            h.checker.script("suite", vec![Ok(failing("failing: a, b\nin 1.2s")), Ok(failing("failing: a, b\nin 3.4s")), Ok(passing())]);
        },
        title_has: "fails the same way with or without the work",
    }
}

fn review_blockers() -> Case {
    Case {
        name: "a review with blockers left",
        spec: build_and_review(),
        tune: |h| {
            h.policy.review_rounds = 0;
            h.worker.script("review", vec![Step::verdict(BLOCKED)]);
        },
        title_has: "still has 1 blocker",
    }
}

// ------------------------------------------------------------------- the proofs

#[test]
fn a_run_that_asks_about_the_budget_rests_and_is_carried_on_as_it_would_have_gone() {
    let case = budget_in_work();
    prove(&case, "keep going");
    prove(&case, "stop");
}

#[test]
fn a_budget_question_before_a_review_round_is_asked_again_by_the_budget_check_not_taken_for_an_accepted_review() {
    let case = budget_in_a_review();
    prove(&case, "keep going");
    prove(&case, "stop");
}

#[test]
fn a_budget_question_before_a_rework_is_asked_again_by_the_budget_check_and_the_rework_goes_on() {
    let case = budget_in_a_rework();
    prove(&case, "keep going");
    prove(&case, "stop");
}

#[test]
fn a_run_that_is_out_of_attempts_rests_and_is_carried_on_with_a_fresh_allowance() {
    let case = out_of_attempts();
    prove(&case, "try again");
    prove(&case, "stop");
}

#[test]
fn a_run_that_failed_the_same_way_twice_rests_and_is_carried_on_one_tier_up() {
    let case = failed_the_same_way_twice();
    prove(&case, "try again");
    prove(&case, "stop");
}

#[test]
fn a_check_that_fails_the_same_with_and_without_the_work_rests_and_each_of_its_three_answers_goes_as_it_would_have() {
    let case = same_as_before_the_work();
    prove(&case, "accept without it");
    prove(&case, "try again");
    prove(&case, "stop");
}

#[test]
fn a_review_with_blockers_left_rests_and_is_carried_on_to_accept_or_to_stop() {
    let case = review_blockers();
    prove(&case, "accept anyway");
    prove(&case, "stop");
}

// ------------------------------------------------------------------- the rest of the rule

#[test]
fn the_budget_is_raised_once_and_the_raise_stands_through_a_second_rest() {
    let mut h = Harness::new().with_gate(&["keep going"]);
    h.policy.max_cost_cents = Some(40);
    h.checker.script("tests", vec![Ok(failing("1 failed")), Ok(failing("2 failed"))]);
    let spec = mission(vec![work("build", &[])]);
    let gate = Arc::new(RestGate::default());
    engine_with(&h, h.sink.clone(), gate.clone()).run(&spec, &CancelToken::new()).unwrap();

    // Carried on, the run is answered `keep going` (limit 80), runs attempt 2 (spent 100), fails, and the
    // budget question is asked again. This time the gate rests on it.
    let old = h.events();
    let recorder = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let rest_again = Arc::new(RestGate::default());
    let token = CancelToken::new();
    let engine = engine_with(&h, recorder.clone(), Arc::new(Mix { first: h.gate.clone(), then: rest_again.clone(), used: Default::default() }));
    let second = engine.resume(&old, recorder.clone(), h.dir.path().join("events.jsonl"), &token).unwrap();
    assert_eq!(second.outcome, RunOutcome::Cancelled);
    *h.sink.events.lock().unwrap() = recorder.events.lock().unwrap().clone();
    assert!(h.events().last().is_some_and(asked_rest_note));
    assert_eq!(rest_again.asks.lock().unwrap().len(), 1, "asked about the budget a second time");

    // And once more with an answer: one raise from the first answer, one from this.
    *h.gate.answers.lock().unwrap() = [Ok("keep going".to_string())].into();
    let (result, all) = carry_on(&h);
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(attempts(&h).len(), 3, "attempts 1, 2 and 3, each once: {:?}", attempts(&h));
    let raises = all.iter().filter(|e| matches!(&e.kind, EventKind::HumanAnswered { answer } if answer.answer == "keep going")).count();
    assert_eq!(raises, 2, "two questions were answered, each raised the limit once");
}

/// Answers the first question through `first` and rests on every later one.
struct Mix {
    first: Arc<FakeGate>,
    then: Arc<RestGate>,
    used: AtomicUsize,
}

impl HumanGate for Mix {
    fn ask(&self, run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
        if self.used.fetch_add(1, Ordering::SeqCst) == 0 { self.first.ask(run, ask, cancel) } else { self.then.ask(run, ask, cancel) }
    }
}

#[test]
fn a_real_cancel_during_the_ask_still_ends_the_run_as_cancelled_even_when_a_rest_was_asked_too() {
    struct CancelsAndRests;
    impl HumanGate for CancelsAndRests {
        fn ask(&self, _run: &RunId, _ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
            cancel.rest();
            cancel.cancel_by("@joan in Nanika");
            Err(Fault::new(FaultKind::Cancelled, "stopped"))
        }
    }
    let h = Harness::new();
    let mut h = h;
    h.policy.max_attempts = 1;
    h.checker.script("tests", vec![Ok(failing("nope"))]);
    let summary =
        engine_with(&h, h.sink.clone(), Arc::new(CancelsAndRests)).run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    let events = h.events();
    assert_eq!(count(&events, "run_finished"), 1, "a cancel is an end: {:?}", events.iter().map(label).collect::<Vec<_>>());
    assert!(!events.iter().any(any_rest_note), "a run that was stopped does not say it rests");
}


#[test]
fn a_carried_on_run_that_is_asked_to_rest_again_rests_without_asking_its_question() {
    // The hold is on again when the run is carried on: nobody is asked, and the run rests as before.
    let h = Harness::new().with_gate(&["try again"]);
    let mut h = h;
    h.policy.max_attempts = 1;
    h.checker.script("tests", vec![Ok(failing("nope"))]);
    let spec = mission(vec![work("build", &[])]);
    engine_with(&h, h.sink.clone(), Arc::new(RestGate::default())).run(&spec, &CancelToken::new()).unwrap();

    let old = h.events();
    let recorder = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let token = CancelToken::new();
    token.rest();
    let again = h.engine(recorder.clone()).resume(&old, recorder.clone(), h.dir.path().join("events.jsonl"), &token).unwrap();
    assert_eq!(again.outcome, RunOutcome::Cancelled);
    assert!(h.gate.asks.lock().unwrap().is_empty(), "nobody was asked while the rest stands");
    let all = recorder.events.lock().unwrap().clone();
    // The rest here is at a boundary (the hold is on again): it writes the hold's note, not the one of a run that asked.
    assert!(all.last().is_some_and(rest_note));
    assert_eq!(count(&all, "run_finished"), 0);
}
