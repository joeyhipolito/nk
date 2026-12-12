//! What the outside review of round 1 found in the engine.
//!
//! Most cases are the comparison of round 1: one run in which the answers come at once (the reference), and one
//! that rests on a question and is carried on with the rest of the answers. Same attempts (number and tier), same
//! phases ended the same way, same questions, same end.

use super::ask_rest_tests::{any_rest_note, asked_rest_note, attempts, carry_on, count, engine_with, rest_note};
use super::*;
use std::collections::VecDeque;

/// Answers every question from a queue, except the ones whose title has a word of `rest_on` in it: those it puts
/// "to Nanika", asking the token to rest and answering cancelled (and remembers each question).
struct ScriptGate {
    rest_on: Vec<&'static str>,
    answers: Mutex<VecDeque<String>>,
    asked: Mutex<Vec<String>>,
}

impl ScriptGate {
    fn new(rest_on: &[&'static str], answers: &[&str]) -> Arc<Self> {
        Arc::new(Self { rest_on: rest_on.to_vec(), answers: Mutex::new(answers.iter().map(|a| a.to_string()).collect()), asked: Mutex::default() })
    }
}

impl HumanGate for ScriptGate {
    fn ask(&self, _run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
        self.asked.lock().unwrap().push(ask.title.clone());
        if self.rest_on.iter().any(|word| ask.title.contains(word)) {
            cancel.rest();
            return Err(Fault::new(FaultKind::Cancelled, "the run rests on its question"));
        }
        let answer = self.answers.lock().unwrap().pop_front().unwrap_or_else(|| "stop".to_string());
        Ok(HumanAnswer { ask_id: ask.ask_id.clone(), answer, by: "joan".into() })
    }
}

/// The titles of the questions in a log, one after the other, the same question asked twice in a row (a run carried on)
/// counted once.
fn titles(events: &[Event]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for event in events {
        if let EventKind::HumanAsked { ask } = &event.kind
            && found.last() != Some(&ask.title)
        {
            found.push(ask.title.clone());
        }
    }
    found
}

fn built(tune: fn(&mut Harness), answers: &[&str]) -> Harness {
    let mut h = Harness::new();
    tune(&mut h);
    h.with_gate(answers)
}

/// A run with `before` answered at once, resting on the first question whose title has a word of `rest_on`, and carried on
/// with `after`; against the same run with every answer at once.
fn proves(spec: &MissionSpec, tune: fn(&mut Harness), before: &[&str], rest_on: &[&'static str], after: &[&str]) {
    let all: Vec<&str> = before.iter().chain(after).copied().collect();
    let reference = built(tune, &all);
    let wanted = reference.run(spec);

    let h = built(tune, after);
    let gate = ScriptGate::new(rest_on, before);
    let first = engine_with(&h, h.sink.clone(), gate).run(spec, &CancelToken::new()).unwrap();
    assert_eq!(first.outcome, RunOutcome::Cancelled, "it rested");
    let events = h.events();
    assert_eq!(count(&events, "run_finished"), 0, "{:?}", events.iter().map(label).collect::<Vec<_>>());
    assert!(events.last().is_some_and(asked_rest_note), "{:?}", events.iter().map(label).collect::<Vec<_>>());
    let (result, all_events) = carry_on(&h);
    let carried = result.unwrap_or_else(|fault| panic!("{fault}"));
    assert_eq!(carried.outcome, wanted.outcome, "it ends as it would have");
    assert_eq!(attempts(&h), attempts(&reference), "the same attempts, with the same numbers and tiers");
    assert_eq!(finished_outcomes(&all_events), finished_outcomes(&reference.events()), "the same phases end the same way");
    assert_eq!(titles(&all_events), titles(&reference.events()), "the same questions, in the same order");
    assert_eq!(count(&all_events, "run_finished"), 1);
}

fn with_checks(id: &str, names: &[&str]) -> PhaseSpec {
    let mut p = work(id, &[]);
    p.checks = names.iter().map(|n| check(n)).collect();
    p
}

const SAME: &str = "fails the same way with or without the work";
const BUDGET: &str = "has reached the budget";

fn same_failure(seconds: &str) -> CheckResult {
    failing(&format!("running 2 tests\nfailing: a, b\ntest result: FAILED. finished in {seconds}s\n"))
}

// --------------------------------------------------------------------------------------------- 1: the gate decides

/// Answers cancelled and never asks the token to rest.
struct NeverRests;

impl HumanGate for NeverRests {
    fn ask(&self, _run: &RunId, _ask: &HumanAsk, _cancel: &CancelToken) -> Outcome<HumanAnswer> {
        Err(Fault::new(FaultKind::Cancelled, "the run rests on its question"))
    }
}

/// Asks the token to rest, and takes the request back (the hold's watcher) before it answers cancelled.
struct RestsThenWakes;

impl HumanGate for RestsThenWakes {
    fn ask(&self, _run: &RunId, _ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
        cancel.rest();
        cancel.wake();
        Err(Fault::new(FaultKind::Cancelled, "the run rests on its question"))
    }
}

fn asks_out_of_attempts(h: &mut Harness) {
    h.policy.max_attempts = 1;
    h.checker.script("tests", vec![Ok(failing("nope"))]);
}

fn assert_at_rest_on_its_question(h: &Harness, summary: &RunSummary) {
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    let events = h.events();
    let names = events.iter().map(label).collect::<Vec<_>>();
    assert_eq!(count(&events, "run_finished"), 0, "a rest is no end: {names:?}");
    assert!(events.last().is_some_and(asked_rest_note), "the rest note is last: {names:?}");
    assert_eq!(count(&events, "human_asked:build"), 1, "the question is open: {names:?}");
    assert_eq!(count(&events, "human_answered:build"), 0, "{names:?}");
    assert_eq!(count(&events, "phase_finished:build"), 0, "the phase is still open: {names:?}");
    assert!(!events.iter().any(|e| matches!(e.kind, EventKind::CancelRequested { .. })));
}

#[test]
fn a_gate_that_answers_cancelled_and_never_asks_the_token_to_rest_leaves_the_run_at_rest() {
    let mut h = Harness::new();
    asks_out_of_attempts(&mut h);
    let spec = mission(vec![work("build", &[])]);
    let summary = engine_with(&h, h.sink.clone(), Arc::new(NeverRests)).run(&spec, &CancelToken::new()).unwrap();
    assert_at_rest_on_its_question(&h, &summary);
}

#[test]
fn a_gate_that_asks_the_token_to_rest_and_then_wakes_it_before_it_answers_cancelled_leaves_the_run_at_rest() {
    let mut h = Harness::new();
    asks_out_of_attempts(&mut h);
    let spec = mission(vec![work("build", &[])]);
    let token = CancelToken::new();
    let summary = engine_with(&h, h.sink.clone(), Arc::new(RestsThenWakes)).run(&spec, &token).unwrap();
    assert!(!token.is_rest_asked(), "the request was taken back, as the watcher does");
    assert_at_rest_on_its_question(&h, &summary);
}

// --------------------------------------------------------------------------------------------- 2: set aside, kept

fn two_checks_set_aside(h: &mut Harness) {
    h.policy.baseline = Baseline::Record;
    h.worker.script("r", vec![Step::verdict(CLEAN)]);
    h.checker.script("sa", vec![Ok(same_failure("1.1")), Ok(same_failure("2.2")), Ok(same_failure("3.3")), Ok(same_failure("4.4"))]);
    h.checker.script("sb", vec![Ok(same_failure("1.5")), Ok(same_failure("2.5")), Ok(same_failure("3.5")), Ok(same_failure("4.5"))]);
}

#[test]
fn two_checks_set_aside_one_after_the_other_with_the_rest_between_them_are_both_set_aside_afterwards() {
    let spec = mission(vec![with_checks("p", &["sa", "sb", "proof"]), review("r", &["p"])]);
    // `sa` is answered at once; the run rests on `sb`'s question; `sb` is answered when it is carried on.
    proves(&spec, two_checks_set_aside, &["accept without it"], &["`sb`"], &["accept without it"]);
    // And the review is told both were set aside (the phase's text), as in the reference.
    let h = built(two_checks_set_aside, &["accept without it"]);
    let gate = ScriptGate::new(&["`sb`"], &["accept without it"]);
    engine_with(&h, h.sink.clone(), gate).run(&spec, &CancelToken::new()).unwrap();
    let (result, all) = carry_on(&h);
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    let prompt = &h.worker.requests_for("r")[0].prompt;
    assert!(prompt.contains("`sa`") && prompt.contains("`sb`"), "both are named as set aside: {prompt}");
    let ran: Vec<String> = all.iter().filter_map(|e| match &e.kind { EventKind::CheckStarted { check, .. } => Some(check.clone()), _ => None }).collect();
    assert_eq!(ran.iter().filter(|name| *name == "sa").count(), 1, "`sa` was run once, before it was set aside: {ran:?}");
}

fn one_set_aside_then_the_budget(h: &mut Harness) {
    h.policy.baseline = Baseline::Record;
    h.policy.max_attempts = 2;
    h.policy.max_cost_cents = Some(40);
    h.checker.script("suite", vec![Ok(same_failure("1.1")), Ok(same_failure("2.2")), Ok(same_failure("3.3")), Ok(same_failure("4.4"))]);
    h.checker.script("proof", vec![Ok(passing()), Ok(failing("boom1")), Ok(failing("boom2")), Ok(failing("boom3"))]);
}

#[test]
fn a_run_that_accepted_without_a_check_and_then_rests_on_the_budget_does_not_run_it_or_ask_about_it_again() {
    let spec = mission(vec![with_checks("p", &["suite", "proof"])]);
    // a1: `suite` fails as before the work, accepted without; `proof` fails; the budget is reached: rest. Carried on with
    // `keep going`, a2 runs `proof` alone and fails, and the run is out of attempts (2): one more question, `stop`.
    proves(&spec, one_set_aside_then_the_budget, &["accept without it"], &[BUDGET], &["keep going", "stop"]);
}

#[test]
fn a_run_that_accepted_without_a_check_and_rests_at_a_boundary_for_the_hold_does_not_run_it_again() {
    let spec = mission(vec![with_checks("p", &["suite", "proof"])]);
    let build = |h: &mut Harness| {
        h.policy.baseline = Baseline::Record;
        h.policy.max_attempts = 3;
        h.checker.script("suite", vec![Ok(same_failure("1.1")), Ok(same_failure("2.2")), Ok(same_failure("3.3")), Ok(same_failure("4.4"))]);
        h.checker.script("proof", vec![Ok(passing()), Ok(failing("boom1")), Ok(passing())]);
    };
    // Reference: no rest at all.
    let mut reference = Harness::new();
    build(&mut reference);
    let reference = reference.with_gate(&["accept without it"]);
    let wanted = reference.run(&spec);
    // The same run, with a rest asked right after the first attempt's failed check (the hold, between two steps).
    let mut h = Harness::new();
    build(&mut h);
    let h = h.with_gate(&["accept without it"]);
    let token = CancelToken::new();
    struct RestAfterSecondCheck {
        inner: Arc<Recorder>,
        token: CancelToken,
        seen: std::sync::atomic::AtomicUsize,
    }
    impl EventSink for RestAfterSecondCheck {
        fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
            let event = self.inner.emit(phase, attempt, kind)?;
            // The second `check_finished` is `proof`, failing, after `suite` was set aside.
            if label(&event) == "check_finished:p" && self.seen.fetch_add(1, Ordering::SeqCst) == 1 {
                self.token.rest();
            }
            Ok(event)
        }
    }
    let sink = Arc::new(RestAfterSecondCheck { inner: h.sink.clone(), token: token.clone(), seen: Default::default() });
    let first = h.engine(sink).run(&spec, &token).unwrap();
    assert_eq!(first.outcome, RunOutcome::Cancelled);
    let (result, all) = carry_on(&h);
    assert_eq!(result.unwrap().outcome, wanted.outcome);
    assert_eq!(attempts(&h), attempts(&reference), "the same attempts");
    assert_eq!(titles(&all), titles(&reference.events()), "`suite` was not asked about again");
    let suite_runs = all.iter().filter(|e| matches!(&e.kind, EventKind::CheckStarted { check, .. } if check == "suite")).count();
    assert_eq!(suite_runs, 1, "a set-aside check is not run again after the carry-on");
}

// --------------------------------------------------------------------------------------------- 3: attempts used

fn same_twice_then_the_budget(h: &mut Harness) {
    h.policy.max_cost_cents = Some(90);
    h.checker.script("tests", vec![Ok(failing("x")), Ok(failing("x")), Ok(failing("x"))]);
}

#[test]
fn after_try_again_on_failed_the_same_way_twice_a_run_that_rests_on_the_budget_gets_one_more_attempt_and_then_asks_out_of_attempts() {
    // Three attempts allowed: a1 fails, a2 fails the same way, `try again` (used stays 2), the budget rests the run.
    // Carried on with `keep going`: ONE more attempt (a3, which fails), then "out of attempts".
    let spec = mission(vec![work("build", &[])]);
    proves(&spec, same_twice_then_the_budget, &["try again"], &[BUDGET], &["keep going", "stop"]);
}

#[test]
fn after_accept_without_it_a_run_that_rests_on_the_budget_has_used_what_it_had_used() {
    let spec = mission(vec![with_checks("p", &["suite", "proof"])]);
    proves(&spec, one_set_aside_then_the_budget, &["accept without it"], &[BUDGET], &["keep going", "stop"]);
}

fn try_again_on_the_same_before_the_budget(h: &mut Harness) {
    h.policy.baseline = Baseline::Record;
    // One attempt allowed, and used when the question is asked: `try again` leaves room for one more (min(used, budget - 1)).
    h.policy.max_attempts = 1;
    h.policy.max_cost_cents = Some(40);
    h.checker.script("suite", vec![Ok(same_failure("1.1")), Ok(same_failure("2.2")), Ok(failing("something else entirely")), Ok(passing())]);
}

#[test]
fn after_try_again_on_the_with_or_without_question_a_run_that_rests_on_the_budget_keeps_what_it_had_used() {
    let mut p = work("p", &[]);
    p.checks = vec![check("suite")];
    let spec = mission(vec![p]);
    proves(&spec, try_again_on_the_same_before_the_budget, &["try again"], &[BUDGET], &["keep going", "stop"]);
}

// --------------------------------------------------------------------------------------------- 4: rounds of a review

fn blockers_stay_and_the_budget_comes_before_the_third_round(h: &mut Harness) {
    h.policy.review_rounds = 2;
    h.policy.max_cost_cents = Some(240);
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(BLOCKED)]);
}

