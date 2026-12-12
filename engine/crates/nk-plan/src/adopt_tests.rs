//! Tests of `adopt_mission`, `differences` and the pieces under them. The missions here are
//! written for these tests in the style of the old orchestrator's files; none is copied.

use crate::adopt::{additions, build_prompt, read_original, splice};
use crate::{AdoptRequest, Plan, adopt_mission, differences};
use nk_core::{
    AttemptResult, CancelToken, Event, EventKind, EventSink, Fault, FaultKind, Level, MissionSpec, Outcome, PhaseId,
    PhaseKind, RunId, Usage, WorkRequest, Worker, WorkerExit,
};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

// ------------------------------------------------------------------ fakes

enum Step {
    Reply(String),
    Crash,
    CancelNow,
}

struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<WorkRequest>>,
}

impl Scripted {
    fn new(steps: Vec<Step>) -> Self {
        Self { steps: Mutex::new(steps.into()), seen: Mutex::new(Vec::new()) }
    }
    fn requests(&self) -> Vec<WorkRequest> {
        self.seen.lock().unwrap().clone()
    }
}

fn result(exit: WorkerExit, text: &str, cost: Option<f64>) -> AttemptResult {
    AttemptResult {
        exit,
        usage: Usage { provider: "fake".into(), model: "fake-model".into(), input_tokens: 10, output_tokens: 5, cost_usd: cost, ..Usage::default() },
        session: None,
        final_text: text.to_string(),
    }
}

impl Worker for Scripted {
    fn run(&self, request: &WorkRequest, _sink: &dyn EventSink, cancel: &CancelToken) -> Outcome<AttemptResult> {
        self.seen.lock().unwrap().push(request.clone());
        let step = self.steps.lock().unwrap().pop_front().ok_or_else(|| Fault::internal("script ran out"))?;
        match step {
            Step::Reply(text) => Ok(result(WorkerExit::Completed, &text, Some(0.5))),
            Step::Crash => Ok(result(WorkerExit::Crashed { exit_code: Some(2), detail: "boom".into() }, "", None)),
            Step::CancelNow => {
                cancel.cancel();
                Ok(result(WorkerExit::Cancelled, "", None))
            }
        }
    }
}

#[derive(Default)]
struct Recording {
    events: Mutex<Vec<(Option<PhaseId>, Option<u32>, EventKind)>>,
}

impl EventSink for Recording {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut events = self.events.lock().unwrap();
        events.push((phase.cloned(), attempt, kind.clone()));
        Ok(Event { seq: events.len() as u64, at_ms: 0, run: RunId::new(0, 0), phase: phase.cloned(), attempt, kind })
    }
}

impl Recording {
    fn notes(&self) -> Vec<(Level, String)> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, _, kind)| match kind {
                EventKind::Note { level, message } => Some((*level, message.clone())),
                _ => None,
            })
            .collect()
    }
}

// --------------------------------------------------------------- fixtures

/// An old-style mission: prose around the phases, success stated in the objectives, no checks.
const OLD: &str = "\
---
title: Reject bad strings
status: active
---

# Reject bad strings

Context for whoever picks this up. Launch it with `orchestrator run` and no flags.

PHASE: build | OBJECTIVE: The parser rejects an unterminated string with an error that names the line. Success = `cargo test -p parser unterminated` passes | PERSONA: senior-backend-engineer | SKILLS: golang-testing | TIER: work
PHASE: verify | OBJECTIVE: Judge the parser change for correctness and missing tests by reading the diff | PERSONA: staff-code-reviewer | DEPENDS: build
";

/// The same, with a review phase whose persona does not say so.
const OLD_PLAIN_REVIEW: &str = "\
---
title: Reject bad strings
---
PHASE: build | OBJECTIVE: The parser rejects an unterminated string with an error that names the line | PERSONA: senior-backend-engineer
PHASE: verify | OBJECTIVE: Read the diff of the parser change and report anything wrong with it or untested | PERSONA: senior-backend-engineer | DEPENDS: build | KIND: work
";

