//! `nk timeline`: a tree of a run, as plain text or as nested JSON.
//!
//! Phases at the top; under each phase its attempts (with model, duration and cost) and any
//! question put to a person; under each attempt the commit, its checks and its review
//! verdict. Every time comes from the events' own timestamps. An attempt's duration is its
//! worker's run; the commit, checks and review verdict that belong to it happen after the
//! worker has ended, so they start when the attempt ends or later, but always inside the
//! phase. Text and JSON are built from the same [`Span`]s, so they cannot disagree.
//!
//! Two facts come from [`crate::facts`]: how each check stood before the work (a note on the
//! check, and under a phase accepted with every check already passing one line saying its
//! checks proved nothing), and each review warning (one line under the verdict). A run that
//! recorded where it works has one more line under the heading (and a `place` field on the
//! run node in JSON): see [`crate::where_line`].

use crate::facts::{Baselines, PROVED_NOTHING, warning_line};
use crate::fmt;
use crate::narrate::{exit_text, fail_reason, kind_word, runtime_word, tier_word};
use crate::where_line::place_line;
use nk_core::{Event, EventKind, PhaseId, PhaseKind, PhaseOutcome, RunOutcome, WorkerExit};
use nk_log::RunState;
use serde_json::{Value, json};

/// An item under an attempt, in the order it happened.
enum Item {
    Change { at: u64, commit: String, files: u32, insertions: u32, deletions: u32 },
    /// `place` is the machine the check ran on when that was not this Mac; `None` for a check that ran here.
    Check { name: String, started: Option<u64>, passed: Option<bool>, exit_code: Option<i32>, duration_ms: Option<u64>, finished_at: Option<u64>, place: Option<String> },
    Review { at: u64, passed: bool, blockers: Vec<String>, warnings: Vec<String>, after_ms: Option<u64> },
}

struct Attempt {
    number: u32,
    started: u64,
    finished: Option<u64>,
    model: String,
    tier: &'static str,
    runtime: &'static str,
    exit: Option<WorkerExit>,
    cost: Option<Option<f64>>,
    items: Vec<Item>,
}

struct Question {
    title: String,
    asked: u64,
    answer: Option<(String, String, u64)>,
}

enum Child {
    Attempt(Attempt),
    Question(Question),
}

struct Span {
    id: PhaseId,
    kind: Option<PhaseKind>,
    started: Option<u64>,
    finished: Option<u64>,
    outcome: Option<PhaseOutcome>,
    skipped: Option<String>,
    rework: bool,
    children: Vec<Child>,
}

/// The index of the span of `id` that is still open, or a new one when there is none.
fn open_span(spans: &mut Vec<Span>, id: &PhaseId, at: u64) -> usize {
    if let Some(i) = spans.iter().rposition(|s| &s.id == id && s.finished.is_none() && s.skipped.is_none()) {
        return i;
    }
    let rework = spans.iter().any(|s| &s.id == id);
    spans.push(Span { id: id.clone(), kind: None, started: Some(at), finished: None, outcome: None, skipped: None, rework, children: Vec::new() });
    spans.len() - 1
}