#[test]
fn a_budget_question_before_the_review_round_after_the_second_rework_leaves_no_third_rework() {
    // `review_rounds` 2, blockers that stay: the run asks "Review review still has 1 blocker(s)" and starts no third rework.
    proves(&build_and_review(), blockers_stay_and_the_budget_comes_before_the_third_round, &[], &[BUDGET], &["keep going", "stop"]);
}

fn blockers_stay(h: &mut Harness) {
    h.policy.review_rounds = 2;
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(CLEAN), Step::verdict(CLEAN)]);
}

/// Asks the token to rest after the `nth` event named `rest_on`.
struct RestAfterNth {
    inner: Arc<Recorder>,
    token: CancelToken,
    rest_on: &'static str,
    nth: usize,
    seen: std::sync::atomic::AtomicUsize,
}

impl EventSink for RestAfterNth {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let event = self.inner.emit(phase, attempt, kind)?;
        if label(&event) == self.rest_on && self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.nth {
            self.token.rest();
        }
        Ok(event)
    }
}

/// The reference run, and the same run resting after the `nth` `rest_on` and carried on; both compared.
fn rests_at_a_boundary(tune: fn(&mut Harness), rest_on: &'static str, nth: usize) -> (Harness, Harness) {
    let spec = build_and_review();
    let mut reference = Harness::new();
    tune(&mut reference);
    let wanted = reference.run(&spec);
    let mut h = Harness::new();
    tune(&mut h);
    let token = CancelToken::new();
    let sink = Arc::new(RestAfterNth { inner: h.sink.clone(), token: token.clone(), rest_on, nth, seen: Default::default() });
    let first = h.engine(sink).run(&spec, &token).unwrap();
    assert_eq!(first.outcome, RunOutcome::Cancelled, "it rested");
    assert!(h.events().last().is_some_and(rest_note));
    let (result, all) = carry_on(&h);
    assert_eq!(result.unwrap().outcome, wanted.outcome, "it ends as it would have");
    assert_eq!(attempts(&h), attempts(&reference), "the same attempts, numbers and tiers");
    assert_eq!(finished_outcomes(&all), finished_outcomes(&reference.events()));
    (reference, h)
}

