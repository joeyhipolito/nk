//! Each cost switch of the engine's side. On, its rule or behaviour is there; off, it is not.

use super::cost_switch_tests::{base_policy, plain, run_three, three_phases};
use super::*;
use crate::prompt::{LEAN_CODE_RULE, TERSE_RULE};

fn with(cost: CostSwitches) -> Policy {
    Policy { cost, ..base_policy() }
}

#[test]
fn the_defaults_are_off_off_1500_off() {
    let cost = CostSwitches::default();
    assert_eq!((cost.terse, cost.lean_code, cost.carry_chars, cost.resume_retry, cost.effort), (false, false, 1500, false, "default"));
    assert_eq!(Policy::default().cost, cost, "a policy that is not asked changes nothing");
}

// ---------------------------------------------------------------- terse

#[test]
fn terse_on_adds_its_one_rule_to_the_standing_rules_of_a_work_phase_and_of_a_review() {
    let h = run_three(with(CostSwitches { terse: true, ..CostSwitches::default() }));
    for prompt in [&h.worker.requests_for("build")[0].prompt, &h.worker.requests_for("review")[0].prompt] {
        let (_, rules) = prompt.split_once("## Standing rules\n\n").expect("a rules section");
        assert!(rules.contains(TERSE_RULE), "{rules}");
        assert_eq!(prompt.matches(TERSE_RULE).count(), 1, "once");
        assert!(prompt.trim_end().ends_with(rules.trim_end()), "the rules still come last");
    }
    // What it says: short plain prose, and nothing a person reads in full is shortened.
    for words in ["short plain sentences", "do not restate the task", "do not narrate", "Code, commands, paths, error text and test output"] {
        assert!(TERSE_RULE.to_lowercase().contains(&words.to_lowercase()), "the rule says {words:?}: {TERSE_RULE}");
    }
    assert!(TERSE_RULE.contains("never shortened"), "{TERSE_RULE}");
}

#[test]
fn terse_off_leaves_it_out_and_terse_alone_changes_nothing_else_in_the_prompt() {
    let off = run_three(base_policy());
    assert!(!off.worker.requests_for("build")[0].prompt.contains(TERSE_RULE));
    let on = run_three(with(CostSwitches { terse: true, ..CostSwitches::default() }));
    for (phase, n) in [("build", 0), ("build", 1), ("review", 0)] {
        let (a, b) = (plain(&off, &off.worker.requests_for(phase)[n].prompt), plain(&on, &on.worker.requests_for(phase)[n].prompt));
        assert_eq!(b, format!("{a}- {TERSE_RULE}\n"), "{phase} #{n}: the one rule, and only that");
    }
}

// ---------------------------------------------------------------- lean code

#[test]
fn lean_code_on_adds_its_rule_to_a_work_phase_and_not_to_a_review() {
    let h = run_three(with(CostSwitches { lean_code: true, ..CostSwitches::default() }));
    for n in 0..2 {
        let prompt = &h.worker.requests_for("build")[n].prompt;
        let (_, rules) = prompt.split_once("## Standing rules\n\n").expect("a rules section");
        assert!(rules.contains(LEAN_CODE_RULE), "{rules}");
        assert!(prompt.trim_end().ends_with(rules.trim_end()));
    }
    let review = &h.worker.requests_for("review")[0].prompt;
    assert!(!review.contains(LEAN_CODE_RULE) && !review.contains("least code"), "{review}");
    for words in ["least code", "keeps the existing tests green", "option, parameter, abstraction or file", "no comment that says what the code already says"] {
        assert!(LEAN_CODE_RULE.contains(words), "the rule says {words:?}: {LEAN_CODE_RULE}");
    }
}

#[test]
fn lean_code_off_leaves_it_out_and_both_on_put_it_before_the_terse_rule() {
    assert!(!run_three(base_policy()).worker.requests_for("build")[0].prompt.contains(LEAN_CODE_RULE));
    let both = run_three(with(CostSwitches { lean_code: true, terse: true, ..CostSwitches::default() }));
    let work = &both.worker.requests_for("build")[0].prompt;
    assert!(work.find(LEAN_CODE_RULE) < work.find(TERSE_RULE) && work.contains(TERSE_RULE), "{work}");
}

