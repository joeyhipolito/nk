//! Round 8 (the seventh outside review): cleaned text is a type. Only the cleaner makes one, a
//! function that shortens it gives cleaned text back, and the cleaner can say whether it altered
//! the mission a run stored. (That nothing but the cleaner can make one is proved by the two
//! `compile_fail` examples in the documentation of [`Clean`].)
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::{CheckSpec, FailReason, MissionSpec, PhaseKind, PhaseSpec};

fn os(items: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    items.iter().map(|(a, b)| (OsString::from(a), OsString::from(b))).collect()
}

const SECRET: &str = "ghp_0123456789abcdef";

fn cleaner() -> Cleaner {
    Cleaner::from_vars(os(&[("PATH", "/bin"), ("GH_TOKEN", SECRET), ("AWS_REGION", "eu-central-1")]))
}

#[test]
fn cleaned_text_is_the_text_with_what_the_cleaner_knows_taken_out() {
    let clean = cleaner().clean(&format!("token {SECRET} via https://u:hunter2@proxy.example/x"));
    assert_eq!(clean, "token [redacted] via https://u:[redacted]@proxy.example/x");
    assert_eq!(clean.as_str(), "token [redacted] via https://u:[redacted]@proxy.example/x");
    assert_eq!(clean.to_string(), clean.as_str());
    assert!(clean.contains("proxy.example"), "it reads like the text it holds");
    assert!(Clean::empty().is_empty());
}

#[test]
fn text_cut_after_it_is_cleaned_never_leaves_a_piece_of_a_secret_at_the_cut() {
    // The review's scenario: a long explanation with a credentialed address, cut to a length that
    // lands in the middle of the password. Cut first, the piece "hunte" is left. Cleaned first,
    // there is nothing to leave, wherever the cut falls.
    let raw = format!("fatal: unable to access 'https://u:hunter2@host.example/x.git/': {SECRET} was refused");
    let clean = cleaner().clean(&raw);
    for max in 1..raw.chars().count() + 2 {
        for cut in [clean.clip(max), clean.tail(max)] {
            let shown = cut.as_str();
            assert!(!shown.contains("hunte") && !shown.contains("ghp_0"), "cut to {max}: {shown}");
            assert!(shown.chars().count() <= max.max(1), "cut to {max} gave {} characters: {shown}", shown.chars().count());
        }
    }
    // The cut keeps the front, or the end, and says it is cut.
    assert_eq!(clean.clip(10).as_str().chars().last(), Some('…'));
    assert_eq!(clean.tail(10).as_str().chars().next(), Some('…'));
    assert_eq!(cleaner().clean("short").clip(10), "short");
    assert_eq!(cleaner().clean("short").tail(10), "short");
    // Whole characters only.
    assert_eq!(cleaner().clean("héllo wörld").clip(6), "héllo…");
    assert_eq!(cleaner().clean("héllo wörld").tail(6), "…wörld");
}

#[test]
fn the_last_lines_and_the_first_line_of_cleaned_text_are_cleaned_text() {
    let clean = cleaner().clean(&format!("one\n\n two \nthree {SECRET}\nfour\n"));
    assert_eq!(clean.last_lines(2, " / "), "three [redacted] / four");
    assert_eq!(clean.first_line(), "one");
    assert_eq!(clean.trimmed(), clean.as_str().trim());
    assert_eq!(cleaner().clean("").last_lines(3, " / "), "");
}

#[test]
fn joining_cleaned_texts_cleans_the_whole_again() {
    // Two pieces that are each clean can make an address between them. The join is cleaned as a
    // whole: a password in an address that the pieces make together is taken out.
    let first = cleaner().clean("see https://u:");
    let second = cleaner().clean("hunter2@host/x");
    assert_eq!(second, "hunter2@host/x", "on its own it is not an address, so nothing is taken out of it");
    let joined = Clean::join(&[first, second], "");
    assert_eq!(joined, "see https://u:[redacted]@host/x");
}

#[test]
fn the_cleaned_macro_formats_and_then_cleans_what_it_made() {
    let name = "run_1";
    let said = cleaned!("{name} said https://u:hunter2@host/x and {} pieces", 3);
    assert_eq!(said, "run_1 said https://u:[redacted]@host/x and 3 pieces");
    let again: Clean = cleaned!("{said}");
    assert_eq!(again, said, "cleaning cleaned text changes nothing");
}

#[test]
fn the_process_cleaner_makes_cleaned_text_without_a_cleaner_in_hand() {
    assert_eq!(clean("via https://a:pw9@h/x"), "via https://a:[redacted]@h/x");
    assert_eq!(process().text("plain words"), "plain words");
}

#[test]
fn a_path_a_branch_a_commit_and_an_id_pass_through_cleaned_text_untouched() {
    let clean = cleaner().clean("fixed src/lib.rs on lead/trunk at a1b2c3d, run run_0193a1b2c3d4-5e6f7a8b in /Users/example/dev/crew");
    assert_eq!(clean, "fixed src/lib.rs on lead/trunk at a1b2c3d, run run_0193a1b2c3d4-5e6f7a8b in /Users/example/dev/crew");
}

// ------------------------------------------------------------ an altered mission is told

fn spec(objective: &str, check: &str) -> MissionSpec {
    MissionSpec {
        title: "deploy".into(),
        repo: None,
        base: None,
        allow_unchecked: false,
        phases: vec![PhaseSpec {
            id: "ship".into(),
            kind: PhaseKind::Work,
            objective: objective.into(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![CheckSpec { name: "up".into(), argv: vec!["curl".into(), check.into()], timeout_secs: 5 }],
            max_attempts: None,
            timeout_secs: None,
        }],
    }
}

fn started(spec: MissionSpec) -> EventKind {
    EventKind::RunStarted { title: spec.title.clone(), repo: None, phases: vec!["ship".into()], spec, effort_recorded: false }
}

#[test]
fn the_cleaner_says_when_it_altered_the_mission_text_or_a_check_of_a_run_it_stores() {
    let cleaner = cleaner();
    let plain = started(spec("make the build pass", "https://h/health"));
    assert!(!cleaner.alters_mission(&plain), "a mission with nothing to take out is stored as it is");
    let in_objective = started(spec("deploy to eu-central-1", "https://h/health"));
    assert!(cleaner.alters_mission(&in_objective), "a dropped value in the objective");
    let in_check = started(spec("make the build pass", "https://u:hunter2@h/health"));
    assert!(cleaner.alters_mission(&in_check), "a password in a check's arguments");
    let in_title = started(MissionSpec { title: format!("use {SECRET}"), ..spec("make the build pass", "https://h/health") });
    assert!(cleaner.alters_mission(&in_title), "the mission's own title");
    // What changed is what the cleaner stores, and the two agree.
    assert_ne!(cleaner.kind(in_objective.clone()), in_objective);
    assert_eq!(cleaner.kind(plain.clone()), plain);
}

#[test]
fn only_the_start_of_a_run_can_alter_a_mission() {
    let cleaner = cleaner();
    let note = EventKind::Note { level: crate::Level::Warn, message: format!("deploy to eu-central-1 {SECRET}") };
    assert!(!cleaner.alters_mission(&note), "a note is not the mission");
    let failed = EventKind::RunFinished { outcome: crate::RunOutcome::Failed { phase: None, why: FailReason::Internal { detail: SECRET.into() } } };
    assert!(!cleaner.alters_mission(&failed));
}
