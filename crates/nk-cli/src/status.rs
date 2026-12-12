//! `nk status`: the folded state of a run as plain text.

use crate::facts::{Baselines, PROVED_NOTHING, warning_line};
use crate::fmt;
use crate::narrate::{fail_reason, kind_word, run_outcome_with_open};
use crate::where_line::place_line;
use nk_core::{Event, Level, PhaseKind};
use nk_log::{CheckState, PhaseState, PhaseStatus, RunState, RunStatus};

/// The word for a phase status.
pub(crate) fn phase_status_word(status: PhaseStatus) -> &'static str {
    match status {
        PhaseStatus::Pending => "pending",
        PhaseStatus::Running => "running",
        PhaseStatus::Passed => "passed",
        PhaseStatus::Failed => "failed",
        PhaseStatus::Skipped => "skipped",
    }
}

/// The one-line status of the whole run. `now_ms` is only used for a run that has not
/// finished, to say how long ago it last wrote.
pub(crate) fn run_status_line(state: &RunState, now_ms: u64) -> String {
    match state.status {
        RunStatus::NotStarted => "not started".to_string(),
        RunStatus::Finished => match &state.outcome {
            Some(outcome) => format!("finished, {}", run_outcome_with_open(outcome, state.open_in_work.len(), state.open_elsewhere.len())),
            None => "finished".to_string(),
        },
        RunStatus::Running | RunStatus::WaitingForHuman => {
            let waiting = if state.status == RunStatus::WaitingForHuman { "waiting for an answer" } else { "running" };
            match state.last_event_ms {
                Some(last) => format!("{waiting} (last event {} ago)", fmt::duration(now_ms.saturating_sub(last))),
                None => waiting.to_string(),
            }
        }
    }
}

/// One check's line. `before` says how it stood before the work, when the log has that.
fn check_line(check: &CheckState, before: Option<&str>) -> String {
    let took = check.duration_ms.map(fmt::duration).unwrap_or_default();
    let line = match check.passed {
        None => format!("{}: running", check.name),
        Some(true) => format!("{}: passed ({took})", check.name),
        Some(false) => {
            let code = check.exit_code.map(|c| format!("exit {c}")).unwrap_or_else(|| "no exit code".to_string());
            let last = fmt::last_line(&check.output_tail);
            let tail = if last.is_empty() { String::new() } else { format!(" - {}", fmt::clip(last, 120)) };
            format!("{}: FAILED ({code}, {took}){tail}", check.name)
        }
    };
    match before {
        Some(note) => format!("{line} ({note})"),
        None => line,
    }
}

fn phase_lines(phase: &PhaseState, width: usize, baselines: &Baselines, out: &mut Vec<String>) {
    let kind = phase.kind.map(kind_word).unwrap_or("-");
    let review = phase.reviews.last();
    let mut attempts = fmt::count(phase.attempts.len(), "attempt");
    if let Some(review) = review
        && !review.warnings.is_empty()
    {
        attempts = format!("{attempts}, {}", fmt::count(review.warnings.len(), "warning"));
    }
    let why = phase.failure.as_ref().map(|f| format!(" - {}", fail_reason(f))).unwrap_or_default();
    out.push(format!(
        "  {:<width$}  {:<8} {:<7} {attempts}{why}",
        phase.id.as_str(),
        phase_status_word(phase.status),
        kind
    ));
    for check in &phase.last_checks {
        out.push(format!("      {}", check_line(check, baselines.note_for(&phase.id, &check.name, baselines.is_reworked(&phase.id)))));
    }
    if phase.kind == Some(PhaseKind::Work)
        && phase.status == PhaseStatus::Passed
        && baselines.all_passed_before(&phase.id, phase.last_checks.iter().map(|c| c.name.as_str()))
    {
        out.push(format!("      {PROVED_NOTHING}"));
    }
    if let Some(review) = review {
        let verdict = if review.passed { "passed".to_string() } else { format!("blocked ({})", fmt::count(review.blockers.len(), "blocker")) };
        out.push(format!("      review: {verdict}, {}", fmt::count(review.warnings.len(), "warning")));
        for blocker in &review.blockers {
            out.push(format!("        blocker: {}", fmt::clip(blocker, 160)));
        }
        for warning in &review.warnings {
            out.push(format!("        warning: {}", warning_line(warning)));
        }
    }
    if phase.kind == Some(PhaseKind::Review) && phase.reviews.is_empty() && phase.status != PhaseStatus::Pending {
        out.push("      review: no verdict yet".to_string());
    }
}