// ---------------------------------------------------------------- carry chars

fn long_first(policy: Policy) -> Harness {
    let mut h = Harness::new();
    h.policy = policy;
    h.worker.script("first", vec![Step { text: "E".repeat(1000), ..Step::done() }]);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert_eq!(h.run(&three_phases()).outcome, RunOutcome::Accepted);
    h
}

#[test]
fn carry_chars_300_cuts_an_earlier_phases_message_at_300_and_the_default_keeps_all_of_1000() {
    let cut = long_first(with(CostSwitches { carry_chars: 300, ..CostSwitches::default() }));
    for phase in ["build", "review"] {
        let prompt = &cut.worker.requests_for(phase)[0].prompt;
        assert!(prompt.contains(&format!("{}… [cut]", "E".repeat(300))), "{phase}: {prompt}");
        assert!(!prompt.contains(&"E".repeat(301)), "{phase}");
    }
    let kept = long_first(base_policy());
    assert!(kept.worker.requests_for("build")[0].prompt.contains(&"E".repeat(1000)));
    assert!(!kept.worker.requests_for("build")[0].prompt.contains("[cut]"));
}

#[test]
fn carry_chars_leaves_the_failure_and_blocker_cuts_as_they_were() {
    let retry_under = |cost: CostSwitches| {
        let mut h = Harness::new();
        h.policy = with(cost);
        h.checker.script("tests", vec![Ok(failing(&"x".repeat(6000))), Ok(passing())]);
        assert_eq!(h.run(&mission(vec![work("build", &[])])).outcome, RunOutcome::Accepted);
        plain(&h, &h.worker.requests_for("build")[1].prompt)
    };
    let (small, default) = (retry_under(CostSwitches { carry_chars: 300, ..CostSwitches::default() }), retry_under(CostSwitches::default()));
    assert!(default.contains("## What failed last time") && default.contains(&"x".repeat(300)), "the failure is in the retry prompt");
    assert_eq!(small, default, "the failure is cut where it always was, whatever carry_chars says");
}

// ---------------------------------------------------------------- resume retry

const GONE: &str = "No conversation found with session ID: s1";
/// What the worker reports for the line Claude Code 2.1.328 printed for a session that is gone (see nk-worker's Claude effort tests):
/// a crash whose detail holds the program's words, no text, no tokens, and a cost of 0 (the program reported one).
const GONE_DETAIL: &str = "claude reported error_during_execution: No conversation found with session ID: s1 (exit code 1)";

fn on() -> Policy {
    with(CostSwitches { resume_retry: true, ..CostSwitches::default() })
}

fn at(tier: Tier) -> PhaseSpec {
    PhaseSpec { tier: Some(tier), ..work("build", &[]) }
}

/// A worker that left session `id` and a message, so that the attempt counts as one that produced something.
fn left(id: &str) -> Step {
    Step { session: Some(id.into()), text: "tried".into(), ..Step::done() }
}

fn failing_once(policy: Policy) -> Harness {
    let mut h = Harness::new();
    h.policy = policy;
    h.checker.script("tests", vec![Ok(failing("1 test failed: parse_empty")), Ok(passing())]);
    h
}

fn sessions(h: &Harness) -> Vec<Option<String>> {
    h.worker.requests_for("build").iter().map(|r| r.resume_session.clone()).collect()
}