const ADDITIONS: &str = "PHASE: build | CHECK: cargo test -p parser unterminated | CHECK: lint=cargo clippy -p parser -- -D warnings\n";

fn fenced(text: &str) -> String {
    format!("Here is what I found.\n\n```markdown\n{text}```\n")
}

fn request(text: &str) -> AdoptRequest {
    let mut request = AdoptRequest::new(text, "/missions/old.md");
    request.personas = vec!["senior-backend-engineer".into(), "staff-code-reviewer".into()];
    request
}

fn run(request: &AdoptRequest, steps: Vec<Step>) -> (Outcome<Plan>, Scripted, Recording) {
    let worker = Scripted::new(steps);
    let sink = Recording::default();
    let outcome = adopt_mission(request, &worker, &sink, &CancelToken::new());
    (outcome, worker, sink)
}

fn has(found: &[String], needle: &str) -> bool {
    found.iter().any(|c| c.contains(needle))
}

fn original(text: &str) -> MissionSpec {
    read_original(text, Path::new("/missions/old.md")).unwrap()
}

fn original_fault(text: &str) -> String {
    read_original(text, Path::new("/missions/old.md")).unwrap_err().message
}

fn parsed(text: &str) -> MissionSpec {
    nk_spec::parse_mission(text, Path::new("/missions/old.md")).unwrap()
}

/// The differences between two texts, reading the first leniently and the second as it is.
fn diff(before: &str, after: &str) -> Vec<String> {
    differences(&original(before), before, &parsed(after), after)
}

// ------------------------------------------------------- adopting a mission