#[test]
fn a_rework_of_round_two_that_rested_before_its_first_attempt_starts_one_tier_above_the_tier_the_work_passed_on() {
    // build (work), review blocked, rework 1 (work), review blocked, rework 2: rested right after its `phase_started`.
    let (reference, h) = rests_at_a_boundary(blockers_stay, "phase_started:build", 3);
    let tiers = h.worker.tiers_for("build");
    assert_eq!(tiers, [Tier::Work, Tier::Work, Tier::Think], "the second round starts one tier above the tier the work passed on");
    assert_eq!(tiers, reference.worker.tiers_for("build"));
}

fn blockers_stay_for_good(h: &mut Harness) {
    h.policy.review_rounds = 2;
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(BLOCKED)]);
}

#[test]
fn a_review_that_rested_at_a_boundary_after_one_rework_has_one_round_left_not_two() {
    // Rested right after the first rework ended, before the review's next round. Blockers stay: one more rework, not two.
    let (_, h) = rests_at_a_boundary(blockers_stay_for_good, "phase_finished:build", 2);
    assert_eq!(h.worker.requests_for("build").len(), 3, "the work and two reworks, and no third");
}

// --------------------------------------------------------------------------------------------- 6: the tests that were missing

fn same_twice_at_the_allowance(h: &mut Harness) {
    h.policy.max_attempts = 2;
    h.checker.script("tests", vec![Ok(failing("x")), Ok(failing("x"))]);
}