#[test]
fn a_retry_by_the_same_runtime_on_the_same_model_resumes_the_session_and_gets_only_what_is_new() {
    // Think and apex are both opus: the second attempt climbs a tier but not a model.
    let h = failing_once(on());
    h.worker.script("build", vec![left("s1"), left("s1")]);
    assert_eq!(h.run(&mission(vec![at(Tier::Think)])).outcome, RunOutcome::Accepted);
    let sent = h.worker.requests_for("build");
    assert_eq!((sent[0].model.as_str(), sent[1].model.as_str()), ("claude-opus-5-5", "claude-opus-5-5"));
    assert_eq!(sessions(&h), [None, Some("s1".to_string())]);
    assert!(sent[0].prompt.contains("## Your phase: build"), "the first attempt is the whole prompt");
    let short = &sent[1].prompt;
    assert!(short.contains("## What failed last time") && short.contains("1 test failed: parse_empty"), "{short}");
    // It leaves out what the session holds and that does not bind: the objective, earlier phases, the skills text.
    for gone in ["## Your phase", "do build", "# Mission", "## What earlier phases did", "Skills to use"] {
        assert!(!short.contains(gone), "the short prompt does not repeat {gone:?}: {short}");
    }
    assert!(short.starts_with("Your last attempt did not pass."), "{short}");
}

/// The sections of a full prompt that bind: the acceptance checks (up to the standing rules) and the standing rules (to the end).
fn binding_parts(full: &str) -> (String, String) {
    let checks = full.find("## Acceptance checks").expect("a checks section");
    let rules = full.find("## Standing rules").expect("a rules section");
    (full[checks..rules].to_string(), full[rules..].to_string())
}

#[test]
fn a_resumed_retry_restates_the_checks_and_the_standing_rules_exactly_as_the_full_prompt_builds_them() {
    let h = failing_once(on());
    h.worker.script("build", vec![left("s1"), left("s1")]);
    assert_eq!(h.run(&mission(vec![at(Tier::Think)])).outcome, RunOutcome::Accepted);
    let sent = h.worker.requests_for("build");
    assert_eq!(sessions(&h), [None, Some("s1".to_string())]);
    let (checks, rules) = binding_parts(&sent[0].prompt);
    let short = &sent[1].prompt;
    assert!(short.contains(&checks), "the checks as the full prompt lists them, $NK_BASE included:\n{short}");
    assert!(checks.contains("- tests: `true`") && checks.contains("$NK_BASE"), "{checks}");
    assert!(short.ends_with(&rules), "the standing rules last, whole:\n{short}");
    assert!(rules.contains("Do not commit, push") && rules.contains("Nobody can answer questions"), "{rules}");
}

#[test]
fn a_resumed_retry_carries_the_terse_and_lean_code_rules_when_they_are_on_and_not_when_they_are_off() {
    let both = with(CostSwitches { resume_retry: true, terse: true, lean_code: true, ..CostSwitches::default() });
    let h = failing_once(both);
    h.worker.script("build", vec![left("s1"), left("s1")]);
    assert_eq!(h.run(&mission(vec![at(Tier::Think)])).outcome, RunOutcome::Accepted);
    let sent = h.worker.requests_for("build");
    assert_eq!(sessions(&h), [None, Some("s1".to_string())]);
    for (n, request) in sent.iter().enumerate() {
        assert!(request.prompt.contains(TERSE_RULE) && request.prompt.contains(LEAN_CODE_RULE), "attempt {}", n + 1);
    }
    assert_eq!(binding_parts(&sent[0].prompt), binding_parts(&sent[1].prompt).clone(), "the same checks and rules both times");
    // Off: the short prompt has neither.
    let h = failing_once(on());
    h.worker.script("build", vec![left("s1"), left("s1")]);
    h.run(&mission(vec![at(Tier::Think)]));
    let short = &h.worker.requests_for("build")[1].prompt;
    assert!(!short.contains(TERSE_RULE) && !short.contains(LEAN_CODE_RULE), "{short}");
}

#[test]
fn a_retry_that_climbed_to_another_model_starts_fresh_with_the_whole_prompt() {
    let h = failing_once(on());
    h.worker.script("build", vec![left("s1"), left("s1")]);
    assert_eq!(h.run(&mission(vec![at(Tier::Work)])).outcome, RunOutcome::Accepted);
    let sent = h.worker.requests_for("build");
    assert_eq!((sent[0].model.as_str(), sent[1].model.as_str()), ("claude-sonnet-5-5", "claude-opus-5-5"));
    assert_eq!(sessions(&h), [None, None]);
    assert!(sent[1].prompt.contains("## Your phase: build") && sent[1].prompt.contains("## Standing rules"), "{}", sent[1].prompt);
}

