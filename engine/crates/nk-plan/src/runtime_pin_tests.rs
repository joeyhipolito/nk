//! A plan does not choose Codex (or Claude) by itself.
//!
//! Run `run_01a1e72c72b7-00b0bf00`: the request was about Codex's trust prompt, the program whose prompt a bridge
//! reads. It named no workers, and the plan put `RUNTIME: codex` on both work phases. A person said "run" without
//! seeing the pin. The planner is told not to; the plan checker flags it anyway, because the prompt is a request and
//! the checker is code.

use super::*;
use crate::pins::pin_concerns as pins_with_thread;

/// The checker's flags for a request that starts a thread.
fn pin_concerns(goal: &str, spec: &MissionSpec) -> Vec<String> {
    pins_with_thread(goal, &[], spec)
}
use nk_core::{AttemptResult, CheckSpec, Event, PhaseKind, PhaseSpec};

/// A planner that always answers with this text.
struct Says(String);

impl Worker for Says {
    fn run(&self, _request: &WorkRequest, _sink: &dyn EventSink, _cancel: &CancelToken) -> Outcome<AttemptResult> {
        Ok(AttemptResult { exit: WorkerExit::Completed, usage: Usage::default(), session: None, final_text: self.0.clone() })
    }
}

/// A sink that takes everything.
struct Quiet;

impl EventSink for Quiet {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        Ok(Event { seq: 1, at_ms: 0, run: RunId::new(0, 0), phase: phase.cloned(), attempt, kind })
    }
}

fn phase(id: &str, runtime: Option<Runtime>) -> PhaseSpec {
    PhaseSpec {
        id: id.into(),
        kind: PhaseKind::Work,
        objective: format!("do {id}"),
        persona: None,
        skills: vec![],
        depends: vec![],
        runtime,
        tier: None,
        checks: vec![CheckSpec { name: "c".into(), argv: vec!["false".into()], timeout_secs: 5 }],
        max_attempts: None,
        timeout_secs: None,
    }
}

fn spec(phases: Vec<PhaseSpec>) -> MissionSpec {
    MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: false, phases }
}

const CODEX_PIN: &str = "The plan pins Codex workers, which the request did not ask for.";

#[test]
fn a_pin_for_a_request_that_names_no_workers_is_flagged_in_the_words_of_the_brief() {
    let goal = "Make the bridge answer Codex's trust prompt when it is shown, so a Codex session can start unattended";
    let found = pin_concerns(goal, &spec(vec![phase("fix", Some(Runtime::Codex)), phase("test", Some(Runtime::Codex))]));
    assert_eq!(found, [CODEX_PIN], "once, not once for each phase");
    let found = pin_concerns("Add a retry to the uploader", &spec(vec![phase("a", Some(Runtime::Claude))]));
    assert_eq!(found, ["The plan pins Claude workers, which the request did not ask for."]);
}

#[test]
fn a_request_that_names_the_workers_in_so_many_words_is_not_flagged() {
    let plan = spec(vec![phase("fix", Some(Runtime::Codex))]);
    for goal in [
        "Fix the parser. Use Codex workers.",
        "use codex workers for every phase",
        "Codex workers for this run, please",
        "Codex workers only",
        "Only Codex workers, please",
        "Use Codex for every phase of the fix",
        "RUNTIME: codex for both",
    ] {
        assert_eq!(pin_concerns(goal, &plan), Vec::<String>::new(), "{goal}");
    }
    let claude = spec(vec![phase("fix", Some(Runtime::Claude))]);
    assert!(pin_concerns("Claude workers for every phase, tighten the parser", &claude).is_empty());
}

#[test]
fn a_request_about_codex_or_claude_code_as_its_subject_names_no_workers() {
    let plan = spec(vec![phase("fix", Some(Runtime::Codex))]);
    for goal in [
        "Make the bridge handle Codex's trust prompt",
        "Claude Code 2.2 changed its permission prompt; update the Codex adapter to match",
        "The Codex CLI fails to load AGENTS.md in a sandbox: find out why",
    ] {
        assert_eq!(pin_concerns(goal, &plan), [CODEX_PIN], "{goal}");
    }
}