#[test]
fn the_same_twice_question_asked_with_every_attempt_used_gives_room_for_one_more_attempt_when_carried_on() {
    // a1 and a2 fail the same way, with the allowance (2) used up. `try again` leaves one attempt (min(used, budget - 1)):
    // a3 runs and passes. Without the `min` the run would be asked "out of attempts" first.
    proves(&mission(vec![work("build", &[])]), same_twice_at_the_allowance, &[], &["failed the same way twice"], &["try again"]);
}

fn same_as_before_at_the_allowance(h: &mut Harness) {
    h.policy.baseline = Baseline::Record;
    h.policy.max_attempts = 1;
    h.checker.script("suite", vec![Ok(same_failure("1.1")), Ok(same_failure("2.2")), Ok(passing())]);
}

#[test]
fn try_again_on_the_with_or_without_question_with_every_attempt_used_gives_room_for_one_more_when_carried_on() {
    let mut p = work("p", &[]);
    p.checks = vec![check("suite")];
    proves(&mission(vec![p]), same_as_before_at_the_allowance, &[], &[SAME], &["try again"]);
}

fn out_of_attempts_in_a_rework(h: &mut Harness) {
    h.policy.max_attempts = 1;
    h.policy.review_rounds = 2;
    h.worker.script("review", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    h.checker.script("tests", vec![Ok(passing()), Ok(failing("nope"))]);
}

#[test]
fn an_out_of_attempts_question_inside_a_rework_rested_and_carried_on_goes_as_it_would_have() {
    proves(&build_and_review(), out_of_attempts_in_a_rework, &[], &["is out of attempts"], &["try again"]);
}

// --------------------------------------------------------------------------------------------- 7: a review over two work phases

fn two_targets() -> MissionSpec {
    mission(vec![work("w1", &[]), work("w2", &[]), review("r", &["w1", "w2"])])
}

fn two_targets_blockers_stay(h: &mut Harness) {
    h.policy.review_rounds = 2;
    h.worker.script("r", vec![Step::verdict(BLOCKED), Step::verdict(BLOCKED), Step::verdict(CLEAN), Step::verdict(CLEAN)]);
}

#[test]
fn a_rework_of_the_second_target_of_round_two_that_rested_before_its_first_attempt_starts_one_tier_above_its_passing_tier() {
    let spec = two_targets();
    let mut reference = Harness::new();
    two_targets_blockers_stay(&mut reference);
    let wanted = reference.run(&spec);
    let mut h = Harness::new();
    two_targets_blockers_stay(&mut h);
    let token = CancelToken::new();
    // w2: its first start, round 1's rework, round 2's rework (the third `phase_started:w2`): rested right after it.
    let sink = Arc::new(RestAfterNth { inner: h.sink.clone(), token: token.clone(), rest_on: "phase_started:w2", nth: 3, seen: Default::default() });
    let first = h.engine(sink).run(&spec, &token).unwrap();
    assert_eq!(first.outcome, RunOutcome::Cancelled, "it rested");
    let (result, all) = carry_on(&h);
    assert_eq!(result.unwrap().outcome, wanted.outcome);
    assert_eq!(h.worker.tiers_for("w2"), [Tier::Work, Tier::Work, Tier::Think], "round 2 starts one tier above the tier the work passed on");
    assert_eq!(attempts(&h), attempts(&reference), "the same attempts, numbers and tiers");
    assert_eq!(finished_outcomes(&all), finished_outcomes(&reference.events()));
}

fn two_targets_and_the_budget_in_the_first_rework(h: &mut Harness) {
    h.policy.max_cost_cents = Some(140);
    h.worker.script("r", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN), Step::verdict(CLEAN)]);
}