/// Groups the events into phase spans. A phase that runs again after a review sent work
/// back gets a second span, marked as rework.
fn build_spans(events: &[Event]) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    for event in events {
        let Some(id) = event.phase.as_ref() else { continue };
        let at = event.at_ms;
        match &event.kind {
            EventKind::PhaseStarted { kind } => {
                // A start always opens a new span, even if an older one never finished.
                let rework = spans.iter().any(|s| &s.id == id);
                spans.push(Span { id: id.clone(), kind: Some(*kind), started: Some(at), finished: None, outcome: None, skipped: None, rework, children: Vec::new() });
            }
            EventKind::PhaseFinished { outcome } => {
                let i = open_span(&mut spans, id, at);
                spans[i].finished = Some(at);
                spans[i].outcome = Some(outcome.clone());
            }
            EventKind::PhaseSkipped { why } => {
                let i = open_span(&mut spans, id, at);
                spans[i].skipped = Some(fail_reason(why));
                spans[i].finished = Some(at);
            }
            EventKind::AttemptStarted { runtime, model, tier, .. } => {
                let i = open_span(&mut spans, id, at);
                spans[i].children.push(Child::Attempt(Attempt {
                    number: event.attempt.unwrap_or(0),
                    started: at,
                    finished: None,
                    model: model.clone(),
                    tier: tier_word(*tier),
                    runtime: runtime_word(*runtime),
                    exit: None,
                    cost: None,
                    items: Vec::new(),
                }));
            }
            EventKind::AttemptFinished { result } => {
                if let Some(attempt) = attempt_mut(&mut spans, id, event.attempt) {
                    attempt.finished = Some(at);
                    attempt.exit = Some(result.exit.clone());
                    attempt.cost = Some(result.usage.cost_usd);
                }
            }
            EventKind::ChangeRecorded { commit, files_changed, insertions, deletions } => {
                if let Some(attempt) = attempt_mut(&mut spans, id, event.attempt) {
                    attempt.items.push(Item::Change { at, commit: commit.clone(), files: *files_changed, insertions: *insertions, deletions: *deletions });
                }
            }
            EventKind::CheckStarted { check, .. } => {
                if let Some(attempt) = attempt_mut(&mut spans, id, event.attempt) {
                    attempt.items.push(Item::Check { name: check.clone(), started: Some(at), passed: None, exit_code: None, duration_ms: None, finished_at: None, place: None });
                }
            }
            EventKind::CheckFinished { check, passed, exit_code, duration_ms, place, .. } => {
                if let Some(attempt) = attempt_mut(&mut spans, id, event.attempt) {
                    let waiting = attempt.items.iter_mut().rev().find_map(|item| match item {
                        Item::Check { name, passed: None, .. } if name == check => Some(item),
                        _ => None,
                    });
                    match waiting {
                        Some(Item::Check { passed: p, exit_code: e, duration_ms: d, finished_at: f, place: pl, .. }) => {
                            *pl = place.clone();
                            *p = Some(*passed);
                            *e = *exit_code;
                            *d = Some(*duration_ms);
                            *f = Some(at);
                        }
                        _ => attempt.items.push(Item::Check {
                            name: check.clone(),
                            started: None,
                            passed: Some(*passed),
                            exit_code: *exit_code,
                            duration_ms: Some(*duration_ms),
                            finished_at: Some(at),
                            place: place.clone(),
                        }),
                    }
                }
            }
            EventKind::ReviewFinished { passed, blockers, warnings, .. } => {
                if let Some(attempt) = attempt_mut(&mut spans, id, event.attempt) {
                    let after_ms = attempt.finished.map(|end| at.saturating_sub(end));
                    attempt.items.push(Item::Review { at, passed: *passed, blockers: blockers.clone(), warnings: warnings.clone(), after_ms });
                }
            }
            EventKind::HumanAsked { ask } => {
                let i = open_span(&mut spans, id, at);
                spans[i].children.push(Child::Question(Question { title: ask.title.clone(), asked: at, answer: None }));
            }
            EventKind::HumanAnswered { answer } => {
                let i = open_span(&mut spans, id, at);
                let waiting = spans[i].children.iter_mut().rev().find_map(|c| match c {
                    Child::Question(q) if q.answer.is_none() => Some(q),
                    _ => None,
                });
                if let Some(q) = waiting {
                    q.answer = Some((answer.answer.clone(), answer.by.clone(), at.saturating_sub(q.asked)));
                }
            }
            _ => {}
        }
    }
    spans
}

/// The attempt with this number in the phase's newest span.
fn attempt_mut<'a>(spans: &'a mut [Span], id: &PhaseId, number: Option<u32>) -> Option<&'a mut Attempt> {
    let span = spans.iter_mut().rev().find(|s| &s.id == id)?;
    span.children.iter_mut().rev().find_map(|child| match child {
        Child::Attempt(a) if Some(a.number) == number => Some(a),
        _ => None,
    })
}

/// Whether the span is a work phase that was accepted although every check of its last
/// attempt already passed before the work. Needs a baseline for every one of those checks.
fn proved_nothing(span: &Span, baselines: &Baselines) -> bool {
    if span.kind != Some(PhaseKind::Work) || span.outcome != Some(PhaseOutcome::Passed) {
        return false;
    }
    let last = span.children.iter().rev().find_map(|child| match child {
        Child::Attempt(a) => Some(a),
        Child::Question(_) => None,
    });
    let Some(last) = last else { return false };
    baselines.all_passed_before(
        &span.id,
        last.items.iter().filter_map(|item| match item {
            Item::Check { name, .. } => Some(name.as_str()),
            _ => None,
        }),
    )
}

// ------------------------------------------------------------------------- the text

/// A line of the tree and what hangs under it.
struct Node {
    label: String,
    children: Vec<Node>,
}

impl Node {
    fn leaf(label: String) -> Node {
        Node { label, children: Vec::new() }
    }
}

fn check_result_text(passed: Option<bool>, exit_code: Option<i32>) -> String {
    match passed {
        None => "running".to_string(),
        Some(true) => "passed".to_string(),
        Some(false) => match exit_code {
            Some(code) => format!("FAILED (exit {code})"),
            None => "FAILED (no exit code)".to_string(),
        },
    }
}

fn attempt_node(a: &Attempt, phase: &PhaseId, baselines: &Baselines, rework: bool) -> Node {
    let model = if a.model.is_empty() { "default model" } else { a.model.as_str() };
    let state = a.exit.as_ref().map(exit_text).unwrap_or_else(|| "running".to_string());
    let took = a.finished.map(|end| format!(", {}", fmt::duration(end.saturating_sub(a.started)))).unwrap_or_default();
    let cost = a.cost.map(|cost| format!(", {}", fmt::cost(cost))).unwrap_or_default();
    let children = a
        .items
        .iter()
        .map(|item| match item {
            Item::Change { commit, files, insertions, deletions, .. } => {
                Node::leaf(format!("change {}: {}, +{insertions} -{deletions}", fmt::short_commit(commit), fmt::count(*files as usize, "file")))
            }
            Item::Check { name, passed, exit_code, duration_ms, place, .. } => {
                // A check that ran on another machine says which, after its time; one that ran here says nothing more.
                let took = duration_ms.map(|ms| format!(", {}", fmt::duration(ms))).unwrap_or_default() + &place.as_ref().map(|machine| format!(" on {machine}")).unwrap_or_default();
                let before = baselines.note_for(phase, name, rework).map(|note| format!(" ({note})")).unwrap_or_default();
                Node::leaf(format!("check {name}: {}{took}{before}", check_result_text(*passed, *exit_code)))
            }
            Item::Review { passed, blockers, warnings, after_ms, .. } => {
                let took = after_ms.map(|ms| format!(", verdict read {} after the reviewer ended", fmt::duration(ms))).unwrap_or_default();
                let result = if *passed { "passed".to_string() } else { format!("blocked, {}", fmt::count(blockers.len(), "blocker")) };
                let mut children: Vec<Node> = blockers.iter().map(|b| Node::leaf(format!("blocker: {}", fmt::clip(b, 160)))).collect();
                children.extend(warnings.iter().map(|w| Node::leaf(format!("warning: {}", warning_line(w)))));
                Node { label: format!("review: {result}, {}{took}", fmt::count(warnings.len(), "warning")), children }
            }
        })
        .collect();
    Node { label: format!("attempt {} on {model} ({}, {}): {state}{took}{cost}", a.number, a.tier, a.runtime), children }
}

