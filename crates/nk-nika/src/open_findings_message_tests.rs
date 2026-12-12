//! The sentence sent to Nanika at the end says the count of open findings for an accepted run that has them, and is
//! byte for byte what it was with none. The outcome of the run is not touched: the server is told `accepted` as before.

use crate::message::{open_findings_text, run_finished_text, run_finished_with_open};
use crate::presenter::{Action, Presenter};
use nk_core::env::clean;
use nk_core::{Event, EventKind, FailReason, MissionSpec, PhaseId, RunId, RunOutcome};

fn event(seq: u64, phase: Option<&str>, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 + seq * 1_000, run: RunId::from("run_1"), phase: phase.map(PhaseId::from), attempt: None, kind }
}

fn started() -> EventKind {
    let spec = MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    EventKind::RunStarted { title: "T".into(), repo: None, phases: vec!["build".into()], spec, effort_recorded: false }
}

fn review(blockers: &[&str], in_work: &[&str], elsewhere: &[&str]) -> EventKind {
    EventKind::ReviewFinished {
        passed: blockers.is_empty(),
        blockers: blockers.iter().map(|s| s.to_string()).collect(),
        warnings: Vec::new(),
        earlier: Vec::new(),
        open_in_work: in_work.iter().map(|s| s.to_string()).collect(),
        open_elsewhere: elsewhere.iter().map(|s| s.to_string()).collect(),
    }
}

/// Feeds a run's events and gives the text of the end message.
fn end_text(events: Vec<EventKind>, outcome: RunOutcome) -> String {
    let mut presenter = Presenter::default();
    presenter.handle(&event(1, None, started()));
    for (n, kind) in events.into_iter().enumerate() {
        presenter.handle(&event(2 + n as u64, Some("review"), kind));
    }
    let actions = presenter.handle(&event(9, None, EventKind::RunFinished { outcome }));
    match &actions[0] {
        Action::Post { text, .. } => text.to_string(),
        other => panic!("not a post: {other:?}"),
    }
}

#[test]
fn the_end_sentence_of_an_accepted_run_with_open_findings_says_the_count() {
    let text = end_text(
        vec![review(&["x"], &[], &[]), review(&[], &["a.rs:1 one", "b.rs:2 two"], &["z.rs:3 far"]), review(&[], &["a.rs:1 one", "c.rs:4 three"], &[])],
        RunOutcome::Accepted,
    );
    // The same text once: a.rs:1 is not counted twice.
    assert_eq!(text, "Run accepted with 4 open findings (3 in this run's work, 1 in code it did not change). Took 8.0s, $0.00.");
}

#[test]
fn one_open_finding_is_singular() {
    let text = end_text(vec![review(&[], &[], &["z.rs:3 far"])], RunOutcome::Accepted);
    assert_eq!(text, "Run accepted with 1 open finding (1 in code it did not change). Took 8.0s, $0.00.");
    assert_eq!(open_findings_text(1, 0), "1 open finding (1 in this run's work)");
}

#[test]
fn with_no_open_finding_the_end_sentence_is_what_it_was() {
    let text = end_text(vec![review(&["x"], &[], &[]), review(&[], &[], &[])], RunOutcome::Accepted);
    assert_eq!(text, "Run accepted. Took 8.0s, $0.00.");
    assert_eq!(run_finished_with_open(&RunOutcome::Accepted, 245_000, Some(1.5), 0, 0), run_finished_text(&RunOutcome::Accepted, 245_000, Some(1.5)));
    assert_eq!(run_finished_text(&RunOutcome::Accepted, 245_000, Some(1.5)), clean("Run accepted. Took 4m 05s, $1.50."));
}

#[test]
fn the_run_state_and_outcome_sent_stay_accepted_and_a_failed_run_says_nothing_of_open_findings() {
    let mut presenter = Presenter::default();
    presenter.handle(&event(1, None, started()));
    presenter.handle(&event(2, Some("review"), review(&[], &["a.rs:1 one"], &[])));
    let actions = presenter.handle(&event(3, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }));
    assert_eq!(actions[1], Action::State { state: "done", reason: None, note: clean("run accepted") });

    let failed = RunOutcome::Failed { phase: Some("review".into()), why: FailReason::TimedOut };
    let text = end_text(vec![review(&[], &["a.rs:1 one"], &[])], failed);
    assert_eq!(text, "Run failed at review: it timed out. Took 8.0s, $0.00.");

}