#[test]
fn a_budget_question_inside_the_first_targets_rework_carried_on_sends_the_second_target_back_too_before_the_reviewer_runs() {
    // Three attempts cost 150: the budget (140) is reached before w1's rework. Carried on with `keep going`, w1 is reworked,
    // and then w2 is sent back too, with the same blockers and the same round, before the reviewer runs again.
    proves(&two_targets(), two_targets_and_the_budget_in_the_first_rework, &[], &[BUDGET], &["keep going"]);
    let h = built(two_targets_and_the_budget_in_the_first_rework, &["keep going"]);
    let gate = ScriptGate::new(&[BUDGET], &[]);
    engine_with(&h, h.sink.clone(), gate).run(&two_targets(), &CancelToken::new()).unwrap();
    assert_eq!(carry_on(&h).0.unwrap().outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("w2").len(), 2, "w2 was sent back");
    assert!(h.worker.requests_for("w2")[1].prompt.contains("missing tests"), "with the reviewer's blockers");
}

// --------------------------------------------------------------------------------------------- round 3, item 1

#[test]
fn a_phase_that_passed_without_a_check_still_says_so_to_the_reviewer_after_a_rest_before_the_review() {
    let spec = mission(vec![with_checks("p", &["suite", "proof"]), review("r", &["p"])]);
    let build = |h: &mut Harness| {
        h.policy.baseline = Baseline::Record;
        h.worker.script("r", vec![Step::verdict(CLEAN)]);
        h.checker.script("suite", vec![Ok(same_failure("1.1")), Ok(same_failure("2.2")), Ok(same_failure("3.3"))]);
    };
    // Answered at once: the reviewer is told the phase was judged without `suite`.
    let mut reference = Harness::new();
    build(&mut reference);
    let reference = reference.with_gate(&["accept without it"]);
    assert_eq!(reference.run(&spec).outcome, RunOutcome::Accepted);
    let wanted = reference.worker.requests_for("r")[0].prompt.clone();
    assert!(wanted.contains("judged without `suite`"), "{wanted}");
    // The same run, resting right after phase `p` passed (the hold, before the review), and carried on.
    let mut h = Harness::new();
    build(&mut h);
    let h = h.with_gate(&["accept without it"]);
    let token = CancelToken::new();
    let sink = Arc::new(RestAfterNth { inner: h.sink.clone(), token: token.clone(), rest_on: "phase_finished:p", nth: 1, seen: Default::default() });
    assert_eq!(h.engine(sink).run(&spec, &token).unwrap().outcome, RunOutcome::Cancelled, "it rested");
    assert_eq!(carry_on(&h).0.unwrap().outcome, RunOutcome::Accepted);
    let prompt = &h.worker.requests_for("r")[0].prompt;
    assert!(prompt.contains("judged without `suite`"), "the reviewer is told, as when the answer came at once: {prompt}");
}

