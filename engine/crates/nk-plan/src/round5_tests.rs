//! Round 5: the prompt's two new rules, and the two new concerns seen through `adopt_mission`
//! with a scripted worker. The mission is written for these tests in the style of the old
//! orchestrator's files; it is not copied from anyone's.

use crate::adopt::build_prompt;
use crate::{AdoptRequest, adopt_mission};
use nk_core::{
    AttemptResult, CancelToken, Event, EventKind, EventSink, Outcome, PhaseId, RunId, Usage, WorkRequest, Worker, WorkerExit,
};
use std::sync::Mutex;

const OLD: &str = "\
---
title: Zoom fixes
---

Context for whoever picks this up.

PHASE: fix | OBJECTIVE: Fix the two findings in the list above and nothing else, in order. For each: make the smallest change that resolves it, run the proof named for it, and commit with the message given; a test goes in the same commit. Check after the last commit: `./scripts/verify.sh` exits 0 and `git status --porcelain` is empty. Done = exactly two new commits in order, tree clean, gate green. Must NOT push. | PERSONA: senior-frontend-engineer
";

/// What the first real adoption produced: narrower checks, and nothing that runs the gate script.
const NARROW: &str = "PHASE: fix | CHECK: unit=cd web && npx vitest run | CHECK: types=cd web && npx tsc --noEmit | CHECK: e2e=cd web && npx playwright test";
const WITH_GATE: &str = "PHASE: fix | CHECK: unit=cd web && npx vitest run | CHECK: gate=./scripts/verify.sh";

struct Replies(Mutex<Vec<String>>);

impl Worker for Replies {
    fn run(&self, _request: &WorkRequest, _sink: &dyn EventSink, _cancel: &CancelToken) -> Outcome<AttemptResult> {
        let mut left = self.0.lock().unwrap();
        let text = if left.len() > 1 { left.remove(0) } else { left[0].clone() };
        Ok(AttemptResult {
            exit: WorkerExit::Completed,
            usage: Usage::default(),
            session: None,
            final_text: format!("Here are the additions.\n\n```markdown\n{text}\n```\n"),
        })
    }
}

struct Quiet;

impl EventSink for Quiet {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        Ok(Event { seq: 1, at_ms: 0, run: RunId::new(0, 0), phase: phase.cloned(), attempt, kind })
    }
}

fn adopt(reply: &str) -> crate::Plan {
    let worker = Replies(Mutex::new(vec![reply.to_string()]));
    let request = AdoptRequest::new(OLD, "zoom.md");
    adopt_mission(&request, &worker, &Quiet, &CancelToken::new()).unwrap()
}

#[test]
fn the_prompt_says_a_named_command_is_a_check_word_for_word_beside_the_narrower_ones() {
    let prompt = build_prompt(&AdoptRequest::new(OLD, "zoom.md"), None, None);
    for needle in [
        "5. When an objective names a command and says it must exit 0 or pass",
        "that command is a check, written word for word, IN ADDITION to any narrower checks",
        "do not stand in for the command the objective names",
        "A command the objective only mentions",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}");
    }
}

#[test]
fn the_prompt_says_not_to_write_checks_about_commits_or_the_state_of_git() {
    let prompt = build_prompt(&AdoptRequest::new(OLD, "zoom.md"), None, None);
    for needle in [
        "cannot commit, make or switch branches, stash or tag either",
        "one commit per attempt",
        "`nk deliver --merge`",
        "Do not write checks about commits or the state of git",
        "the number of commits, a commit message, `git status` being clean, a branch name, a tag, a stash",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}");
    }
    // The older rules are still there, and the numbering has no gap.
    assert!(prompt.contains("cannot push, open pull requests, deploy, send messages or change the tracker"));
    for number in 1..=9 {
        assert!(prompt.contains(&format!("\n{number}. ")), "rule {number} is missing");
    }
}

#[test]
fn the_first_real_adoption_now_raises_the_gate_script_and_the_commits() {
    let plan = adopt(NARROW);
    assert_eq!(plan.tries, 1);
    let named: Vec<&String> = plan.concerns.iter().filter(|c| c.contains("verify.sh") || c.contains("a number of commits")).collect();
    assert_eq!(named.len(), 2, "{:?}", plan.concerns);
    assert!(plan.concerns.iter().any(|c| c.contains("names `./scripts/verify.sh` as what must pass")), "{:?}", plan.concerns);
    assert!(
        plan.concerns.iter().any(|c| c.contains("phase `fix`: the objective asks for a commit, a commit message, a clean working tree, a number of commits")),
        "{:?}",
        plan.concerns
    );
    // The original objective is untouched: only checks were added.
    assert!(plan.text.contains("Check after the last commit: `./scripts/verify.sh` exits 0"));
    assert!(plan.text.contains("CHECK: unit=cd web && npx vitest run"));
}

#[test]
fn with_the_gate_script_added_as_a_check_only_the_commits_concern_is_left() {
    let plan = adopt(WITH_GATE);
    assert!(!plan.concerns.iter().any(|c| c.contains("verify.sh")), "{:?}", plan.concerns);
    assert!(plan.concerns.iter().any(|c| c.contains("a number of commits")), "{:?}", plan.concerns);
}