#[test]
fn a_mission_with_no_checks_is_adopted_first_time_from_an_additions_reply() {
    let (outcome, worker, sink) = run(&request(OLD), vec![Step::Reply(fenced(&format!("{ADDITIONS}PHASE: verify | KIND: review\n")))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 1);
    let build = &plan.spec.phases[0];
    assert_eq!(build.checks.len(), 2);
    assert_eq!(build.checks[0].argv, ["bash", "-o", "pipefail", "-c", "cargo test -p parser unterminated"]);
    assert_eq!(build.checks[1].name, "lint");
    assert_eq!(plan.spec.phases[1].kind, PhaseKind::Review);
    // The saved text is the original with only the phase lines touched, and it parses back.
    for kept in ["status: active", "# Reject bad strings", "Context for whoever picks this up.", "SKILLS: golang-testing | TIER: work"] {
        assert!(plan.text.contains(kept), "lost {kept:?}:\n{}", plan.text);
    }
    assert_eq!(nk_spec::parse_mission(&plan.text, Path::new("/missions/old.md")).unwrap(), plan.spec);
    assert_eq!(differences(&original(OLD), OLD, &plan.spec, &plan.text), Vec::<String>::new());
    assert_eq!(plan.usage.cost_usd, Some(0.5));
    let sent = &worker.requests()[0];
    assert!(!sent.may_write);
    assert!(sent.prompt.contains("Judge the parser change for correctness"), "the whole original goes in the prompt");
    assert_eq!(sink.notes().len(), 1);
    assert!(sink.notes()[0].1.contains("adopted a mission with 2 phases (try 1)"), "{:?}", sink.notes());
}

#[test]
fn a_reply_with_the_whole_file_is_accepted_when_only_checks_were_added() {
    let whole = OLD.replace(
        "| SKILLS: golang-testing | TIER: work",
        "| SKILLS: golang-testing | TIER: work | CHECK: cargo test -p parser unterminated",
    );
    let (outcome, _, _) = run(&request(OLD), vec![Step::Reply(fenced(&whole))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 1);
    assert_eq!(plan.spec.phases[0].checks.len(), 1);
    assert_eq!(plan.text, whole);
}

#[test]
fn a_reply_that_rewrote_an_objective_goes_back_with_the_difference_named() {
    let rewritten = OLD
        .replace("rejects an unterminated string with an error that names the line.", "reports bad strings.")
        .replace("| SKILLS: golang-testing", "| CHECK: cargo test -p parser | SKILLS: golang-testing");
    let (outcome, worker, sink) =
        run(&request(OLD), vec![Step::Reply(fenced(&rewritten)), Step::Reply(fenced(ADDITIONS))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 2);
    let second = &worker.requests()[1].prompt;
    assert!(second.contains("phase `build`: the objective was changed; keep it word for word"), "{second}");
    assert!(second.contains("reports bad strings."), "the reply is repeated back");
    assert!(second.contains("Original: \"The parser rejects an unterminated string"), "{second}");
    assert_eq!(sink.notes()[0].0, Level::Warn);
}

#[test]
fn a_reply_that_dropped_a_phase_is_sent_back() {
    let dropped = "---\ntitle: Reject bad strings\nstatus: active\n---\nPHASE: build | OBJECTIVE: The parser rejects an unterminated string with an error that names the line. Success = `cargo test -p parser unterminated` passes | PERSONA: senior-backend-engineer | SKILLS: golang-testing | TIER: work | CHECK: cargo test -p parser\n";
    let (outcome, worker, _) = run(&request(OLD), vec![Step::Reply(fenced(dropped)), Step::Reply(fenced(ADDITIONS))]);
    outcome.unwrap();
    assert!(worker.requests()[1].prompt.contains("phase `verify` is missing"), "{}", worker.requests()[1].prompt);
}

#[test]
fn an_old_style_review_phase_becomes_kind_review_and_needs_no_checks() {
    let reply = "PHASE: build | CHECK: cargo test -p parser\nPHASE: verify | KIND: review\n";
    let (outcome, _, _) = run(&request(OLD_PLAIN_REVIEW), vec![Step::Reply(fenced(reply))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.spec.phases[1].kind, PhaseKind::Review);
    assert!(plan.spec.phases[1].checks.is_empty());
    // The old `KIND: work` on that line was replaced, not repeated.
    assert_eq!(plan.text.matches("KIND:").count(), 1, "{}", plan.text);
    assert!(plan.text.contains("DEPENDS: build") && plan.text.contains("| KIND: review"), "{}", plan.text);
}

#[test]
fn a_document_phase_stays_work_with_checks_on_its_file() {
    let old = "\
PHASE: research | OBJECTIVE: Write NOTES.md with a section per option and a recommendation at the end of the file | PERSONA: researcher
";
    let reply = "PHASE: research | CHECK: test -s NOTES.md && grep -q '## Recommendation' NOTES.md\n";
    let (outcome, _, _) = run(&request(old), vec![Step::Reply(fenced(reply))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.spec.phases[0].kind, PhaseKind::Work);
    assert_eq!(plan.spec.phases[0].checks.len(), 1);
    assert!(!has(&plan.concerns, "file exists"), "{:?}", plan.concerns);
}

#[test]
fn a_phase_whose_only_check_is_that_a_file_exists_is_named_in_the_concerns() {
    let old = "\
PHASE: research | OBJECTIVE: Write NOTES.md with a section per option and a recommendation at the end of the file | PERSONA: researcher
";
    let (outcome, _, _) = run(&request(old), vec![Step::Reply(fenced("PHASE: research | CHECK: test -s NOTES.md\n"))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.concerns.iter().filter(|c| c.contains("file exists")).count(), 1, "{:?}", plan.concerns);
    assert!(has(&plan.concerns, "phase `research`: the only check is that a file exists"), "{:?}", plan.concerns);
}

#[test]
fn an_objective_that_asks_for_the_outside_world_raises_its_concern() {
    let old = "\
PHASE: build | OBJECTIVE: The parser rejects an unterminated string with an error that names the line | PERSONA: senior-backend-engineer
PHASE: finish | OBJECTIVE: Close ISS-123 with `tracker update`, push the branch to origin and open a pull request | PERSONA: senior-backend-engineer | DEPENDS: build
";
    let reply = "PHASE: build | CHECK: cargo test -p parser\nPHASE: finish | CHECK: git log -1 --format=%s | grep -q parser\n";
    let (outcome, _, _) = run(&request(old), vec![Step::Reply(fenced(reply))]);
    let plan = outcome.unwrap();
    assert!(
        has(&plan.concerns, "phase `finish`: the objective asks for a tracker change, a push, a pull request"),
        "{:?}",
        plan.concerns
    );
    assert!(has(&plan.concerns, "nk deliver"), "{:?}", plan.concerns);
}

#[test]
fn the_existing_concerns_still_apply_to_an_adopted_mission() {
    // A check that always passes, on a phase whose objective is long enough.
    let (outcome, _, _) = run(&request(OLD), vec![Step::Reply(fenced("PHASE: build | CHECK: true\n"))]);
    let plan = outcome.unwrap();
    assert!(has(&plan.concerns, "always passes"), "{:?}", plan.concerns);
}

#[test]
fn a_persona_that_is_not_available_is_a_concern_not_a_rejection() {
    let mut req = request(OLD);
    req.personas = vec!["staff-code-reviewer".into()];
    let (outcome, _, _) = run(&req, vec![Step::Reply(fenced(ADDITIONS))]);
    let plan = outcome.unwrap();
    assert_eq!(plan.tries, 1);
    assert!(has(&plan.concerns, "the persona `senior-backend-engineer` is not one of the available personas"), "{:?}", plan.concerns);
}

#[test]
fn a_mission_that_never_becomes_valid_fails_with_the_last_complaint_and_reply() {
    let bad = "PHASE: build | OBJECTIVE: Something else entirely that I made up on my own | CHECK: cargo test\n";
    let steps = (0..3).map(|_| Step::Reply(fenced(bad))).collect();
    let (outcome, worker, _) = run(&request(OLD), steps);
    let fault = outcome.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("no valid mission after 3 tries"), "{}", fault.message);
    assert!(fault.message.contains("phase `build`: the objective was changed"), "{}", fault.message);
    assert!(fault.message.contains("Something else entirely"), "the reply is carried: {}", fault.message);
    assert_eq!(worker.requests().len(), 3);
}

#[test]
fn a_worker_that_crashes_every_time_is_an_io_fault() {
    let mut req = request(OLD);
    req.max_tries = 2;
    let (outcome, _, _) = run(&req, vec![Step::Crash, Step::Crash]);
    let fault = outcome.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Io);
    assert!(fault.message.contains("crashed"), "{}", fault.message);
}

#[test]
fn cancel_stops_at_once_and_before_the_first_run() {
    let (outcome, worker, _) = run(&request(OLD), vec![Step::CancelNow, Step::Reply(fenced(ADDITIONS))]);
    assert_eq!(outcome.unwrap_err().kind, FaultKind::Cancelled);
    assert_eq!(worker.requests().len(), 1);

    let worker = Scripted::new(vec![Step::Reply(fenced(ADDITIONS))]);
    let token = CancelToken::new();
    token.cancel();
    let outcome = adopt_mission(&request(OLD), &worker, &Recording::default(), &token);
    assert_eq!(outcome.unwrap_err().kind, FaultKind::Cancelled);
    assert!(worker.requests().is_empty());
}

#[test]
fn an_original_that_cannot_be_read_fails_before_any_worker_runs() {
    let broken = "PHASE: a | OBJECTIVE: Do the first thing in full | CHECK: true\nPHASE: b | OBJECTIVE: Do the second thing | DEPENDS: ghost | CHECK: true\n";
    let (outcome, worker, _) = run(&request(broken), vec![Step::Reply(fenced(ADDITIONS))]);
    let fault = outcome.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("`ghost`"), "{}", fault.message);
    assert!(worker.requests().is_empty());
    // A fault that is not about checks keeps the parser's exact line number, with no note.
    let message = original_fault("# t\nPHASE: a | OBJECTIVE: x | CHECK: true | DEPENDS: ghost\n");
    assert!(message.contains("line 2") && message.contains("`ghost`") && !message.contains("too high"), "{message}");
}

#[test]
fn an_original_with_a_later_fault_is_reported_with_a_note_about_the_line_count() {
    let text = "PHASE: a | OBJECTIVE: Do the first thing in full\nPHASE: b | OBJECTIVE: Do the second | DEPENDS: ghost\n";
    let message = original_fault(text);
    assert!(message.contains("`ghost`") && message.contains("counted 3 too high"), "{message}");
    let with_front = format!("---\ntitle: t\n---\n{text}");
    assert!(original_fault(&with_front).contains("counted 1 too high"));
}

#[test]
fn a_later_allow_unchecked_false_does_not_stop_the_original_being_read() {
    let text = "---\nallow_unchecked: false\n---\nPHASE: a | OBJECTIVE: Do the first thing in full detail\n";
    assert_eq!(original(text).phases.len(), 1);
}

#[test]
fn an_original_that_already_has_checks_is_read_as_it_is() {
    let text = "PHASE: a | OBJECTIVE: Do the first thing in full detail | CHECK: cargo test\n";
    let spec = original(text);
    assert_eq!(spec.phases[0].checks.len(), 1);
    assert!(!spec.allow_unchecked);
}

#[test]
fn the_worker_stands_in_the_missions_own_repo_when_the_request_names_none() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        "---\ntitle: T\nrepo: {}\n---\nPHASE: build | OBJECTIVE: The parser rejects an unterminated string with an error naming the line\n",
        dir.path().display()
    );
    let (outcome, worker, _) = run(&request(&text), vec![Step::Reply(fenced("PHASE: build | CHECK: cargo test\n"))]);
    outcome.unwrap();
    assert_eq!(worker.requests()[0].workdir, dir.path());
    assert!(worker.requests()[0].prompt.contains(&format!("The repository is at `{}`", dir.path().display())));
}

#[test]
fn a_request_repo_that_is_not_a_folder_is_refused_before_any_worker_runs() {
    let mut req = request(OLD);
    req.repo = Some("/definitely/not/here".into());
    let (outcome, worker, _) = run(&req, vec![Step::Reply(fenced(ADDITIONS))]);
    assert_eq!(outcome.unwrap_err().kind, FaultKind::Invalid);
    assert!(worker.requests().is_empty());
}

#[test]
fn additions_for_a_phase_that_does_not_exist_or_with_other_keys_are_sent_back() {
    let (outcome, worker, _) = run(
        &request(OLD),
        vec![
            Step::Reply(fenced("PHASE: ghost | CHECK: cargo test\n")),
            Step::Reply(fenced("PHASE: build | TIER: apex | CHECK: cargo test\n")),
            Step::Reply(fenced(ADDITIONS)),
        ],
    );
    assert_eq!(outcome.unwrap().tries, 3);
    let requests = worker.requests();
    assert!(requests[1].prompt.contains("`ghost` is not a phase of this mission; the phases are: build, verify"), "{}", requests[1].prompt);
    assert!(requests[2].prompt.contains("may carry only CHECK and KIND, not TIER"), "{}", requests[2].prompt);
}

#[test]
fn a_reply_with_a_phase_that_still_has_no_check_is_sent_back_by_the_parser() {
    let reply = "PHASE: verify | KIND: review\n";
    let (outcome, worker, _) = run(&request(OLD), vec![Step::Reply(fenced(reply)), Step::Reply(fenced(ADDITIONS))]);
    outcome.unwrap();
    assert!(worker.requests()[1].prompt.contains("work phase `build` has no CHECK"), "{}", worker.requests()[1].prompt);
}

#[test]
fn the_prompt_carries_the_mission_the_rules_and_both_answer_shapes() {
    let prompt = build_prompt(&request(OLD), None, None);
    for needle in [
        "Context for whoever picks this up.",
        "----- mission file -----",
        "FAILS before the work and PASSES after it",
        "word for word",
        "Success =",
        "becomes `KIND: review`",
        "cannot push, open pull requests, deploy, send messages or change the tracker",
        "PHASE: build | CHECK: cargo test -p parser",
        "Answering with the whole mission file also works",
        "staff-code-reviewer",
        "## The mission file format",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}");
    }
    assert!(!prompt.contains("previous reply"));
}

