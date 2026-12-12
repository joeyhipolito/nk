//! The state of a run holds the findings that reviews of a fix left open, each text once, in order, and says nothing when
//! there are none.

use super::*;
use nk_core::{EarlierBlocker, Event, EventKind, RunId};

fn event(seq: u64, phase: Option<&str>, kind: EventKind) -> Event {
    Event { seq, at_ms: seq * 10, run: RunId::from("run_a"), phase: phase.map(Into::into), attempt: None, kind }
}

fn review(seq: u64, blockers: &[&str], earlier: Vec<EarlierBlocker>, work: &[&str], elsewhere: &[&str]) -> Event {
    event(
        seq,
        Some("review"),
        EventKind::ReviewFinished {
            passed: blockers.is_empty(),
            blockers: blockers.iter().map(|s| s.to_string()).collect(),
            warnings: Vec::new(),
            earlier,
            open_in_work: work.iter().map(|s| s.to_string()).collect(),
            open_elsewhere: elsewhere.iter().map(|s| s.to_string()).collect(),
        },
    )
}

#[test]
fn the_state_holds_the_open_findings_of_every_later_round_in_order_the_same_text_once() {
    let fixed = vec![EarlierBlocker { text: "b".into(), fixed: true, why: String::new() }];
    let events = vec![
        event(1, None, EventKind::RunStarted { title: "t".into(), repo: None, phases: vec!["review".into()], spec: spec(), effort_recorded: true }),
        review(2, &["b"], Vec::new(), &[], &[]),
        review(3, &["b2"], fixed.clone(), &["src/a.rs:1 x", "src/b.rs:2 y"], &["lib/z.rs:3 far"]),
        review(4, &[], fixed, &["src/b.rs:2 y", "src/c.rs:4 z"], &["lib/z.rs:3 far", "lib/w.rs:5 farther"]),
    ];
    let state = RunState::fold(&events);
    assert_eq!(state.open_in_work, ["src/a.rs:1 x", "src/b.rs:2 y", "src/c.rs:4 z"]);
    assert_eq!(state.open_elsewhere, ["lib/z.rs:3 far", "lib/w.rs:5 farther"]);
    let json = serde_json::to_value(&state).unwrap();
    assert_eq!(json["open_in_work"].as_array().map(Vec::len), Some(3), "--json holds the two lists");
    assert_eq!(json["open_elsewhere"].as_array().map(Vec::len), Some(2));
    assert_eq!(state.phase(&"review".into()).unwrap().reviews.len(), 3, "the review verdicts are as they were");
}

#[test]
fn a_run_with_no_open_finding_has_the_state_it_always_had_and_no_new_key_in_its_json() {
    let events = vec![
        event(1, None, EventKind::RunStarted { title: "t".into(), repo: None, phases: vec!["review".into()], spec: spec(), effort_recorded: true }),
        review(2, &["b"], Vec::new(), &[], &[]),
        review(3, &[], vec![EarlierBlocker { text: "b".into(), fixed: true, why: String::new() }], &[], &[]),
    ];
    let state = RunState::fold(&events);
    assert!(state.open_in_work.is_empty() && state.open_elsewhere.is_empty());
    let json = serde_json::to_string(&state).unwrap();
    assert!(!json.contains("open_in_work") && !json.contains("open_elsewhere"), "{json}");
    // A state saved by an older nk reads back, the lists empty.
    let back: RunState = serde_json::from_str(&json).unwrap();
    assert_eq!(back, state);
}

#[test]
fn a_verdict_is_a_review_of_a_fix_when_its_event_has_an_earlier_list_and_the_flag_is_written_only_then() {
    let events = vec![
        event(1, None, EventKind::RunStarted { title: "t".into(), repo: None, phases: vec!["review".into()], spec: spec(), effort_recorded: true }),
        review(2, &["b"], Vec::new(), &[], &[]),
        review(3, &[], vec![EarlierBlocker { text: "b".into(), fixed: true, why: String::new() }], &[], &[]),
    ];
    let state = RunState::fold(&events);
    let reviews = &state.phase(&"review".into()).unwrap().reviews;
    assert_eq!(reviews.iter().map(|r| r.fix).collect::<Vec<_>>(), [false, true]);
    let first = serde_json::to_string(&reviews[0]).unwrap();
    let second = serde_json::to_string(&reviews[1]).unwrap();
    assert!(!first.contains("\"fix\""), "{first}");
    assert!(second.contains("\"fix\":true"), "{second}");
    // A state saved before the flag existed reads back with it false.
    let back: ReviewState = serde_json::from_str(&first).unwrap();
    assert!(!back.fix);
}

fn spec() -> nk_core::MissionSpec {
    nk_core::MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: true, phases: Vec::new() }
}
