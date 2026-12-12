//! The cost switches in the run's log: the note a run that uses any of them starts with, and the line a carried-on run
//! writes when the switches it is given now are not the ones it started with.

use crate::CostSwitches;
use nk_core::{Event, EventKind, PhaseKind, Runtime};

/// What the note a run writes at its start begins with. The rest is the five switches, `name value` separated by `, `.
pub const COST_NOTE: &str = "cost switches: ";

/// The effort an attempt of `kind` by `runtime` is started with, as the word the program is given, for the log
/// (`AttemptStarted::effort`). `None` when no effort argument is passed: the setting is `default`, or the runtime takes
/// none (Codex). A review has its own setting when it is run by a worker of its own (`reviewers_apart`); with no such worker
/// the one worker runs it with the writers' effort, and that is the word recorded. Every other kind of phase takes the writers'.
pub(crate) fn effort_of(cost: &CostSwitches, kind: PhaseKind, runtime: Runtime, reviewers_apart: bool) -> Option<String> {
    let word = match kind {
        PhaseKind::Review if reviewers_apart => cost.review_effort,
        _ => cost.effort,
    };
    (runtime == Runtime::Claude && word != "default").then(|| word.to_string())
}

/// The switches as `(name, value)`, named by their flags: the first five, then `review-effort`. The note a
/// run writes always names all six, so that a note without `review-effort` is known to come from a run made when `effort` reached
/// the reviewers too.
fn pairs(cost: &CostSwitches) -> Vec<(&'static str, String)> {
    let word = |on: bool| if on { "on" } else { "off" }.to_string();
    vec![
        ("terse", word(cost.terse)),
        ("lean-code", word(cost.lean_code)),
        ("effort", cost.effort.to_string()),
        ("carry-chars", cost.carry_chars.to_string()),
        ("resume-retry", word(cost.resume_retry)),
        ("review-effort", cost.review_effort.to_string()),
    ]
}

/// The note a run starts with, when any switch is not at its default: `cost switches: terse on, lean-code off, ...`. A run
/// with every switch at its default writes none, so its log is what it was before the switches existed (and a log with no
/// such note says the run started with the defaults).
pub(crate) fn start_note(cost: &CostSwitches) -> Option<String> {
    if *cost == CostSwitches::default() {
        return None;
    }
    let list: Vec<String> = pairs(cost).iter().map(|(name, value)| format!("{name} {value}")).collect();
    Some(format!("{COST_NOTE}{}", list.join(", ")))
}

/// The switches a run's log says it started with, as `(name, value)`: the ones in its note, or the defaults when it has none.
/// A note that does not name `review-effort` is from a run made when the one `effort` reached the reviewers as well: the reviewers
/// had that effort, whatever it was.
fn logged(events: &[Event]) -> Vec<(String, String)> {
    let note = events.iter().find_map(|e| match &e.kind {
        EventKind::Note { message, .. } => message.strip_prefix(COST_NOTE),
        _ => None,
    });
    let mut all: Vec<(String, String)> = match note {
        None => pairs(&CostSwitches::default()).into_iter().map(|(n, v)| (n.to_string(), v)).collect(),
        Some(list) => list.split(", ").filter_map(|item| item.split_once(' ')).map(|(n, v)| (n.to_string(), v.to_string())).collect(),
    };
    if !all.iter().any(|(name, _)| name == "review-effort") {
        let effort = all.iter().find(|(name, _)| name == "effort").map_or("default", |(_, value)| value.as_str()).to_string();
        all.push(("review-effort".to_string(), effort));
    }
    all
}