fn span_node(span: &Span, baselines: &Baselines) -> Node {
    let kind = span.kind.map(|k| format!(" [{}]", kind_word(k))).unwrap_or_default();
    let rework = if span.rework { " (rework)" } else { "" };
    let took = match (span.started, span.finished) {
        (Some(start), Some(end)) => format!(" in {}", fmt::duration(end.saturating_sub(start))),
        _ => String::new(),
    };
    let state = if let Some(why) = &span.skipped {
        format!("skipped: {why}")
    } else {
        match &span.outcome {
            Some(PhaseOutcome::Passed) => format!("passed{took}"),
            Some(PhaseOutcome::Failed { why }) => format!("FAILED{took}: {}", fail_reason(why)),
            None => "running".to_string(),
        }
    };
    let mut children: Vec<Node> = span
        .children
        .iter()
        .map(|child| match child {
            Child::Attempt(a) => attempt_node(a, &span.id, baselines, span.rework),
            Child::Question(q) => match &q.answer {
                Some((text, by, waited)) => Node::leaf(format!("question: {} -> {text} (by {by}), waited {}", q.title, fmt::duration(*waited))),
                None => Node::leaf(format!("question: {} -> waiting for an answer", q.title)),
            },
        })
        .collect();
    if proved_nothing(span, baselines) {
        children.push(Node::leaf(PROVED_NOTHING.to_string()));
    }
    Node { label: format!("{}{kind}{rework} {state}", span.id), children }
}

fn draw(node: &Node, prefix: &str, last: bool, out: &mut Vec<String>) {
    out.push(format!("{prefix}{}{}", if last { "└─ " } else { "├─ " }, node.label));
    let next = format!("{prefix}{}", if last { "   " } else { "│  " });
    for (i, child) in node.children.iter().enumerate() {
        draw(child, &next, i + 1 == node.children.len(), out);
    }
}

/// The tree for a run's events, as text.
pub(crate) fn timeline_text(events: &[Event]) -> String {
    if events.is_empty() {
        return "no events yet".to_string();
    }
    let state = RunState::fold(events);
    let id = state.run.as_ref().map(|r| r.as_str()).unwrap_or("-");
    let outcome = match &state.outcome {
        Some(RunOutcome::Accepted) => "accepted".to_string(),
        Some(RunOutcome::Cancelled) => "cancelled".to_string(),
        Some(RunOutcome::Failed { .. }) => "failed".to_string(),
        None => "running".to_string(),
    };
    let duration = state.duration_ms().map(|ms| format!(", {}", fmt::duration(ms))).unwrap_or_default();
    let mut lines = vec![format!("{id}  {}  [{outcome}{duration}, {}]", state.title.as_deref().unwrap_or("-"), fmt::run_cost(state.cost_usd, events))];
    if let Some(place) = place_line(&state) {
        lines.push(format!("place: {place}"));
    }
    let baselines = Baselines::from_events(events);
    let spans = build_spans(events);
    for (i, span) in spans.iter().enumerate() {
        draw(&span_node(span, &baselines), "", i + 1 == spans.len(), &mut lines);
    }
    lines.join("\n")
}

// ------------------------------------------------------------------------- the JSON

/// A node of the JSON tree. `start_ms` is a Unix time in milliseconds, as in the log.
/// `duration_ms` is `null` while the thing is still going (or was never finished), and `0`
/// for something that happens at one moment (a commit, a blocker, a skip).
fn json_node(kind: &str, name: String, status: &str, start_ms: u64, duration_ms: Option<u64>, extra: Value, children: Vec<Value>) -> Value {
    let mut node = json!({
        "kind": kind,
        "name": name,
        "status": status,
        "start_ms": start_ms,
        "duration_ms": duration_ms,
        "children": children,
    });
    if let (Some(map), Value::Object(more)) = (node.as_object_mut(), extra) {
        map.extend(more);
    }
    node
}