#[test]
fn naming_one_runtime_does_not_excuse_a_pin_to_the_other() {
    let plan = spec(vec![phase("a", Some(Runtime::Codex)), phase("b", Some(Runtime::Claude))]);
    let found = pin_concerns("Use Codex workers for the build", &plan);
    assert_eq!(found, ["The plan pins Claude workers, which the request did not ask for."]);
}

#[test]
fn a_plan_with_no_pin_has_nothing_to_flag() {
    assert!(pin_concerns("Make the bridge handle Codex's trust prompt", &spec(vec![phase("fix", None)])).is_empty());
}

#[test]
fn the_planner_is_told_to_write_runtime_only_when_the_request_names_the_workers() {
    let prompt = crate::prompt::build_prompt(&PlanRequest::new("Make the parser reject unterminated strings"), None, None);
    for needle in [
        "`RUNTIME`: claude or codex.",
        "ONLY when the request says which workers to use in so many words",
        "\"use Codex workers\"",
        "\"Claude workers for every phase\"",
        "about Codex or Claude Code as its subject names no workers",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}");
    }
}

#[test]
fn plan_mission_flags_a_pin_the_request_did_not_ask_for_and_not_one_it_did() {
    let pinned = "\
---
title: Trust prompt
---
PHASE: fix | OBJECTIVE: The bridge answers the trust prompt of Codex when it is shown on the screen | RUNTIME: codex | CHECK: false
PHASE: review | OBJECTIVE: Review the bridge change for correctness and missing tests | DEPENDS: fix | KIND: review | RUNTIME: codex
";
    let fenced = |m: &str| format!("```markdown\n{m}```");
    let ask = |goal: &str| {
        plan_mission(&PlanRequest::new(goal), &Says(fenced(pinned)), &Quiet, &CancelToken::new()).unwrap()
    };
    let plan = ask("Make the bridge answer Codex's trust prompt");
    assert!(plan.concerns.iter().any(|c| c == CODEX_PIN), "{:?}", plan.concerns);
    let plan = ask("Use Codex workers to make the bridge answer the trust prompt");
    assert!(!plan.concerns.iter().any(|c| c.contains("pins")), "{:?}", plan.concerns);
}

#[test]
fn words_that_only_talk_about_the_workers_do_not_ask_for_them() {
    let plan = spec(vec![phase("fix", Some(Runtime::Codex))]);
    for goal in [
        "Investigate why the Codex worker crashes",
        "Do not use Codex workers",
        "Never use Codex workers for this, and don't pin anything",
        "Use Claude workers instead of Codex workers",
        "Avoid using Codex workers here",
        "Why do the Codex workers keep dying?",
        "Stop using Codex workers",
        "The problem with Codex workers",
        "A report on Codex workers that fail to start",
        "Codex workers for some reason crash",
        "Codex workers on this Mac crash",
    ] {
        assert_eq!(pin_concerns(goal, &plan), [CODEX_PIN], "{goal}");
    }
    // A negation far from the words does not cancel them (more than five words before).
    assert!(pin_concerns("There is no time to waste on the old plan, one two three: use Codex workers", &plan).is_empty());
}

#[test]
fn what_was_said_earlier_in_the_thread_counts_and_only_what_directs() {
    let plan = spec(vec![phase("fix", Some(Runtime::Codex))]);
    let thread = vec!["joan: use Codex workers".to_string(), "nk: Done.".to_string()];
    assert!(pins_with_thread("run it", &thread, &plan).is_empty(), "said earlier in the thread");
    // The thread's talk about the workers does not count either, and neither does the bot's own plan message.
    let talk = vec!["joan: the Codex worker crashed last time".to_string(), "nk: Workers: Codex for fix.".to_string(), format!("nk: {CODEX_PIN}")];
    assert_eq!(pins_with_thread("run it", &talk, &plan), [CODEX_PIN]);
}