/// One line for a carried-on run when `now` is not what its log says it started with: which switches differ, and that the
/// ones given now are used. `None` when they are the same.
pub(crate) fn changed_note(events: &[Event], now: &CostSwitches) -> Option<String> {
    let before = logged(events);
    let differences: Vec<String> = pairs(now)
        .into_iter()
        .filter_map(|(name, value)| {
            let then = before.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())?;
            (then != value).then(|| format!("{name}: {then} -> {value}"))
        })
        .collect();
    if differences.is_empty() {
        return None;
    }
    Some(format!(
        "the cost switches given now are not the ones this run started with ({}); the ones given now are used",
        differences.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{Level, RunId};

    fn note(message: &str) -> Event {
        Event { seq: 1, at_ms: 1, run: RunId::from("r"), phase: None, attempt: None, kind: EventKind::Note { level: Level::Info, message: message.into() } }
    }

    #[test]
    fn the_defaults_write_no_note_and_anything_else_writes_all_six() {
        assert_eq!(start_note(&CostSwitches::default()), None);
        let cost = CostSwitches { terse: true, carry_chars: 300, effort: "high", ..CostSwitches::default() };
        assert_eq!(
            start_note(&cost).as_deref(),
            Some("cost switches: terse on, lean-code off, effort high, carry-chars 300, resume-retry off, review-effort default")
        );
    }

    #[test]
    fn a_log_with_no_note_started_with_the_defaults_and_a_different_value_now_is_said_in_one_line() {
        let now = CostSwitches { terse: true, ..CostSwitches::default() };
        let said = changed_note(&[], &now).unwrap();
        assert!(said.contains("terse: off -> on") && said.contains("the ones given now are used") && !said.contains('\n'), "{said}");
        assert_eq!(changed_note(&[], &CostSwitches::default()), None);
    }

    #[test]
    fn the_note_always_names_the_review_effort_and_a_note_without_it_is_from_an_older_run() {
        let cost = CostSwitches { review_effort: "medium", ..CostSwitches::default() };
        assert_eq!(
            start_note(&cost).as_deref(),
            Some("cost switches: terse off, lean-code off, effort default, carry-chars 1500, resume-retry off, review-effort medium")
        );
        // A log with no note started at the defaults: giving a review effort now is a difference, and the line says so.
        let said = changed_note(&[], &cost).unwrap();
        assert!(said.contains("review-effort: default -> medium") && !said.contains("effort: default -> medium, "), "{said}");
        // B1: the other direction. A note with `review-effort high`, carried on with the default, says it went back.
        let high = [note(&start_note(&CostSwitches { review_effort: "high", ..CostSwitches::default() }).unwrap())];
        let said = changed_note(&high, &CostSwitches::default()).unwrap();
        assert!(said.contains("review-effort: high -> default") && !said.contains("effort: high -> default,"), "{said}");
        assert_eq!(changed_note(&high, &CostSwitches { review_effort: "high", ..CostSwitches::default() }), None);
    }

    #[test]
    fn a_note_without_a_review_effort_means_the_reviewers_had_the_one_effort_it_names() {
        // In an older run, `--effort low` reached the reviewers too.
        let old = [note("cost switches: terse on, lean-code off, effort low, carry-chars 1500, resume-retry off")];
        // Resumed with `--effort low` only: the writers are the same but the reviewers go from low to the default, and it says so.
        let said = changed_note(&old, &CostSwitches { terse: true, effort: "low", ..CostSwitches::default() }).unwrap();
        assert!(said.contains("review-effort: low -> default") && !said.contains("terse") && !said.contains("(effort"), "{said}");
        // Resumed with both at low: nothing changed for anybody.
        assert_eq!(changed_note(&old, &CostSwitches { terse: true, effort: "low", review_effort: "low", ..CostSwitches::default() }), None);
        // An older note with no effort: the reviewers were at the default.
        let plain = [note("cost switches: terse on, lean-code off, effort default, carry-chars 1500, resume-retry off")];
        assert_eq!(changed_note(&plain, &CostSwitches { terse: true, ..CostSwitches::default() }), None);
        let said = changed_note(&plain, &CostSwitches { terse: true, review_effort: "medium", ..CostSwitches::default() }).unwrap();
        assert!(said.contains("review-effort: default -> medium"), "{said}");
    }

    #[test]
    fn the_effort_of_an_attempt_follows_its_role_and_its_runtime() {
        use nk_core::{PhaseKind, Runtime};
        let cost = CostSwitches { effort: "low", review_effort: "high", ..CostSwitches::default() };
        assert_eq!(effort_of(&cost, PhaseKind::Work, Runtime::Claude, true).as_deref(), Some("low"));
        assert_eq!(effort_of(&cost, PhaseKind::Review, Runtime::Claude, true).as_deref(), Some("high"));
        assert_eq!(effort_of(&cost, PhaseKind::Work, Runtime::Codex, true), None);
        assert_eq!(effort_of(&cost, PhaseKind::Review, Runtime::Codex, true), None);
        assert_eq!(effort_of(&CostSwitches::default(), PhaseKind::Work, Runtime::Claude, true), None);
        assert_eq!(effort_of(&CostSwitches::default(), PhaseKind::Review, Runtime::Claude, true), None);
        // W1: with no worker of their own the reviewers run on the writers' worker, so the writers' word is the one recorded.
        assert_eq!(effort_of(&cost, PhaseKind::Review, Runtime::Claude, false).as_deref(), Some("low"));
        assert_eq!(effort_of(&CostSwitches { review_effort: "high", ..CostSwitches::default() }, PhaseKind::Review, Runtime::Claude, false), None);
    }

    #[test]
    fn a_log_that_says_what_it_started_with_is_compared_with_what_is_given_now() {
        let started = CostSwitches { terse: true, carry_chars: 300, effort: "high", ..CostSwitches::default() };
        let events = [note(&start_note(&started).unwrap())];
        assert_eq!(changed_note(&events, &started), None, "the same values say nothing");
        let said = changed_note(&events, &CostSwitches::default()).unwrap();
        assert!(said.contains("terse: on -> off") && said.contains("effort: high -> default") && said.contains("carry-chars: 300 -> 1500"), "{said}");
        assert!(!said.contains("lean-code"), "only what differs: {said}");
    }
}