fn item_json(item: &Item, phase: &PhaseId, baselines: &Baselines) -> Value {
    match item {
        Item::Change { at, commit, files, insertions, deletions } => json_node(
            "change",
            fmt::short_commit(commit),
            "recorded",
            *at,
            Some(0),
            json!({"commit": commit, "files_changed": files, "insertions": insertions, "deletions": deletions}),
            vec![],
        ),
        Item::Check { name, started, passed, exit_code, duration_ms, finished_at, place } => {
            // A check with no start event is placed so that it ends when it was reported.
            let start = started.or_else(|| finished_at.zip(*duration_ms).map(|(end, took)| end.saturating_sub(took))).unwrap_or(0);
            let status = match passed {
                None => "running",
                Some(true) => "passed",
                Some(false) => "failed",
            };
            // `baseline` says how the check stood before the work: "passed", "failed", or null.
            let baseline = baselines.passed(phase, name).map(|p| if p { "passed" } else { "failed" });
            let mut extra = json!({"exit_code": exit_code, "baseline": baseline});
            // `place` is there only for a check that ran on another machine; a check that ran here has the node it always had.
            if let (Some(machine), Some(fields)) = (place, extra.as_object_mut()) {
                fields.insert("place".to_string(), json!(machine));
            }
            json_node("check", name.clone(), status, start, *duration_ms, extra, vec![])
        }
        Item::Review { at, passed, blockers, warnings, after_ms } => {
            let start = at.saturating_sub(after_ms.unwrap_or(0));
            let mut children: Vec<Value> = blockers.iter().map(|b| json_node("blocker", b.clone(), "open", *at, Some(0), json!({}), vec![])).collect();
            children.extend(warnings.iter().map(|w| json_node("warning", warning_line(w), "noted", *at, Some(0), json!({}), vec![])));
            json_node(
                "review",
                "review".to_string(),
                if *passed { "passed" } else { "blocked" },
                start,
                *after_ms,
                json!({"blockers": blockers.len(), "warnings": warnings.len()}),
                children,
            )
        }
    }
}

fn exit_word(exit: &WorkerExit) -> &'static str {
    match exit {
        WorkerExit::Completed => "completed",
        WorkerExit::Crashed { .. } => "crashed",
        WorkerExit::TimedOut => "timed_out",
        WorkerExit::Cancelled => "cancelled",
    }
}

fn attempt_json(a: &Attempt, phase: &PhaseId, baselines: &Baselines) -> Value {
    let duration = a.finished.map(|end| end.saturating_sub(a.started));
    let status = a.exit.as_ref().map(exit_word).unwrap_or("running");
    let extra = json!({
        "attempt": a.number,
        "model": a.model,
        "tier": a.tier,
        "runtime": a.runtime,
        "cost_usd": a.cost.flatten(),
        "detail": a.exit.as_ref().map(exit_text),
    });
    json_node("attempt", format!("attempt {}", a.number), status, a.started, duration, extra, a.items.iter().map(|item| item_json(item, phase, baselines)).collect())
}

fn span_json(span: &Span, baselines: &Baselines) -> Value {
    let start = span.started.unwrap_or(0);
    let duration = span.finished.map(|end| end.saturating_sub(start));
    let (status, why) = if let Some(why) = &span.skipped {
        ("skipped", Some(why.clone()))
    } else {
        match &span.outcome {
            Some(PhaseOutcome::Passed) => ("passed", None),
            Some(PhaseOutcome::Failed { why }) => ("failed", Some(fail_reason(why))),
            None => ("running", None),
        }
    };
    let children = span
        .children
        .iter()
        .map(|child| match child {
            Child::Attempt(a) => attempt_json(a, &span.id, baselines),
            Child::Question(q) => {
                let (status, extra) = match &q.answer {
                    Some((text, by, _)) => ("answered", json!({"answer": text, "answered_by": by})),
                    None => ("waiting", json!({})),
                };
                json_node("question", q.title.clone(), status, q.asked, q.answer.as_ref().map(|a| a.2), extra, vec![])
            }
        })
        .collect();
    let extra = json!({
        "phase_kind": span.kind.map(kind_word),
        "rework": span.rework,
        "reason": why,
        "checks_proved_nothing": proved_nothing(span, baselines),
    });
    json_node("phase", span.id.to_string(), status, start, duration, extra, children)
}