// ------------------------------------------------------- the additions shape

#[test]
fn a_block_of_whole_phase_lines_is_not_additions_and_a_block_of_check_lines_is() {
    assert!(additions("PHASE: a | OBJECTIVE: x | CHECK: y").unwrap().is_none());
    assert!(additions("just words\nnothing else").unwrap().is_none());
    assert_eq!(additions("PHASE: a | CHECK: x\nPHASE: b | KIND: review").unwrap().unwrap().len(), 2);
    // A front matter or comment lines around the additions are ignored.
    assert_eq!(additions("---\ntitle: t\n---\nnote\nPHASE: a | CHECK: x").unwrap().unwrap().len(), 1);
}

#[test]
fn splicing_adds_checks_at_the_end_and_keeps_pipes_and_every_other_line() {
    let adds = additions("PHASE: build | CHECK: tests=cargo test -p parser | tail -5 | CHECK: test -s out.txt").unwrap().unwrap();
    let text = splice(OLD, &adds).unwrap();
    assert!(
        text.contains("| SKILLS: golang-testing | TIER: work | CHECK: tests=cargo test -p parser | tail -5 | CHECK: test -s out.txt\n"),
        "{text}"
    );
    let spec = parsed(&text);
    assert_eq!(spec.phases[0].checks.len(), 2);
    assert_eq!(spec.phases[0].checks[0].argv.last().unwrap(), "cargo test -p parser | tail -5");
    // Every line that is not a phase line is as it was.
    let lines = |t: &str| t.lines().filter(|l| !l.starts_with("PHASE:")).map(String::from).collect::<Vec<_>>();
    assert_eq!(lines(&text), lines(OLD));
}