/// The status page for a run: title, outcome, where it works and lands (when the log says),
/// each phase with its attempts, last checks (and how each stood before the work, when the log
/// says) and failure reason, a review's warnings, the open question, and the total cost.
/// `events` are the run's events, which `state` was folded from; the baselines are read from
/// them.
pub(crate) fn status_text(state: &RunState, events: &[Event], now_ms: u64) -> String {
    let baselines = Baselines::from_events(events);
    let mut lines = Vec::new();
    let id = state.run.as_ref().map(|r| r.as_str()).unwrap_or("-");
    lines.push(format!("run:       {id}"));
    lines.push(format!("title:     {}", state.title.as_deref().unwrap_or("-")));
    lines.push(format!("status:    {}", run_status_line(state, now_ms)));
    if let Some(repo) = &state.repo {
        lines.push(format!("repo:      {}", repo.display()));
    }
    if let Some(ws) = &state.workspace
        && !ws.branch.is_empty()
    {
        lines.push(format!("branch:    {} (from {})", ws.branch, fmt::short_commit(&ws.base_commit)));
    }
    if let Some(line) = place_line(state) {
        lines.push(format!("place:     {line}"));
    }
    if let Some(ms) = state.duration_ms() {
        lines.push(format!("duration:  {}", fmt::duration(ms)));
    }
    lines.push(format!("cost:      {}", fmt::run_cost(state.cost_usd, events)));
    lines.push(format!("attempts:  {}", state.attempts));
    lines.push(format!(
        "tokens:    {} in, {} out, {} cache read, {} cache write",
        state.tokens.input, state.tokens.output, state.tokens.cache_read, state.tokens.cache_write
    ));
    if let Some(by) = &state.cancel_requested_by {
        lines.push(format!("cancelled: requested by {by}"));
    }
    if !state.phases.is_empty() {
        lines.push(String::new());
        lines.push("phases:".to_string());
        let width = state.phases.iter().map(|p| p.id.as_str().chars().count()).max().unwrap_or(0);
        for phase in &state.phases {
            phase_lines(phase, width, &baselines, &mut lines);
        }
    }
    // What reviews of a fix left open, every finding whole. Nothing is said when there are none.
    for (heading, findings) in [
        ("Open findings in this run's work:", &state.open_in_work),
        ("Open findings in code this run did not change:", &state.open_elsewhere),
    ] {
        if findings.is_empty() {
            continue;
        }
        lines.push(String::new());
        lines.push(heading.to_string());
        for (n, finding) in findings.iter().enumerate() {
            let mut text = finding.lines();
            lines.push(format!("  {}. {}", n + 1, text.next().unwrap_or_default()));
            lines.extend(text.map(|more| format!("     {more}")));
        }
    }
    if let Some(question) = &state.open_question {
        lines.push(String::new());
        lines.push(format!("waiting for an answer: {}", question.ask.title));
        if !question.ask.detail.is_empty() {
            lines.push(format!("  {}", fmt::clip(fmt::first_line(&question.ask.detail), 200)));
        }
        lines.push(format!("  options: {}", question.ask.options.join(" / ")));
    }
    if !state.notes.is_empty() {
        lines.push(String::new());
        lines.push("notes:".to_string());
        for note in &state.notes {
            let level = match note.level {
                Level::Error => "error",
                Level::Warn => "warning",
                Level::Info => "note",
            };
            lines.push(format!("  {level}: {}", fmt::clip(&note.message, 200)));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::narrate::tests::{event, finished, scripted_run};
    use nk_core::{EventKind, FailReason, HumanAsk, PhaseOutcome, RunOutcome, WorkerExit};

    fn text_of(events: &[Event], now_ms: u64) -> String {
        status_text(&RunState::fold(events), events, now_ms)
    }

    #[test]
    fn an_accepted_run_lists_its_phase_and_last_checks() {
        let text = text_of(&scripted_run(), 0);
        let expected = "\
run:       run_x
title:     Build it
status:    finished, accepted
branch:    nk/run (from abc)
duration:  1m05s
cost:      $0.7500
attempts:  2
tokens:    0 in, 0 out, 0 cache read, 0 cache write

phases:
  build  passed   work    2 attempts
      tests: passed (250ms)";
        assert_eq!(text, expected);
    }

    #[test]
    fn a_failed_run_shows_the_reason_and_the_failing_check() {
        let mut events = scripted_run();
        events.truncate(9);
        events.push(event(10, 6_000, Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: FailReason::CheckFailed { check: "tests".into() } } }));
        events.push(event(11, 6_100, Some("deploy"), None, EventKind::PhaseSkipped { why: FailReason::DependencyFailed { phase: "build".into() } }));
        events.push(event(12, 6_200, None, None, EventKind::RunFinished { outcome: RunOutcome::Failed { phase: Some("build".into()), why: FailReason::CheckFailed { check: "tests".into() } } }));
        let text = text_of(&events, 0);
        assert!(text.contains("status:    finished, failed at `build`: check `tests` failed"), "{text}");
        assert!(text.contains("build   failed   work    1 attempt - check `tests` failed"), "{text}");
        assert!(text.contains("      tests: FAILED (exit 1, 1.2s) - 1 failed"), "{text}");
        assert!(text.contains("deploy  skipped  -       0 attempts - dependency `build` did not pass"), "{text}");
    }

    #[test]
    fn a_waiting_run_says_how_long_ago_it_wrote_and_shows_the_open_question() {
        let ask = HumanAsk { ask_id: "ask-1".into(), title: "Try again?".into(), detail: "check failed".into(), options: vec!["try again".into(), "stop".into()] };
        let mut events = scripted_run();
        events.truncate(9);
        events.push(event(10, 7_000, Some("build"), None, EventKind::HumanAsked { ask }));
        let text = text_of(&events, 10_000);
        assert!(text.contains("status:    waiting for an answer (last event 3.0s ago)"), "{text}");
        assert!(text.contains("waiting for an answer: Try again?\n  check failed\n  options: try again / stop"), "{text}");
        assert!(!text.contains("duration:"), "no duration until the run finishes: {text}");
    }

    #[test]
    fn an_unknown_cost_and_warnings_are_shown() {
        let events = vec![
            event(1, 0, Some("a"), Some(1), EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier: nk_core::Tier::Work, effort: None }),
            event(2, 5, Some("a"), Some(1), finished(None, WorkerExit::Completed)),
            event(3, 6, None, None, EventKind::Note { level: Level::Warn, message: "fetch failed".into() }),
        ];
        let text = text_of(&events, 100);
        assert!(text.contains("cost:      cost unknown"), "{text}");
        assert!(text.contains("notes:\n  warning: fetch failed"), "{text}");
    }

    #[test]
    fn a_run_where_some_attempts_priced_themselves_says_at_least_and_how_many_did_not() {
        let started = |seq, at, attempt| event(seq, at, Some("a"), Some(attempt), EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier: nk_core::Tier::Work, effort: None });
        let events = vec![
            started(1, 0, 1),
            event(2, 5, Some("a"), Some(1), finished(Some(0.25), WorkerExit::Completed)),
            started(3, 6, 2),
            event(4, 9, Some("a"), Some(2), finished(None, WorkerExit::Cancelled)),
            started(5, 10, 3),
            event(6, 12, Some("a"), Some(3), finished(Some(0.5), WorkerExit::Completed)),
        ];
        let text = text_of(&events, 100);
        assert!(text.contains("cost:      at least $0.7500 (1 attempt with no cost reported)"), "{text}");
        assert!(!text.contains("cost unknown"), "{text}");
    }

    #[test]
    fn a_run_where_every_attempt_priced_itself_shows_the_plain_cost() {
        let events = vec![
            event(1, 0, Some("a"), Some(1), EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier: nk_core::Tier::Work, effort: None }),
            event(2, 5, Some("a"), Some(1), finished(Some(0.25), WorkerExit::Completed)),
        ];
        assert!(text_of(&events, 100).contains("cost:      $0.2500\n"));
    }

    #[test]
    fn an_empty_log_is_not_started() {
        let text = status_text(&RunState::default(), &[], 0);
        assert!(text.contains("status:    not started"), "{text}");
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
    fn a_run_that_recorded_its_place_says_it_in_one_line_after_the_branch() {
        let text = text_of(&placed_run(), 0);
        assert!(
            text.contains("branch:    nk/run (from abc)\nplace:     works in crew, from lead/trunk at abc, on Joan's MacBook; meant to land in lead/trunk (at abc when it started)\nduration:"),
            "{text}"
        );
        assert_eq!(text.matches("place:").count(), 1);
    }

    #[test]
    fn the_json_of_the_state_carries_the_place_and_a_run_without_one_has_none() {
        let state = RunState::fold(&placed_run());
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["place"]["base_ref"], "lead/trunk");
        assert_eq!(json["place"]["target"], "lead/trunk");
        assert_eq!(json["place"]["target_commit"], "abc");
        assert_eq!(json["place"]["repository"]["name"], "crew");
        assert_eq!(json["place"]["machine"]["name"], "Joan's MacBook");
        let before = serde_json::to_value(RunState::fold(&scripted_run())).unwrap();
        assert!(before["place"].is_null());
    }

    // ---- how each check stood before the work

    /// The scripted run with a baseline for its `tests` check written before the first attempt.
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
    fn a_check_that_failed_before_the_work_says_so() {
        let text = text_of(&with_baseline(false), 0);
        assert!(text.contains("      tests: passed (250ms) (failed before the work)"), "{text}");
        assert!(!text.contains("proved nothing"), "{text}");
    }

    #[test]
    fn a_phase_accepted_with_every_check_already_passing_gets_one_line_saying_its_checks_proved_nothing() {
        let text = text_of(&with_baseline(true), 0);
        let expected = "\
  build  passed   work    2 attempts
      tests: passed (250ms) (already passed before the work)
      its checks proved nothing: every one already passed before the work";
        assert!(text.ends_with(expected), "{text}");
        assert_eq!(text.matches("proved nothing").count(), 1);
    }

    /// A phase that was started again (a rework) is not said to have "already passed before the work".
    #[test]
    fn the_checks_of_a_phase_started_again_are_labelled_a_rework_and_not_as_passing_before_the_work() {
        let mut events = with_baseline(true);
        let second = events.iter().rposition(|e| matches!(e.kind, EventKind::AttemptStarted { .. })).unwrap();
        events.insert(second, event(0, 2_000, Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work }));
        let text = text_of(&events, 0);
        assert!(text.contains("      tests: passed (250ms) (passed before the first attempt; this is a rework)"), "{text}");
        assert!(!text.contains("already passed before the work)"), "{text}");
    }

    #[test]
    fn a_log_with_no_baseline_says_nothing_about_before_the_work() {
        let text = text_of(&scripted_run(), 0);
        assert!(!text.contains("before the work") && !text.contains("proved nothing"), "{text}");
    }

    #[test]
    fn one_check_without_a_baseline_or_one_that_failed_first_means_no_claim_of_proving_nothing() {
        // Two checks in the last attempt; only one has a (passing) baseline.
        let mut events = with_baseline(true);
        let finish = events.iter().position(|e| matches!(e.kind, EventKind::PhaseFinished { .. })).unwrap();
        events.insert(
            finish,
            event(0, 9_000, Some("build"), Some(2), EventKind::CheckFinished { check: "lint".into(), passed: true, exit_code: Some(0), duration_ms: 10, output_tail: String::new(), place: None }),
        );
        let text = text_of(&events, 0);
        assert!(text.contains("tests: passed (250ms) (already passed before the work)"), "{text}");
        assert!(text.contains("lint: passed (10ms)") && !text.contains("lint: passed (10ms) ("), "{text}");
        assert!(!text.contains("proved nothing"), "{text}");
    }

    #[test]
    fn a_failed_phase_never_claims_its_checks_proved_nothing() {
        let mut events = with_baseline(true);
        let finish = events.iter().position(|e| matches!(e.kind, EventKind::PhaseFinished { .. })).unwrap();
        events[finish] = event(0, 9_000, Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: FailReason::TimedOut } });
        let text = text_of(&events, 0);
        assert!(!text.contains("proved nothing"), "{text}");
    }

    // ---- a review's warnings

    fn review_run(passed: bool, blockers: &[&str], warnings: &[&str]) -> Vec<Event> {
        use nk_core::{Runtime, Tier};
        vec![
            event(1, 0, None, None, EventKind::RunStarted { title: "M".into(), repo: None, phases: vec!["look".into()], spec: nk_core::MissionSpec { title: "M".into(), repo: None, base: None, allow_unchecked: false, phases: vec![] }, effort_recorded: false }),
            event(2, 10, Some("look"), None, EventKind::PhaseStarted { kind: PhaseKind::Review }),
            event(3, 20, Some("look"), Some(1), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None }),
            event(4, 120, Some("look"), Some(1), finished(Some(0.1), WorkerExit::Completed)),
            event(
                5,
                125,
                Some("look"),
                Some(1),
                EventKind::ReviewFinished { passed, blockers: blockers.iter().map(|s| s.to_string()).collect(), warnings: warnings.iter().map(|s| s.to_string()).collect(), earlier: Vec::new(), open_in_work: Vec::new(), open_elsewhere: Vec::new() },
            ),
            event(6, 130, Some("look"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
        ]
    }

    #[test]
    fn a_reviews_warnings_are_counted_on_the_phase_line_and_listed_one_line_each() {
        let long = format!("{} and on", "w".repeat(200));
        let text = text_of(&review_run(true, &[], &["rename `x`\nit is vague", "no test for the empty case", &long]), 0);
        let expected = "\
  look  passed   review  1 attempt, 3 warnings
      review: passed, 3 warnings
        warning: rename `x`
        warning: no test for the empty case";
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains("it is vague"), "only the first line of a warning: {text}");
        let clipped = text.lines().find(|l| l.contains("wwww")).unwrap();
        assert!(clipped.trim_start().starts_with("warning: www") && clipped.ends_with('…') && clipped.chars().count() < 180, "{clipped}");
    }

    #[test]
    fn blockers_and_warnings_both_show_and_a_clean_review_adds_nothing_to_the_phase_line() {
        let text = text_of(&review_run(false, &["null deref"], &["style nit"]), 0);
        assert!(text.contains("  look  passed   review  1 attempt, 1 warning\n"), "{text}");
        assert!(text.contains("      review: blocked (1 blocker), 1 warning\n        blocker: null deref\n        warning: style nit"), "{text}");
        let clean = text_of(&review_run(true, &[], &[]), 0);
        assert!(clean.contains("  look  passed   review  1 attempt\n") || clean.ends_with("  look  passed   review  1 attempt\n      review: passed, 0 warnings"), "{clean}");
        assert!(!clean.contains("warning:"), "{clean}");
    }
}