#[test]
fn a_retry_after_an_attempt_that_left_no_session_id_starts_fresh() {
    let h = failing_once(on());
    h.worker.script("build", vec![Step { text: "tried".into(), ..Step::done() }, left("s2")]);
    assert_eq!(h.run(&mission(vec![at(Tier::Think)])).outcome, RunOutcome::Accepted);
    assert_eq!(sessions(&h), [None, None]);
    assert!(h.worker.requests_for("build")[1].prompt.contains("## Your phase: build"));
}

#[test]
fn a_retry_after_an_attempt_that_produced_nothing_starts_fresh() {
    // It finished, said nothing, spent no tokens, and still left an id: there is nothing in that session to go on from.
    let h = failing_once(on());
    h.worker.script("build", vec![Step { text: String::new(), cost: None, session: Some("s1".into()), ..Step::done() }, left("s2")]);
    assert_eq!(h.run(&mission(vec![at(Tier::Think)])).outcome, RunOutcome::Accepted);
    assert_eq!(sessions(&h), [None, None]);
}

#[test]
fn with_the_switch_off_a_same_model_retry_with_a_session_still_starts_fresh_as_before() {
    let h = failing_once(base_policy());
    h.worker.script("build", vec![left("s1"), left("s1")]);
    assert_eq!(h.run(&mission(vec![at(Tier::Think)])).outcome, RunOutcome::Accepted);
    assert_eq!(sessions(&h), [None, None]);
    assert!(h.worker.requests_for("build")[1].prompt.contains("## Your phase: build"));
}

#[test]
fn a_codex_retry_never_resumes_whatever_the_switch_says_and_the_log_says_so_once() {
    for empty_model_name in [false, true] {
        let mut h = failing_once(on());
        if empty_model_name {
            // As nk starts it with NK_CODEX_MODEL unset: every Codex tier has the empty name, so the model is the same on every tier.
            for tier in [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex] {
                h.policy.clear_model(Runtime::Codex, tier);
            }
        }
        h.checker.script("tests", vec![Ok(failing("1 test failed: parse_empty")), Ok(failing("still failing")), Ok(passing())]);
        let mut p = at(Tier::Think);
        p.runtime = Some(Runtime::Codex);
        h.worker.script("build", vec![left("s1"), left("s1"), left("s1")]);
        assert_eq!(h.run(&mission(vec![p])).outcome, RunOutcome::Accepted, "{:?}", h.seq());
        let sent = h.worker.requests_for("build");
        assert_eq!(sent.len(), 3);
        assert!(sent.iter().all(|r| r.runtime == Runtime::Codex));
        assert_eq!(sessions(&h), [None, None, None], "empty model name: {empty_model_name}");
        assert!(sent[1].prompt.contains("## Your phase: build"), "a Codex retry is the whole prompt as before");
        let noted: Vec<String> = h
            .events()
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::Note { message, .. } if message.starts_with("resume-retry is on") => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(noted, ["resume-retry is on; a Codex worker does not resume"], "once in the run, not once a retry");
    }
    // Off: nothing is said. Claude: nothing is said.
    let h = failing_once(base_policy());
    let mut p = at(Tier::Think);
    p.runtime = Some(Runtime::Codex);
    h.run(&mission(vec![p]));
    assert!(!h.seq().iter().any(|s| s == "note:build"), "{:?}", h.seq());
}