#[test]
fn splicing_matches_a_phase_by_its_normalised_id_and_skips_examples_inside_fences() {
    let old = "\
Format:
```
PHASE: build | OBJECTIVE: an example, not a phase
```
PHASE: Build The Parser | OBJECTIVE: The parser rejects an unterminated string with an error naming its line
";
    let adds = additions("PHASE: build-the-parser | CHECK: cargo test").unwrap().unwrap();
    let text = splice(old, &adds).unwrap();
    assert!(text.contains("naming its line | CHECK: cargo test\n"), "{text}");
    assert!(text.contains("PHASE: build | OBJECTIVE: an example, not a phase\n```"), "the example is untouched:\n{text}");
    // The example is not a phase of the mission, so it cannot be named.
    let err = splice(old, &additions("PHASE: build | CHECK: cargo test").unwrap().unwrap()).unwrap_err();
    assert!(err.contains("the phases are: build-the-parser"), "{err}");
}

#[test]
fn two_additions_lines_for_one_phase_are_both_applied_and_the_last_kind_wins() {
    let adds = additions("PHASE: verify | CHECK: a\nPHASE: verify | CHECK: b | KIND: work").unwrap().unwrap();
    let text = splice(OLD_PLAIN_REVIEW, &adds).unwrap();
    let verify = text.lines().find(|l| l.starts_with("PHASE: verify")).unwrap();
    assert!(verify.ends_with("| CHECK: a | CHECK: b | KIND: work"), "{verify}");
    assert_eq!(verify.matches("KIND:").count(), 1);
}