/// The tree for a run's events as nested JSON: a `run` node whose children are phases,
/// whose children are attempts and questions, whose children are changes, checks and
/// reviews. Every node has `kind`, `name`, `status`, `start_ms`, `duration_ms` and
/// `children`; some add fields of their own. The `run` node also has `place` (where the run
/// works and where its work is meant to land: `repository`, `machine`, `base_ref`, `target`
/// and `target_commit`, each left out when not known), `null` for a run that recorded none.
/// For a log with no events the `run` node has a `null` id and no children.
pub(crate) fn timeline_json(events: &[Event]) -> Value {
    let state = RunState::fold(events);
    let status = match &state.outcome {
        Some(RunOutcome::Accepted) => "accepted",
        Some(RunOutcome::Failed { .. }) => "failed",
        Some(RunOutcome::Cancelled) => "cancelled",
        None => "running",
    };
    let extra = json!({
        "run": state.run.as_ref().map(|r| r.as_str()),
        "title": state.title,
        "cost_usd": state.cost_usd,
        "place": state.place,
    });
    let baselines = Baselines::from_events(events);
    let children = build_spans(events).iter().map(|span| span_json(span, &baselines)).collect();
    json_node(
        "run",
        state.title.clone().unwrap_or_default(),
        status,
        state.started_at_ms.unwrap_or(0),
        state.duration_ms(),
        extra,
        children,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::narrate::tests::{event, finished, scripted_run};
    use nk_core::{FailReason, HumanAnswer, HumanAsk, Runtime, Tier};

    /// A run with a review blocker, a question, a rework span, a timeout and a skip.
    fn busy_run() -> Vec<Event> {
        let ask = HumanAsk { ask_id: "ask-1".into(), title: "Accept anyway?".into(), detail: String::new(), options: vec!["accept anyway".into(), "stop".into()] };
        let answer = HumanAnswer { ask_id: "ask-1".into(), answer: "stop".into(), by: "joan".into() };
        vec![
            event(1, 0, None, None, EventKind::RunStarted { title: "M".into(), repo: None, phases: vec!["build".into(), "review".into(), "ship".into()], spec: nk_core::MissionSpec { title: "M".into(), repo: None, base: None, allow_unchecked: false, phases: vec![] }, effort_recorded: false }),
            event(2, 10, Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work }),
            event(3, 20, Some("build"), Some(1), EventKind::AttemptStarted { runtime: Runtime::Codex, model: String::new(), tier: Tier::Quick, effort: None }),
            event(4, 120, Some("build"), Some(1), finished(None, WorkerExit::Completed)),
            event(5, 130, Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
            event(6, 140, Some("review"), None, EventKind::PhaseStarted { kind: PhaseKind::Review }),
            event(7, 150, Some("review"), Some(1), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None }),
            event(8, 450, Some("review"), Some(1), finished(Some(0.1), WorkerExit::Completed)),
            event(9, 455, Some("review"), Some(1), EventKind::ReviewFinished { passed: false, blockers: vec!["null deref".into()], warnings: vec![], earlier: Vec::new(), open_in_work: Vec::new(), open_elsewhere: Vec::new() }),
            event(10, 460, Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work }),
            event(11, 470, Some("build"), Some(2), EventKind::AttemptStarted { runtime: Runtime::Codex, model: String::new(), tier: Tier::Work, effort: None }),
            event(12, 500, Some("build"), Some(2), finished(None, WorkerExit::TimedOut)),
            event(13, 510, Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: FailReason::TimedOut } }),
            event(14, 520, Some("review"), None, EventKind::HumanAsked { ask }),
            event(15, 4_520, Some("review"), None, EventKind::HumanAnswered { answer }),
            event(16, 4_530, Some("review"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: FailReason::Rejected { by: "joan".into() } } }),
            event(17, 4_540, Some("ship"), None, EventKind::PhaseSkipped { why: FailReason::DependencyFailed { phase: "review".into() } }),
            event(18, 4_550, None, None, EventKind::RunFinished { outcome: RunOutcome::Failed { phase: Some("review".into()), why: FailReason::Rejected { by: "joan".into() } } }),
        ]
    }

    #[test]
    fn the_scripted_run_draws_exact_nesting_and_durations() {
        let expected = "\
run_x  Build it  [accepted, 1m05s, $0.7500]
└─ build [work] passed in 7.9s
   ├─ attempt 1 on claude-sonnet-5-5 (work, claude): completed, 3.0s, $0.2500
   │  ├─ change 01234567: 1 file, +4 -0
   │  └─ check tests: FAILED (exit 1), 1.2s
   └─ attempt 2 on claude-opus-5-5 (think, claude): completed, 3.0s, $0.5000
      └─ check tests: passed, 250ms";
        assert_eq!(timeline_text(&scripted_run()), expected);
    }

    #[test]
    fn reviews_questions_rework_and_skips_are_drawn() {
        let expected = "\
run_x  M  [failed, 4.5s, at least $0.1000 (2 attempts with no cost reported)]
├─ build [work] passed in 120ms
│  └─ attempt 1 on default model (quick, codex): completed, 100ms, cost unknown
├─ review [review] FAILED in 4.3s: stopped by joan
│  ├─ attempt 1 on m (work, claude): completed, 300ms, $0.1000
│  │  └─ review: blocked, 1 blocker, 0 warnings, verdict read 5ms after the reviewer ended
│  │     └─ blocker: null deref
│  └─ question: Accept anyway? -> stop (by joan), waited 4.0s
├─ build [work] (rework) FAILED in 50ms: timed out
│  └─ attempt 2 on default model (work, codex): timed out, 30ms, cost unknown
└─ ship skipped: dependency `review` did not pass";
        assert_eq!(timeline_text(&busy_run()), expected);
    }

    #[test]
    fn an_unfinished_run_shows_running_parts() {
        let mut ev = scripted_run();
        ev.truncate(10);
        let text = timeline_text(&ev);
        assert!(text.starts_with("run_x  Build it  [running, "), "{text}");
        assert!(text.contains("build [work] running"), "{text}");
        assert!(text.contains("attempt 2 on claude-opus-5-5 (think, claude): running"), "{text}");
    }

    #[test]
    fn a_check_that_never_reported_is_shown_as_running() {
        let mut ev = scripted_run();
        ev.truncate(8);
        let text = timeline_text(&ev);
        assert!(text.contains("check tests: running"), "{text}");
    }

    #[test]
    fn an_empty_log_has_no_tree() {
        assert_eq!(timeline_text(&[]), "no events yet");
        let value = timeline_json(&[]);
        assert!(value["run"].is_null());
        assert_eq!(value["children"], json!([]));
    }

    // ---- where the run works

    /// The scripted run with the place its workspace was made from written after the workspace.
    fn placed_run() -> Vec<Event> {
        let mut events = scripted_run();
        let at = events.iter().position(|e| matches!(e.kind, EventKind::WorkspaceReady { .. })).unwrap() + 1;
        events.insert(
            at,
            event(
                0,
                50,
                None,
                None,
                EventKind::PlaceRecorded {
                    repository: Some(nk_core::Named { id: Some("repo_1".into()), name: "crew".into() }),
                    machine: Some(nk_core::Named { id: None, name: "Joan's MacBook".into() }),
                    base_ref: Some("lead/trunk".into()),
                    target: Some("lead/trunk".into()),
                    target_commit: Some("abc".into()),
                },
            ),
        );
        events
    }

    #[test]
    fn a_run_that_recorded_its_place_says_it_under_the_heading_and_a_run_without_one_does_not() {
        let text = timeline_text(&placed_run());
        let mut lines = text.lines();
        assert!(lines.next().unwrap().starts_with("run_x  Build it  [accepted"), "{text}");
        assert_eq!(
            lines.next().unwrap(),
            "place: works in crew, from lead/trunk at abc, on Joan's MacBook; meant to land in lead/trunk (at abc when it started)"
        );
        assert!(lines.next().unwrap().starts_with("└─ build"), "{text}");
        assert!(!timeline_text(&scripted_run()).contains("place:"));
    }

    #[test]
    fn the_json_of_a_run_node_carries_the_place_fields() {
        let tree = timeline_json(&placed_run());
        assert_eq!(tree["place"]["base_ref"], "lead/trunk");
        assert_eq!(tree["place"]["target"], "lead/trunk");
        assert_eq!(tree["place"]["target_commit"], "abc");
        assert_eq!(tree["place"]["repository"]["name"], "crew");
        assert_eq!(tree["place"]["machine"]["name"], "Joan's MacBook");
        assert!(timeline_json(&scripted_run())["place"].is_null());
    }

    // ---- checks on another machine

    /// The scripted run with the machine its `tests` check ran on written on the check's finished event.
    fn run_with_check_place(place: Option<&str>) -> Vec<Event> {
        let mut events = scripted_run();
        for event in &mut events {
            if let EventKind::CheckFinished { place: slot, .. } = &mut event.kind {
                *slot = place.map(str::to_string);
            }
        }
        events
    }

    #[test]
    fn remote_checks_a_check_that_ran_on_another_machine_says_on_it_after_its_time_and_one_that_ran_here_says_nothing_more() {
        let there = timeline_text(&run_with_check_place(Some("nk-checks")));
        let line = there.lines().find(|l| l.contains("check tests")).unwrap().to_string();
        assert!(line.contains(" on nk-checks"), "{line}");
        assert!(line.find("on nk-checks") > line.find("passed"), "after the result and the time: {line}");
        let here = timeline_text(&run_with_check_place(None));
        assert!(!here.contains(" on nk-checks"), "{here}");
        assert_eq!(here, timeline_text(&scripted_run()), "a log with no place reads as it always did");
        let tree = timeline_json(&run_with_check_place(Some("nk-checks")));
        let text = serde_json::to_string(&tree).unwrap();
        assert!(text.contains("\"place\":\"nk-checks\""), "{text}");
        assert!(!serde_json::to_string(&timeline_json(&run_with_check_place(None))).unwrap().contains("\"place\":\"nk-checks\""));
    }

    // ---- baselines and warnings

    /// The scripted run with a baseline for its `tests` check written before the first attempt.
    /// (The numbers of the events do not matter to the tree; the order does.)
    fn with_baseline(passed: bool) -> Vec<Event> {
        let mut events = scripted_run();
        let at = events.iter().position(|e| matches!(e.kind, EventKind::AttemptStarted { .. })).unwrap();
        events.insert(
            at,
            event(0, 1_250, Some("build"), None, EventKind::BaselineFinished { check: "tests".into(), passed, exit_code: Some(i32::from(!passed)), duration_ms: 90, output_tail: String::new(), place: None }),
        );
        events
    }

    #[test]
    fn a_check_says_how_it_stood_before_the_work() {
        let text = timeline_text(&with_baseline(false));
        assert!(text.contains("check tests: FAILED (exit 1), 1.2s (failed before the work)"), "{text}");
        assert!(text.contains("check tests: passed, 250ms (failed before the work)"), "{text}");
        assert!(!text.contains("proved nothing"), "a check that failed first proves something: {text}");
        let plain = timeline_text(&scripted_run());
        assert!(!plain.contains("before the work"), "a log with no baseline says nothing: {plain}");
    }

    #[test]
    fn a_phase_accepted_with_every_check_already_passing_says_its_checks_proved_nothing() {
        let text = timeline_text(&with_baseline(true));
        assert!(text.contains("check tests: passed, 250ms (already passed before the work)"), "{text}");
        let last = text.lines().last().unwrap();
        assert_eq!(last, "   └─ its checks proved nothing: every one already passed before the work", "{text}");
        let tree = timeline_json(&with_baseline(true));
        assert_eq!(tree["children"][0]["checks_proved_nothing"], true);
        assert_eq!(timeline_json(&with_baseline(false))["children"][0]["checks_proved_nothing"], false);
    }

    /// A phase that was passed, sent back by a review and started again. Its check passed before the first attempt.
    #[test]
    fn a_rework_attempts_check_is_not_said_to_have_passed_before_the_work() {
        let check = |seq, at, attempt| event(seq, at, Some("build"), Some(attempt), EventKind::CheckFinished { check: "tests".into(), passed: true, exit_code: Some(0), duration_ms: 10, output_tail: String::new(), place: None });
        let attempt = |seq, at, number| event(seq, at, Some("build"), Some(number), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None });
        let events = vec![
            event(1, 0, None, None, EventKind::RunStarted { title: "M".into(), repo: None, phases: vec!["build".into()], spec: nk_core::MissionSpec { title: "M".into(), repo: None, base: None, allow_unchecked: false, phases: vec![] }, effort_recorded: false }),
            event(2, 5, Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work }),
            event(3, 6, Some("build"), None, EventKind::BaselineFinished { check: "tests".into(), passed: true, exit_code: Some(0), duration_ms: 9, output_tail: String::new(), place: None }),
            attempt(4, 10, 1),
            check(5, 20, 1),
            event(6, 30, Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
            event(7, 40, Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work }),
            attempt(8, 50, 2),
            check(9, 60, 2),
            event(10, 70, Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
        ];
        let text = timeline_text(&events);
        let checks: Vec<&str> = text.lines().filter(|l| l.contains("check tests")).collect();
        assert_eq!(checks.len(), 2, "{text}");
        assert!(checks[0].ends_with("(already passed before the work)"), "the first attempt keeps its words: {text}");
        assert!(checks[1].ends_with("(passed before the first attempt; this is a rework)"), "the rework says what it is: {text}");
        assert!(!checks[1].contains("already passed before the work"), "{text}");
    }

    #[test]
    fn json_checks_carry_their_baseline() {
        let tree = timeline_json(&with_baseline(false));
        let attempts = tree["children"][0]["children"].as_array().unwrap();
        assert_eq!(attempts[0]["children"][1]["baseline"], "failed");
        assert_eq!(attempts[1]["children"][0]["baseline"], "failed");
        let none = timeline_json(&scripted_run());
        assert!(none["children"][0]["children"][0]["children"][1]["baseline"].is_null());
    }

    #[test]
    fn a_reviews_warnings_are_listed_one_line_each_under_its_verdict() {
        let mut events = busy_run();
        events[8] = event(
            9,
            455,
            Some("review"),
            Some(1),
            EventKind::ReviewFinished { passed: true, blockers: vec![], warnings: vec!["rename `x`\nbecause it is vague".into(), "no test for the empty case".into()], earlier: Vec::new(), open_in_work: Vec::new(), open_elsewhere: Vec::new() },
        );
        let text = timeline_text(&events);
        assert!(text.contains("review: passed, 2 warnings, verdict read 5ms after the reviewer ended"), "{text}");
        assert!(text.contains("│  │     ├─ warning: rename `x`\n"), "{text}");
        assert!(text.contains("│  │     └─ warning: no test for the empty case\n"), "{text}");
        assert!(!text.contains("because it is vague"), "only the first line of a warning: {text}");
        let tree = timeline_json(&events);
        let verdict = &tree["children"][1]["children"][0]["children"][0];
        assert_eq!(verdict["warnings"], 2);
        assert_eq!((verdict["children"][0]["kind"].as_str(), verdict["children"][0]["name"].as_str()), (Some("warning"), Some("rename `x`")));
    }

    // ---- JSON

    #[test]
    fn json_for_the_scripted_run_has_exact_times_at_every_level() {
        let tree = timeline_json(&scripted_run());
        assert_eq!(tree["kind"], "run");
        assert_eq!(tree["run"], "run_x");
        assert_eq!(tree["title"], "Build it");
        assert_eq!(tree["status"], "accepted");
        assert_eq!((tree["start_ms"].as_u64(), tree["duration_ms"].as_u64()), (Some(1_000), Some(65_000)));
        assert_eq!(tree["cost_usd"], 0.75);

        let build = &tree["children"][0];
        assert_eq!((build["kind"].as_str(), build["name"].as_str(), build["status"].as_str()), (Some("phase"), Some("build"), Some("passed")));
        assert_eq!((build["start_ms"].as_u64(), build["duration_ms"].as_u64()), (Some(1_200), Some(7_900)));
        assert_eq!((build["phase_kind"].as_str(), build["rework"].as_bool()), (Some("work"), Some(false)));

        let first = &build["children"][0];
        assert_eq!((first["kind"].as_str(), first["attempt"].as_u64(), first["model"].as_str(), first["tier"].as_str()), (Some("attempt"), Some(1), Some("claude-sonnet-5-5"), Some("work")));
        assert_eq!((first["start_ms"].as_u64(), first["duration_ms"].as_u64()), (Some(1_300), Some(3_000)));
        assert_eq!((first["status"].as_str(), first["cost_usd"].as_f64()), (Some("completed"), Some(0.25)));

        let change = &first["children"][0];
        assert_eq!((change["kind"].as_str(), change["start_ms"].as_u64(), change["duration_ms"].as_u64()), (Some("change"), Some(4_400), Some(0)));
        assert_eq!((change["commit"].as_str(), change["files_changed"].as_u64()), (Some("0123456789abcdef"), Some(1)));

        let check = &first["children"][1];
        assert_eq!((check["kind"].as_str(), check["name"].as_str(), check["status"].as_str()), (Some("check"), Some("tests"), Some("failed")));
        assert_eq!((check["start_ms"].as_u64(), check["duration_ms"].as_u64(), check["exit_code"].as_i64()), (Some(4_410), Some(1_200), Some(1)));

        // The second attempt's check has no start event: it is placed to end when reported.
        let late = &build["children"][1]["children"][0];
        assert_eq!((late["start_ms"].as_u64(), late["duration_ms"].as_u64(), late["status"].as_str()), (Some(8_750), Some(250), Some("passed")));
    }

    #[test]
    fn json_for_a_busy_run_covers_reviews_questions_rework_skips_and_unknowns() {
        let tree = timeline_json(&busy_run());
        let phases = tree["children"].as_array().unwrap();
        let names: Vec<(&str, &str)> = phases.iter().map(|p| (p["name"].as_str().unwrap(), p["status"].as_str().unwrap())).collect();
        assert_eq!(names, [("build", "passed"), ("review", "failed"), ("build", "failed"), ("ship", "skipped")]);
        assert_eq!(phases[2]["rework"], true);
        assert_eq!(phases[2]["reason"], "timed out");
        assert_eq!(phases[2]["children"][0]["status"], "timed_out");
        assert!(phases[0]["children"][0]["cost_usd"].is_null(), "an attempt with no cost is null, not zero");
        assert!(tree["cost_usd"].is_null());

        let review = &phases[1];
        assert_eq!((review["start_ms"].as_u64(), review["duration_ms"].as_u64()), (Some(140), Some(4_390)));
        let attempt = &review["children"][0];
        let verdict = &attempt["children"][0];
        assert_eq!((verdict["kind"].as_str(), verdict["status"].as_str(), verdict["start_ms"].as_u64(), verdict["duration_ms"].as_u64()), (Some("review"), Some("blocked"), Some(450), Some(5)));
        assert_eq!(verdict["children"][0]["kind"], "blocker");
        assert_eq!(verdict["children"][0]["name"], "null deref");
        let question = &review["children"][1];
        assert_eq!((question["kind"].as_str(), question["status"].as_str(), question["start_ms"].as_u64(), question["duration_ms"].as_u64()), (Some("question"), Some("answered"), Some(520), Some(4_000)));
        assert_eq!((question["answer"].as_str(), question["answered_by"].as_str()), (Some("stop"), Some("joan")));

        let skipped = &phases[3];
        assert_eq!((skipped["start_ms"].as_u64(), skipped["duration_ms"].as_u64()), (Some(4_540), Some(0)));
        assert_eq!(skipped["reason"], "dependency `review` did not pass");
    }

    #[test]
    fn running_things_have_a_null_duration() {
        let mut ev = scripted_run();
        ev.truncate(10);
        let tree = timeline_json(&ev);
        assert!(tree["duration_ms"].is_null());
        let build = &tree["children"][0];
        assert_eq!(build["status"], "running");
        assert!(build["duration_ms"].is_null());
        let second = &build["children"][1];
        assert_eq!(second["status"], "running");
        assert!(second["duration_ms"].is_null());
    }

    /// Checks the rules a drawing program relies on. Every node has the six fields. A
    /// finished node lies inside the nearest finished run or phase above it. Anything under
    /// an attempt starts no earlier than the attempt (the worker has ended by then, so it
    /// may run past the attempt's own end, but never past the phase's).
    fn check_node(node: &Value, within: Option<(u64, u64)>, not_before: u64) -> usize {
        for key in ["kind", "name", "status", "start_ms", "duration_ms", "children"] {
            assert!(node.get(key).is_some(), "node without `{key}`: {node}");
        }
        let start = node["start_ms"].as_u64().unwrap();
        assert!(start >= not_before, "{} starts at {start}, before its parent at {not_before}", node["name"]);
        let span = node["duration_ms"].as_u64().map(|d| (start, start + d));
        if let (Some((outer_start, outer_end)), Some((s, e))) = (within, span) {
            assert!(s >= outer_start && e <= outer_end, "{} [{s}, {e}] is outside [{outer_start}, {outer_end}]", node["name"]);
        }
        // An attempt's children are bounded by the phase, not by the attempt.
        let next_within = if node["kind"] == "attempt" { within } else { span.or(within) };
        1 + node["children"].as_array().unwrap().iter().map(|c| check_node(c, next_within, start)).sum::<usize>()
    }

    #[test]
    fn every_node_has_the_same_fields_and_nests_inside_its_phase() {
        assert_eq!(check_node(&timeline_json(&scripted_run()), None, 0), 1 + 1 + 2 + 3);
        let count = check_node(&timeline_json(&busy_run()), None, 0);
        assert_eq!(count, 1 + 4 + 3 + 1 + 1 + 1);
    }
}