#[test]
fn a_session_that_is_gone_starts_the_attempt_fresh_and_does_not_use_up_an_attempt_or_climb() {
    let h = failing_once(on());
    let mut p = at(Tier::Think);
    p.max_attempts = Some(2);
    let gone = Step { exit: WorkerExit::Crashed { exit_code: Some(1), detail: GONE_DETAIL.into() }, cost: Some(0.0), text: String::new(), session: Some("s1".into()), ..Step::done() };
    h.worker.script("build", vec![left("s1"), gone, left("s3")]);
    let summary = h.run(&mission(vec![p]));
    assert_eq!(summary.outcome, RunOutcome::Accepted, "{:?}", h.seq());
    let sent = h.worker.requests_for("build");
    assert_eq!(sent.len(), 3, "the first, the resume that found nothing, and the fresh start");
    assert_eq!(sessions(&h), [None, Some("s1".to_string()), None]);
    assert!(sent[2].prompt.contains("## Your phase: build") && sent[2].prompt.contains("1 test failed: parse_empty"), "{}", sent[2].prompt);
    assert_eq!(h.worker.tiers_for("build"), [Tier::Think, Tier::Apex, Tier::Apex], "no climb for a session that was gone");
    let said = h.events().iter().any(|e| matches!(&e.kind, EventKind::Note { message, .. } if message.contains("could not be resumed") && message.contains(GONE)));
    assert!(said, "the log says why the attempt started again from the whole prompt: {:?}", h.seq());
}

#[test]
fn a_first_attempt_that_could_not_start_is_not_taken_for_a_session_that_is_gone() {
    // Nothing was resumed, so this is the case of a worker that could not start: the phase asks once.
    let h = failing_once(on()).with_gate(&["stop"]);
    h.worker.script("build", vec![Step { exit: WorkerExit::Crashed { exit_code: Some(1), detail: GONE.into() }, cost: None, text: String::new(), ..Step::done() }]);
    h.run(&mission(vec![at(Tier::Think)]));
    let asks = h.gate.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].title, "The Claude worker could not start");
}