// ------------------------------------------------------- the comparison function

const BASE: &str = "\
---
title: T
status: active
---
# T

Some context.

PHASE: build | OBJECTIVE: The parser rejects a bad string with an error naming the line | PERSONA: engineer | SKILLS: a,b | TIER: work | RUNTIME: claude | ATTEMPTS: 2 | TIMEOUT: 600 | CHECK: cargo test
PHASE: verify | OBJECTIVE: Read the diff and report problems with it | PERSONA: engineer | DEPENDS: build | KIND: review
";

fn changed(from: &str, to: &str) -> Vec<String> {
    assert!(BASE.contains(from), "the fixture has no {from:?}");
    diff(BASE, &BASE.replace(from, to))
}

#[test]
fn an_unchanged_mission_and_an_added_check_and_a_changed_kind_are_not_differences() {
    assert_eq!(diff(BASE, BASE), Vec::<String>::new());
    assert_eq!(changed("| CHECK: cargo test", "| CHECK: cargo test | CHECK: cargo clippy"), Vec::<String>::new());
    assert_eq!(
        changed("| CHECK: cargo test", "| CHECK: cargo clippy | CHECK: cargo test"),
        Vec::<String>::new(),
        "checks are matched by command, not by the position that names them"
    );
    assert_eq!(changed("| KIND: review", "| KIND: work | CHECK: cargo test"), Vec::<String>::new());
}