#[test]
fn a_request_that_names_the_runtime_it_is_about_and_asks_for_claude_pins_only_claude() {
    let goal = "Use Claude workers for every phase and no other runtime. Where this request says Codex or Claude Code, it names the program whose prompt the bridge reads.";
    assert!(pin_concerns(goal, &spec(vec![phase("fix", Some(Runtime::Claude))])).is_empty());
    assert_eq!(pin_concerns(goal, &spec(vec![phase("fix", Some(Runtime::Codex))])), [CODEX_PIN]);
}

#[test]
fn the_short_sentence_that_asks_for_claude_still_asks_for_it() {
    let plan = spec(vec![phase("fix", Some(Runtime::Claude))]);
    assert!(pin_concerns("Use Claude workers for every phase and no other runtime.", &plan).is_empty());
}

// Review fix 4 (the second independent review): three more ways a sentence can hold the words and direct nothing, or direct
// in spite of the words before it.

#[test]
fn use_codex_for_a_subject_is_not_a_direction_but_use_codex_for_every_phase_is() {
    let plan = spec(vec![phase("fix", Some(Runtime::Codex))]);
    // "use <name> for" alone was a missed flag: it said yes to a note ABOUT using Codex for one thing.
    assert_eq!(pin_concerns("Write a note about when to use Codex for code review.", &plan), [CODEX_PIN]);
    assert_eq!(pin_concerns("Use Codex for code review.", &plan), [CODEX_PIN], "a use for one thing is not every phase");
    for goal in ["Use Codex for every phase.", "Use Codex for all phases.", "Use Codex for this run."] {
        assert!(pin_concerns(goal, &plan).is_empty(), "{goal}");
    }
}

#[test]
fn a_sentence_that_only_talks_about_using_the_workers_directs_nothing() {
    let plan = spec(vec![phase("fix", Some(Runtime::Codex))]);
    for goal in [
        "Decide whether to use Codex workers for reviews.",
        "Write a note about when to use Codex workers",
        "Explain how to use Codex workers",
        "Why use Codex workers here?",
        // In doubt the pin is flagged: "if" is one of the talking words, so this direction is not taken as one even though it
        // would have been meant as one. A flag costs the reader a line, a missed flag costs a run.
        "If you can, use Codex workers.",
    ] {
        assert_eq!(pin_concerns(goal, &plan), [CODEX_PIN], "{goal}");
    }
}

#[test]
fn a_polite_request_is_a_direction_so_the_modal_verbs_are_not_talking_words() {
    let plan = spec(vec![phase("fix", Some(Runtime::Codex))]);
    for goal in [
        "Could you use Codex workers for this run?",
        "Would you use Codex workers for every phase",
        "You can use Codex workers for all phases",
        "We should use Codex workers for this run",
    ] {
        assert!(pin_concerns(goal, &plan).is_empty(), "{goal}");
    }
}

#[test]
fn a_negation_in_the_sentence_before_does_not_take_away_the_direction_of_the_next() {
    let goal = "Don't use Claude for this. Use Codex workers for every phase.";
    // Codex is asked for in the second sentence; the "don't" of the first does not reach it.
    assert!(pin_concerns(goal, &spec(vec![phase("fix", Some(Runtime::Codex))])).is_empty());
    // Claude is only mentioned, in the sentence that says not to.
    assert_eq!(pin_concerns(goal, &spec(vec![phase("fix", Some(Runtime::Claude))])), ["The plan pins Claude workers, which the request did not ask for."]);
    // The same holds for the other ends of a sentence, and a negation inside the sentence still counts.
    let plan = spec(vec![phase("fix", Some(Runtime::Codex))]);
    for goal in ["Never use Claude! Use Codex workers for this run", "Not Claude; use Codex workers for this run", "Is it slow? Use Codex workers for all phases"] {
        assert!(pin_concerns(goal, &plan).is_empty(), "{goal}");
    }
    assert_eq!(pin_concerns("Do not use Codex workers. Fix the parser.", &plan), [CODEX_PIN]);
}