#[test]
fn the_rework_after_a_review_starts_fresh_even_on_the_same_model() {
    let mut h = Harness::new();
    h.policy = on();
    h.worker.script("build", vec![left("s1"), left("s1")]);
    h.worker.script("review", vec![Step::says(BLOCKED), Step::says(CLEAN)]);
    let summary = h.run(&mission(vec![at(Tier::Think), review("review", &["build"])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted, "{:?}", h.seq());
    assert_eq!(sessions(&h), [None, None]);
    assert!(h.worker.requests_for("build")[1].prompt.contains("## Review blockers you must fix"));
}

#[test]
fn a_resumed_attempt_that_started_nothing_for_another_reason_is_the_could_not_start_case_with_its_own_note() {
    // Not signed in: nothing to do with the session, so it is not "could not be resumed" and the question about a worker that could not start is asked.
    let h = failing_once(on()).with_gate(&["stop"]);
    let mut p = at(Tier::Think);
    p.max_attempts = Some(3);
    let signed_out = Step {
        exit: WorkerExit::Crashed { exit_code: Some(1), detail: "claude reported error_during_execution: Not logged in. Run /login (exit code 1)".into() },
        cost: None,
        text: String::new(),
        ..Step::done()
    };
    h.worker.script("build", vec![left("s1"), signed_out]);
    h.run(&mission(vec![p]));
    let asks = h.gate.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1, "{:?}", h.seq());
    assert_eq!(asks[0].title, "The Claude worker could not start");
    let notes: Vec<String> = h
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Note { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert!(!notes.iter().any(|m| m.contains("could not be resumed")), "{notes:?}");
    assert!(notes.iter().any(|m| m.contains("not because that session was gone") && m.contains("Not logged in")), "{notes:?}");
    assert_eq!(sessions(&h), [None, Some("s1".to_string())], "no further spawn before the question");
}

// ---------------------------------------------------------------- the switches in the log

fn notes_with(h: &Harness, start: &str) -> Vec<(Level, String)> {
    h.events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Note { level, message } if message.starts_with(start) => Some((level, message)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_run_that_uses_a_switch_writes_the_five_values_once_at_its_start_and_a_default_run_writes_none() {
    let mut h = Harness::new();
    h.policy = with(CostSwitches { terse: true, effort: "high", carry_chars: 300, ..CostSwitches::default() });
    h.run(&mission(vec![work("build", &[])]));
    let said = notes_with(&h, COST_NOTE);
    assert_eq!(said.len(), 1, "once: {said:?}");
    assert_eq!(said[0].1, "cost switches: terse on, lean-code off, effort high, carry-chars 300, resume-retry off, review-effort default");
    let seq = h.seq();
    assert!(seq.iter().position(|s| s == "workspace_ready") < seq.iter().position(|s| s == "note"), "at the start: {seq:?}");
    assert!(seq.iter().position(|s| s == "note") < seq.iter().position(|s| s == "phase_started:build"), "{seq:?}");
    let plain = Harness::new();
    plain.run(&mission(vec![work("build", &[])]));
    assert!(notes_with(&plain, COST_NOTE).is_empty(), "a default run's log is what it was before: {:?}", plain.seq());
}

/// A run that died right after its first attempt started, under `cost`.
pub(super) fn died_under(cost: CostSwitches) -> Harness {
    let spec = mission(vec![work("build", &[])]);
    let mut dry = Harness::new();
    dry.policy = with(cost);
    dry.run(&spec);
    let at = dry.seq().iter().position(|s| s == "attempt_started:build").expect("an attempt");
    let mut h = Harness::build(Some(at + 1), None, false);
    h.policy = with(cost);
    assert!(h.run_with(&spec, &CancelToken::new()).is_err());
    h
}

/// Carries the dead run on under `now`; returns the events the carry-on added.
pub(super) fn carried_on_under(h: &mut Harness, now: CostSwitches) -> Vec<Event> {
    h.policy = with(now);
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let engine = h.engine(sink.clone());
    let summary = engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let all = sink.events.lock().unwrap().clone();
    all[old.len()..].to_vec()
}

pub(super) fn differing_lines(added: &[Event]) -> Vec<String> {
    added
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Note { level: Level::Warn, message } if message.starts_with("the cost switches given now") => Some(message.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_carried_on_run_with_other_switches_than_it_started_with_says_so_in_one_line_and_uses_the_ones_given_now() {
    let started = CostSwitches { terse: true, carry_chars: 300, ..CostSwitches::default() };
    let mut h = died_under(started);
    assert_eq!(notes_with(&h, COST_NOTE).len(), 1);
    let added = carried_on_under(&mut h, CostSwitches::default());
    let said = differing_lines(&added);
    assert_eq!(said.len(), 1, "{added:?}");
    assert!(said[0].contains("terse: on -> off") && said[0].contains("carry-chars: 300 -> 1500") && said[0].contains("the ones given now are used"), "{}", said[0]);
    assert!(!said[0].contains('\n'));
    // The value given now is the one used: the attempt that was carried on has no terse rule.
    let last = h.worker.requests_for("build").pop().unwrap();
    assert!(!last.prompt.contains(TERSE_RULE), "{}", last.prompt);
}

#[test]
fn a_carried_on_run_with_the_same_switches_says_nothing_and_a_default_run_given_a_switch_says_so_too() {
    let started = CostSwitches { terse: true, ..CostSwitches::default() };
    let mut same = died_under(started);
    assert!(differing_lines(&carried_on_under(&mut same, started)).is_empty());
    // A run that wrote no note started with the defaults; given a switch now it is told, and the switch is used.
    let mut plain = died_under(CostSwitches::default());
    let added = carried_on_under(&mut plain, started);
    let said = differing_lines(&added);
    assert_eq!(said.len(), 1, "{added:?}");
    assert!(said[0].contains("terse: off -> on"), "{}", said[0]);
    assert!(plain.worker.requests_for("build").pop().unwrap().prompt.contains(TERSE_RULE));
    // Nothing differs and nothing is said for a default run carried on by default.
    let mut quiet = died_under(CostSwitches::default());
    assert!(differing_lines(&carried_on_under(&mut quiet, CostSwitches::default())).is_empty());
}