#[test]
fn a_phase_that_is_missing_or_added_is_named() {
    let without_verify: String = BASE.lines().filter(|l| !l.starts_with("PHASE: verify")).map(|l| format!("{l}\n")).collect();
    assert_eq!(diff(BASE, &without_verify), ["phase `verify` is missing; keep every phase"]);
    let extra = format!("{BASE}PHASE: extra | OBJECTIVE: Something nobody asked for at all | CHECK: true\n");
    assert_eq!(diff(BASE, &extra), ["phase `extra` was added; add no phases"]);
}

#[test]
fn each_changed_phase_field_is_named() {
    let cases = [
        ("a bad string with an error naming the line", "a bad string", "phase `build`: the objective was changed"),
        ("| PERSONA: engineer | SKILLS", "| PERSONA: architect | SKILLS", "the persona changed from `engineer` to `architect`"),
        ("| SKILLS: a,b", "| SKILLS: a", "the skills changed from [a, b] to [a]"),
        ("| DEPENDS: build | KIND: review", "| KIND: work | CHECK: x", "the dependencies changed from [build] to []"),
        ("| TIER: work", "| TIER: apex", "the tier changed from work to apex"),
        ("| RUNTIME: claude", "| RUNTIME: codex", "the runtime changed from Some(Claude) to Some(Codex)"),
        ("| ATTEMPTS: 2", "| ATTEMPTS: 5", "ATTEMPTS changed from Some(2) to Some(5)"),
        ("| TIMEOUT: 600", "| TIMEOUT: 60", "TIMEOUT changed from Some(600) to Some(60)"),
    ];
    for (from, to, expect) in cases {
        let found = changed(from, to);
        assert_eq!(found.len(), 1, "{from} -> {found:?}");
        assert!(found[0].contains(expect), "{from} -> {found:?}");
    }
}

#[test]
fn an_objective_is_compared_word_for_word_and_shown_cut() {
    let long = "word ".repeat(100);
    let before = format!("PHASE: a | OBJECTIVE: {long}\n");
    let after = format!("PHASE: a | OBJECTIVE: {long}more | CHECK: true\n");
    let found = diff(&before, &after);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains('…'), "long objectives are cut: {}", found[0]);
    assert!(found[0].chars().count() < 500, "{}", found[0]);
}