// --------------------------------------------------------------------------------------------- round 3, item 2

/// Carries on a run from `old` (a log that may be cut), with the harness's own gate.
fn carry_on_from(h: &Harness, old: Vec<Event>) -> (Outcome<RunSummary>, Vec<Event>) {
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let result = h.engine(sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    let all = sink.events.lock().unwrap().clone();
    (result, all)
}

/// Like [`proves`], but the first run is cut off right after its question, as by a kill between the gate's put and the
/// engine's rest note: the log ends with the open `HumanAsked`, and no note. Carried on, it goes as the reference does.
fn proves_cut(spec: &MissionSpec, tune: fn(&mut Harness), before: &[&str], rest_on: &[&'static str], after: &[&str]) {
    let all: Vec<&str> = before.iter().chain(after).copied().collect();
    let reference = built(tune, &all);
    let wanted = reference.run(spec);
    let h = built(tune, after);
    let gate = ScriptGate::new(rest_on, before);
    engine_with(&h, h.sink.clone(), gate).run(spec, &CancelToken::new()).unwrap();
    let mut cut = h.events();
    assert!(cut.last().is_some_and(any_rest_note), "it rested");
    cut.pop();
    assert!(cut.last().is_some_and(|e| matches!(e.kind, EventKind::HumanAsked { .. })), "the log ends with the open question");
    let (result, all_events) = carry_on_from(&h, cut);
    assert_eq!(result.unwrap_or_else(|fault| panic!("{fault}")).outcome, wanted.outcome, "it ends as it would have");
    assert_eq!(attempts(&h), attempts(&reference), "the same attempts, with the same numbers and tiers");
    assert_eq!(finished_outcomes(&all_events), finished_outcomes(&reference.events()), "the same phases end the same way");
    assert_eq!(titles(&all_events), titles(&reference.events()), "the same questions, in the same order");
}

#[test]
fn a_log_cut_right_after_the_budget_question_is_carried_on_like_a_rest() {
    let spec = mission(vec![with_checks("p", &["suite", "proof"])]);
    proves_cut(&spec, one_set_aside_then_the_budget, &["accept without it"], &[BUDGET], &["keep going", "stop"]);
}

#[test]
fn a_log_cut_right_after_the_out_of_attempts_question_is_carried_on_like_a_rest() {
    proves_cut(&mission(vec![work("build", &[])]), asks_out_of_attempts, &[], &["is out of attempts"], &["try again"]);
}

fn accept_without_the_check(h: &mut Harness) {
    h.policy.baseline = Baseline::Record;
    h.checker.script("suite", vec![Ok(same_failure("1.1")), Ok(same_failure("2.2")), Ok(passing())]);
}

#[test]
fn a_log_cut_right_after_the_with_or_without_question_judges_the_attempt_again_on_accept_without_it_with_no_worker() {
    // The old rule ran one more attempt on the same tier after a crash at this question. A rest, and now a cut at the
    // question, judge the attempt that was judged again, with no worker.
    let spec = mission(vec![with_checks("p", &["suite", "proof"])]);
    proves_cut(&spec, accept_without_the_check, &[], &[SAME], &["accept without it"]);
}

#[test]
fn the_note_a_rest_on_a_question_writes_says_so_and_the_hold_s_rest_still_writes_its_own() {
    let h = built(asks_out_of_attempts, &["try again"]);
    let gate = ScriptGate::new(&["is out of attempts"], &[]);
    engine_with(&h, h.sink.clone(), gate).run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();
    assert!(h.events().last().is_some_and(asked_rest_note), "the run asked a person: {:?}", h.events().last().map(label));
    assert!(!h.events().iter().any(rest_note), "and says nothing of the hold");
    // A rest at a boundary (the hold) is as it was.
    let (_, at_a_boundary) = rests_at_a_boundary(blockers_stay_for_good, "phase_finished:build", 1);
    assert!(at_a_boundary.events().iter().any(rest_note) && !at_a_boundary.events().iter().any(asked_rest_note));
}

// --------------------------------------------------------------------------------------------- round 3, item 2b

#[test]
fn a_run_carried_on_after_a_rest_writes_its_note_at_info_and_one_after_an_interruption_stays_a_warning() {
    let level_of = |events: &[Event], words: &str| {
        events.iter().find_map(|e| match &e.kind {
            EventKind::Note { level, message } if message == words => Some(*level),
            _ => None,
        })
    };
    // A rest on a question (every answered question is one), carried on.
    let h = built(asks_out_of_attempts, &["try again"]);
    let gate = ScriptGate::new(&["is out of attempts"], &[]);
    engine_with(&h, h.sink.clone(), gate).run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();
    let (result, all) = carry_on(&h);
    result.unwrap();
    assert_eq!(level_of(&all, "resumed after a rest"), Some(Level::Info), "a rest is not worth a warning");
    // A rest at a boundary (the hold), carried on.
    let mut at_a_boundary = Harness::new();
    blockers_stay_for_good(&mut at_a_boundary);
    let token = CancelToken::new();
    let sink = Arc::new(RestAfterNth { inner: at_a_boundary.sink.clone(), token: token.clone(), rest_on: "phase_finished:build", nth: 1, seen: Default::default() });
    at_a_boundary.engine(sink).run(&build_and_review(), &token).unwrap();
    let (_, after_a_boundary_rest) = carry_on(&at_a_boundary);
    assert_eq!(level_of(&after_a_boundary_rest, "resumed after a rest"), Some(Level::Info));
    // A crash is.
    let spec = build_and_review();
    let mut reference = Harness::new();
    blockers_stay_for_good(&mut reference);
    reference.run(&spec);
    let cut_at = reference.events().iter().enumerate().filter(|(_, e)| label(e) == "attempt_started:review").nth(1).map(|(i, _)| i + 1).unwrap();
    let mut crashed = Harness::build(Some(cut_at), None, false);
    blockers_stay_for_good(&mut crashed);
    assert!(crashed.engine(crashed.sink.clone()).run(&spec, &CancelToken::new()).is_err());
    let (_, after_a_crash) = carry_on(&crashed);
    assert_eq!(level_of(&after_a_crash, "resumed after interruption"), Some(Level::Warn), "an interruption is");
}

// --------------------------------------------------------------------------------------------- round 4, item 5

fn level_of(events: &[Event], words: &str) -> Option<Level> {
    events.iter().find_map(|e| match &e.kind {
        EventKind::Note { level, message } if message == words => Some(*level),
        _ => None,
    })
}

#[test]
fn a_log_cut_right_after_a_question_says_it_was_interrupted_and_still_goes_by_the_rules_of_a_rest() {
    let spec = mission(vec![with_checks("p", &["suite", "proof"])]);
    let reference = built(accept_without_the_check, &["accept without it"]);
    let wanted = reference.run(&spec);
    let h = built(accept_without_the_check, &["accept without it"]);
    engine_with(&h, h.sink.clone(), ScriptGate::new(&[SAME], &[])).run(&spec, &CancelToken::new()).unwrap();
    let mut cut = h.events();
    assert!(cut.pop().is_some_and(|e| any_rest_note(&e)));
    let (result, all) = carry_on_from(&h, cut);
    assert_eq!(result.unwrap().outcome, wanted.outcome);
    // The words: a kill (or a terminal prompt closed) left this log, and the person is told it was interrupted.
    assert_eq!(level_of(&all, "resumed after interruption"), Some(Level::Warn));
    assert_eq!(level_of(&all, "resumed after a rest"), None);
    // The rules: the attempt that was judged is judged again with no worker, as for a rest.
    assert_eq!(attempts(&h), attempts(&reference), "the rules are the rest's");
    // A log that ends with a rest note keeps its words and its level.
    let rested = built(accept_without_the_check, &["accept without it"]);
    engine_with(&rested, rested.sink.clone(), ScriptGate::new(&[SAME], &[])).run(&spec, &CancelToken::new()).unwrap();
    let (_, after_a_rest) = carry_on(&rested);
    assert_eq!(level_of(&after_a_rest, "resumed after a rest"), Some(Level::Info));
    assert_eq!(level_of(&after_a_rest, "resumed after interruption"), None);
}

// --------------------------------------------------------------------------------------------- round 3, item 3

#[test]
fn a_crash_in_the_reviewers_attempt_after_one_rework_leaves_the_review_one_round_not_two() {
    let spec = build_and_review();
    let mut reference = Harness::new();
    blockers_stay_for_good(&mut reference);
    let wanted = reference.run(&spec);
    // The log as it stood when the reviewer's second attempt began (after the first rework): cut there, no rest note.
    let cut_at = reference.events().iter().enumerate().filter(|(_, e)| label(e) == "attempt_started:review").nth(1).map(|(i, _)| i + 1).unwrap();
    let mut h = Harness::build(Some(cut_at), None, false);
    blockers_stay_for_good(&mut h);
    assert!(h.engine(h.sink.clone()).run(&spec, &CancelToken::new()).is_err(), "the log could not be written any more: a crash");
    assert_eq!(h.events().len(), cut_at);
    assert!(!h.events().iter().any(any_rest_note), "no rest note: a crash");
    let (result, all) = carry_on(&h);
    assert_eq!(result.unwrap().outcome, wanted.outcome, "it ends as the reference does");
    assert_eq!(h.worker.requests_for("build").len(), 3, "the work and two reworks, and no third: one round was left, not two");
    assert_eq!(finished_outcomes(&all), finished_outcomes(&reference.events()));
}