#[test]
fn a_removed_or_changed_check_is_named_by_its_command() {
    let with_check = "PHASE: a | OBJECTIVE: Do the whole thing and prove it | CHECK: cargo test -p a\n";
    assert_eq!(diff(with_check, &with_check.replace("cargo test -p a", "cargo test")).len(), 1);
    let removed = "PHASE: a | OBJECTIVE: Do the whole thing and prove it | CHECK: cargo build\n";
    let found = diff(with_check, removed);
    assert_eq!(found, ["phase `a`: the check `cargo test -p a` that the original had is missing or changed; keep existing checks"]);
}

#[test]
fn a_changed_front_matter_line_is_named() {
    let found = changed("status: active", "status: done");
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().any(|d| d.starts_with("the front matter changed; removed: \"status: active\"")), "{found:?}");
    assert!(found.iter().any(|d| d.contains("added: \"status: done\"")), "{found:?}");
    let found = changed("title: T", "title: T\nallow_unchecked: true");
    assert_eq!(found, ["the front matter changed; added: \"allow_unchecked: true\""]);
    // A front matter that was not there is added.
    let found = diff(
        "PHASE: a | OBJECTIVE: Do the thing and prove it works | CHECK: x\n",
        "---\ntitle: t\n---\nPHASE: a | OBJECTIVE: Do the thing and prove it works | CHECK: x\n",
    );
    assert!(found.iter().any(|d| d.starts_with("the front matter changed")), "{found:?}");
}

#[test]
fn changed_removed_added_and_reordered_free_text_is_named() {
    let found = changed("Some context.", "Other context.");
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].starts_with("the text outside the phase lines changed; removed: \"Some context.\""), "{found:?}");
    assert!(found[1].contains("added: \"Other context.\""), "{found:?}");

    let found = changed("Some context.\n", "");
    assert_eq!(found, ["the text outside the phase lines changed; removed: \"Some context.\""]);

    let found = changed("Some context.\n", "Some context.\nMore words.\n");
    assert_eq!(found, ["the text outside the phase lines changed; added: \"More words.\""]);

    let found = changed("# T\n\nSome context.", "Some context.\n\n# T");
    assert_eq!(found, ["the text outside the phase lines was reordered; keep it as it is"]);
}

#[test]
fn blank_lines_trailing_spaces_and_the_place_of_a_phase_are_not_differences() {
    let spaced = BASE.replace("Some context.", "Some context.   \n\n\n");
    assert_eq!(diff(BASE, &spaced), Vec::<String>::new());
    let two = "PHASE: a | OBJECTIVE: Do the first thing in full detail | CHECK: x\nPHASE: b | OBJECTIVE: Do the second thing in full detail | CHECK: y\n";
    let swapped = "PHASE: b | OBJECTIVE: Do the second thing in full detail | CHECK: y\nPHASE: a | OBJECTIVE: Do the first thing in full detail | CHECK: x\n";
    assert_eq!(diff(two, swapped), Vec::<String>::new());
}

#[test]
fn text_inside_a_code_fence_is_free_text_even_when_it_looks_like_a_phase() {
    let before = "```\nPHASE: example | OBJECTIVE: not real\n```\nPHASE: a | OBJECTIVE: Do the first thing in full detail | CHECK: x\n";
    let after = "```\nPHASE: example | OBJECTIVE: edited\n```\nPHASE: a | OBJECTIVE: Do the first thing in full detail | CHECK: x\n";
    let found = diff(before, after);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("the text outside the phase lines changed"), "{found:?}");
}

#[test]
fn more_than_five_changed_lines_are_listed_five_and_counted() {
    let body: String = (1..=8).map(|n| format!("line {n}\n")).collect();
    let before = format!("{body}PHASE: a | OBJECTIVE: Do the first thing in full detail | CHECK: x\n");
    let after = "PHASE: a | OBJECTIVE: Do the first thing in full detail | CHECK: x\n";
    let found = diff(&before, after);
    assert_eq!(found.len(), 1);
    assert!(found[0].ends_with("and 3 more"), "{}", found[0]);
    assert_eq!(found[0].matches("\"line ").count(), 5);
}
