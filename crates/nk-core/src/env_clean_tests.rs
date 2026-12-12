//! Round 7 (the sixth outside review): the one cleaner, at the door. What it takes out, what it
//! never alters, every kind of event, a value split across pieces, and the variables whose values
//! are too short to take out. Round 8: every kind of event is covered by construction.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::{Level, PhaseKind, Tier, Usage};
use std::collections::HashSet;
use std::path::PathBuf;

fn os(items: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    items.iter().map(|(a, b)| (OsString::from(a), OsString::from(b))).collect()
}

/// A secret that is long enough to be taken out, held by a variable the rule drops.
const SECRET: &str = "ghp_0123456789abcdef";

fn cleaner() -> Cleaner {
    Cleaner::from_vars(os(&[("PATH", "/bin"), ("GH_TOKEN", SECRET), ("HOME", "/Users/example")]))
}

#[test]
fn a_dropped_value_of_eight_characters_is_taken_out_and_a_shorter_one_is_left() {
    let cleaner = Cleaner::from_vars(os(&[("NK_LONG", "abcdefgh"), ("NK_SHORT", "abcdefg"), ("NK_NOTE", "plan"), ("AWS_REGION", "eu")]));
    assert_eq!(cleaner.text("a abcdefgh b abcdefg c plan d eu"), "a [redacted] b abcdefg c plan d eu");
}

#[test]
fn a_password_in_an_address_and_a_secret_query_value_are_masked_whatever_their_length() {
    let cleaner = Cleaner::from_vars(os(&[("PATH", "/bin")]));
    assert_eq!(cleaner.text("fatal: unable to access 'https://deploy:pw9@git.example/x.git/'"), "fatal: unable to access 'https://deploy:[redacted]@git.example/x.git/'");
    assert_eq!(cleaner.text("GET https://h.example/x?token=ab&page=2"), "GET https://h.example/x?token=[redacted]&page=2");
    assert_eq!(cleaner.text("pw9 and ab alone stay"), "pw9 and ab alone stay");
}

#[test]
fn the_value_of_a_variable_that_holds_a_secret_address_is_taken_out_whole_and_so_is_its_password_alone() {
    let cleaner = Cleaner::from_vars(os(&[("DATABASE_URL", "postgres://app:hunter2hunter2@db.internal/app")]));
    let shown = cleaner.text("url postgres://app:hunter2hunter2@db.internal/app pw hunter2hunter2");
    assert_eq!(shown, "url [redacted] pw [redacted]");
}

#[test]
fn a_path_a_branch_and_an_id_are_never_altered_even_when_a_dropped_value_is_one_of_them() {
    // A variable the rule drops whose value is a folder: the cleaner may take it out of free text,
    // but the fields that hold paths, branches, commits and ids are not looked at.
    let folder = "/Users/example/.alluka/engine/worktrees";
    let cleaner = Cleaner::from_vars(os(&[("NK_WORKTREES", folder), ("NK_BRANCH", "lead/trunk-branch")]));
    let ready = EventKind::WorkspaceReady { path: PathBuf::from(format!("{folder}/run_1")), branch: "lead/trunk-branch".into(), base_commit: "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into() };
    assert_eq!(cleaner.kind(ready.clone()), ready);
    let placed = EventKind::PlaceRecorded {
        repository: Some(Named { id: Some("repo_01J0123456789".into()), name: "crew".into() }),
        machine: Some(Named { id: Some("mch_01J0123456789".into()), name: "Joan's MacBook".into() }),
        base_ref: Some("origin/lead/trunk-branch".into()),
        target: Some("lead/trunk-branch".into()),
        target_commit: Some("a1b2c3d".into()),
    };
    assert_eq!(cleaner.kind(placed.clone()), placed);
    let call = EventKind::ToolCall { call_id: "toolu_0123456789abcdef".into(), tool: "Bash".into(), summary: "ls src/lib.rs".into() };
    assert_eq!(cleaner.kind(call.clone()), call);
    let event = Event { seq: 7, at_ms: 9, run: "run_0193a1b2c3d4-5e6f7a8b".into(), phase: Some("build".into()), attempt: Some(2), kind: ready };
    assert_eq!(cleaner.event(event.clone()), event, "the numbers, the run, the phase and the attempt are the event's own");
    // Ordinary words that hold no secret are left whatever they look like.
    assert_eq!(cleaner.text("fixed src/lib.rs on lead/trunk at a1b2c3d, run run_0193a1b2c3d4-5e6f7a8b"), "fixed src/lib.rs on lead/trunk at a1b2c3d, run run_0193a1b2c3d4-5e6f7a8b");
}

// ----------------------------------------------------------------- every kind of event

/// Declares the kinds of event, once: the enum `Kind` with one variant per kind of `EventKind`
/// (named as it is) and `Kind::ALL`, every one of them. Nothing here is counted by hand.
macro_rules! kinds {
    ($($name:ident),+ $(,)?) => {
        /// A kind of event, named as `EventKind` names it.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        enum Kind {
            $($name),+
        }

        impl Kind {
            /// Every kind there is.
            const ALL: &'static [Kind] = &[$(Kind::$name),+];
        }
    };
}

kinds!(
    RunStarted,
    RunFinished,
    WorkspaceReady,
    PhaseStarted,
    PhaseFinished,
    PhaseSkipped,
    AttemptStarted,
    AttemptFinished,
    WorkerText,
    ToolCall,
    ToolResult,
    CheckStarted,
    CheckFinished,
    ReviewFinished,
    ChangeRecorded,
    HumanAsked,
    HumanAnswered,
    CancelRequested,
    Note,
    BaselineFinished,
    PlaceRecorded,
    ProcessStarted,
);

/// Which of the kinds an event is. **No catch-all arm**: a new kind of `EventKind` does not
/// compile here until it is named; naming it needs a `Kind` of its own in the list above, and
/// that needs its samples in [`samples`], which has no catch-all arm either. So a kind of event
/// cannot be added without a sample that puts a secret in each of its texts.
fn kind_of(kind: &EventKind) -> Kind {
    match kind {
        EventKind::RunStarted { .. } => Kind::RunStarted,
        EventKind::RunFinished { .. } => Kind::RunFinished,
        EventKind::WorkspaceReady { .. } => Kind::WorkspaceReady,
        EventKind::PhaseStarted { .. } => Kind::PhaseStarted,
        EventKind::PhaseFinished { .. } => Kind::PhaseFinished,
        EventKind::PhaseSkipped { .. } => Kind::PhaseSkipped,
        EventKind::AttemptStarted { .. } => Kind::AttemptStarted,
        EventKind::AttemptFinished { .. } => Kind::AttemptFinished,
        EventKind::WorkerText { .. } => Kind::WorkerText,
        EventKind::ToolCall { .. } => Kind::ToolCall,
        EventKind::ToolResult { .. } => Kind::ToolResult,
        EventKind::CheckStarted { .. } => Kind::CheckStarted,
        EventKind::CheckFinished { .. } => Kind::CheckFinished,
        EventKind::ReviewFinished { .. } => Kind::ReviewFinished,
        EventKind::ChangeRecorded { .. } => Kind::ChangeRecorded,
        EventKind::HumanAsked { .. } => Kind::HumanAsked,
        EventKind::HumanAnswered { .. } => Kind::HumanAnswered,
        EventKind::CancelRequested { .. } => Kind::CancelRequested,
        EventKind::Note { .. } => Kind::Note,
        EventKind::BaselineFinished { .. } => Kind::BaselineFinished,
        EventKind::PlaceRecorded { .. } => Kind::PlaceRecorded,
        EventKind::ProcessStarted { .. } => Kind::ProcessStarted,
    }
}

/// Samples of one kind of event, with the secret in each of its texts (several samples for a kind
/// with sub-kinds: the failure reasons, the ways a worker exits). **No catch-all arm.**
fn samples(kind: Kind) -> Vec<EventKind> {
    let s = || SECRET.to_string();
    let words = |label: &str| format!("{label} {SECRET} done");
    let address = || vec!["curl".to_string(), format!("https://u:{SECRET}@h/x")];
    let phase = |id: &str| PhaseSpec {
        id: id.into(),
        kind: PhaseKind::Work,
        objective: words("objective"),
        persona: Some("engineer".into()),
        skills: vec![],
        depends: vec![],
        runtime: None,
        tier: Some(Tier::Work),
        checks: vec![CheckSpec { name: "tests".into(), argv: address(), timeout_secs: 5 }],
        max_attempts: None,
        timeout_secs: None,
    };
    let attempt = |exit: WorkerExit| AttemptResult { exit, usage: Usage::default(), session: Some("sess_1".into()), final_text: words("final") };
    match kind {
        Kind::RunStarted => {
            let spec = MissionSpec { title: words("title"), repo: Some(PathBuf::from("/work/repo")), base: Some("main".into()), allow_unchecked: false, phases: vec![phase("build")] };
            vec![EventKind::RunStarted { title: words("title"), repo: Some(PathBuf::from("/work/repo")), phases: vec!["build".into()], spec, effort_recorded: false }]
        }
        Kind::RunFinished => vec![
            EventKind::RunFinished { outcome: RunOutcome::Failed { phase: Some("build".into()), why: FailReason::WorkerFailed { detail: words("detail") } } },
            EventKind::RunFinished { outcome: RunOutcome::Failed { phase: None, why: FailReason::ReviewBlocked { blockers: vec![words("blocker")] } } },
            EventKind::RunFinished { outcome: RunOutcome::Failed { phase: None, why: FailReason::Rejected { by: s() } } },
            EventKind::RunFinished { outcome: RunOutcome::Failed { phase: None, why: FailReason::Internal { detail: words("detail") } } },
        ],
        Kind::WorkspaceReady => vec![EventKind::WorkspaceReady { path: PathBuf::from("/work/ws"), branch: "nk/run_1".into(), base_commit: "abc".into() }],
        Kind::PhaseStarted => vec![EventKind::PhaseStarted { kind: PhaseKind::Work }],
        Kind::PhaseFinished => vec![EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: FailReason::WorkerFailed { detail: words("detail") } } }],
        Kind::PhaseSkipped => vec![EventKind::PhaseSkipped { why: FailReason::Internal { detail: words("detail") } }],
        Kind::AttemptStarted => vec![EventKind::AttemptStarted { runtime: Runtime::Claude, model: "opus".into(), tier: Tier::Think, effort: Some("low".into()) }],
        Kind::AttemptFinished => vec![EventKind::AttemptFinished { result: attempt(WorkerExit::Crashed { exit_code: Some(1), detail: words("crash") }) }],
        Kind::WorkerText => vec![EventKind::WorkerText { text: words("said") }],
        Kind::ToolCall => vec![EventKind::ToolCall { call_id: "t1".into(), tool: "Bash".into(), summary: words("ran") }],
        Kind::ToolResult => vec![EventKind::ToolResult { call_id: "t1".into(), ok: false, summary: words("failed") }],
        Kind::CheckStarted => vec![EventKind::CheckStarted { check: "tests".into(), argv: address() }],
        Kind::CheckFinished => vec![EventKind::CheckFinished { check: "tests".into(), passed: false, exit_code: Some(1), duration_ms: 3, output_tail: words("output"), place: None }],
        Kind::ReviewFinished => vec![
            EventKind::ReviewFinished {
                passed: false,
                blockers: vec![words("blocker")],
                warnings: vec![words("warning")],
                earlier: Vec::new(),
                open_in_work: Vec::new(),
                open_elsewhere: Vec::new(),
            },
            // A review of a fix: every new text is one a reviewer may have copied a secret into.
            EventKind::ReviewFinished {
                passed: false,
                blockers: vec![words("blocker")],
                warnings: Vec::new(),
                earlier: vec![
                    crate::EarlierBlocker { text: words("earlier"), fixed: false, why: words("why") },
                    crate::EarlierBlocker { text: words("fixed one"), fixed: true, why: String::new() },
                ],
                open_in_work: vec![words("open in the work")],
                open_elsewhere: vec![words("open elsewhere")],
            },
        ],
        Kind::ChangeRecorded => vec![EventKind::ChangeRecorded { commit: "abc".into(), files_changed: 1, insertions: 2, deletions: 3 }],
        Kind::HumanAsked => {
            vec![EventKind::HumanAsked { ask: HumanAsk { ask_id: "a1".into(), title: words("title"), detail: words("detail"), options: vec![words("option"), "stop".into()] } }]
        }
        Kind::HumanAnswered => vec![EventKind::HumanAnswered { answer: HumanAnswer { ask_id: "a1".into(), answer: words("answer"), by: s() } }],
        Kind::CancelRequested => vec![EventKind::CancelRequested { by: s() }],
        Kind::Note => vec![EventKind::Note { level: Level::Warn, message: words("note") }],
        Kind::BaselineFinished => vec![EventKind::BaselineFinished { check: "tests".into(), passed: true, exit_code: Some(0), duration_ms: 3, output_tail: words("output"), place: None }],
        Kind::PlaceRecorded => vec![EventKind::PlaceRecorded {
            repository: Some(Named { id: Some("repo_1".into()), name: words("repository") }),
            machine: Some(Named { id: None, name: words("machine") }),
            base_ref: Some("lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        }],
        Kind::ProcessStarted => vec![EventKind::ProcessStarted { pid: 4242, started: 1_731_600_000_123_456, tag: 0x5eed_0000_cafe_0001, role: crate::ProcessRole::Worker }],
    }
}

#[test]
fn every_kind_has_samples_that_are_of_that_kind_and_named_as_it() {
    let mut seen: HashSet<String> = HashSet::new();
    for kind in Kind::ALL {
        let found = samples(*kind);
        assert!(!found.is_empty(), "no sample of {kind:?}");
        for sample in &found {
            assert_eq!(kind_of(sample), *kind, "a sample of {kind:?} is of another kind: {sample:?}");
            // The variant is named as its kind: a kind cannot be mapped to another one's name to
            // get round having a sample of its own.
            assert!(format!("{sample:?}").starts_with(&format!("{kind:?} ")), "{kind:?} is not the name of {sample:?}");
        }
        assert!(seen.insert(format!("{kind:?}")), "{kind:?} is listed twice");
    }
}

#[test]
fn an_event_of_every_kind_with_a_secret_in_each_of_its_texts_has_the_secret_nowhere_once_cleaned() {
    let cleaner = cleaner();
    let door = Door::new(cleaner.clone());
    let mut seq = 0u64;
    for kind in Kind::ALL {
        for sample in samples(*kind) {
            let name = format!("{sample:?}").chars().take(40).collect::<String>();
            for cleaned in [cleaner.kind(sample.clone()), door.kind(Some(&"build".into()), Some(1), sample.clone())] {
                seq += 1;
                let stored = serde_json::to_string(&Event { seq, at_ms: 1, run: "run_1".into(), phase: None, attempt: None, kind: cleaned }).unwrap();
                assert!(!stored.contains(SECRET) && !stored.contains(&SECRET[..12]), "the secret is in what would be stored for {name}: {stored}");
            }
        }
    }
}

#[test]
fn what_the_cleaner_changes_in_an_event_is_only_the_secret() {
    let cleaner = cleaner();
    let kind = EventKind::Note { level: Level::Warn, message: format!("could not fetch https://u:{SECRET}@host/x.git for lead/trunk at /work/repo") };
    assert_eq!(
        cleaner.kind(kind),
        EventKind::Note { level: Level::Warn, message: "could not fetch https://u:[redacted]@host/x.git for lead/trunk at /work/repo".into() }
    );
}

// --------------------------------------------------------------- a value split across pieces

fn said(door: &Door, phase: &str, text: &str) -> String {
    match door.kind(Some(&phase.into()), Some(1), EventKind::WorkerText { text: text.to_string() }) {
        EventKind::WorkerText { text } => text,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_value_split_in_two_at_every_point_does_not_stay_in_what_was_written() {
    for cut in 1..SECRET.len() {
        let door = Door::new(cleaner());
        let (first, second) = SECRET.split_at(cut);
        let one = said(&door, "build", &format!("the token is {first}"));
        let two = said(&door, "build", &format!("{second} and that is all"));
        let written = format!("{one}{two}");
        assert!(!written.contains(SECRET), "cut at {cut}: {written}");
        assert!(!written.contains(second), "the rest of the value is not in the second piece, cut at {cut}: {written}");
        if cut >= 4 {
            assert!(!written.contains(&SECRET[..4]), "four characters or more of the start are taken out of the first piece, cut at {cut}: {written}");
        }
        assert!(one.starts_with("the token is "), "the words before the value stay: {one}");
        assert!(two.ends_with(" and that is all"), "the words after the value stay: {two}");
    }
}

#[test]
fn a_value_split_in_three_pieces_is_taken_out_of_each() {
    let door = Door::new(cleaner());
    let first = said(&door, "build", &format!("x {}", &SECRET[..6]));
    let second = said(&door, "build", &SECRET[6..13]);
    let third = said(&door, "build", &SECRET[13..]);
    let written = format!("{first}{second}{third}");
    assert!(!written.contains(&SECRET[..6]) && !written.contains(&SECRET[6..13]) && !written.contains(&SECRET[13..]), "{written}");
    assert!(first.starts_with("x "), "{first}");
}

#[test]
fn an_ordinary_end_of_a_piece_and_a_start_of_the_next_are_left() {
    let door = Door::new(cleaner());
    assert_eq!(said(&door, "build", "we ran the build, then"), "we ran the build, then");
    assert_eq!(said(&door, "build", "the tests"), "the tests");
    // Three characters of the start of a value at the end of a piece are too few to take out.
    assert_eq!(said(&door, "build", "ends in ghp"), "ends in ghp");
}

#[test]
fn pieces_of_another_phase_or_attempt_are_not_joined() {
    let door = Door::new(cleaner());
    said(&door, "build", &format!("start {}", &SECRET[..10]));
    let other_phase = said(&door, "review", &SECRET[10..]);
    assert_eq!(other_phase, &SECRET[10..], "a piece of another phase does not finish a value of this one");
}

#[test]
fn the_door_remembers_no_more_of_a_piece_than_the_longest_value_is_long() {
    let door = Door::new(cleaner());
    said(&door, "build", &"é".repeat(10_000));
    said(&door, "build", &"z".repeat(10_000));
    let tails = door.tails.lock().unwrap();
    assert!(tails.values().all(|tail| tail.len() < SECRET.len()), "{:?}", tails.values().map(String::len).collect::<Vec<_>>());
    assert_eq!(tails.len(), 1);
}

#[test]
fn a_door_with_no_value_to_take_out_remembers_nothing_and_still_masks_a_password() {
    let door = Door::new(Cleaner::from_vars(os(&[("PATH", "/bin")])));
    assert_eq!(said(&door, "build", "see https://a:pw9@h/x"), "see https://a:[redacted]@h/x");
    assert!(door.tails.lock().unwrap().is_empty());
}

#[test]
fn what_a_tool_printed_is_a_stream_of_its_own() {
    let door = Door::new(cleaner());
    let printed = |door: &Door, text: &str| match door.kind(Some(&"build".into()), Some(1), EventKind::ToolResult { call_id: "t".into(), ok: false, summary: text.to_string() }) {
        EventKind::ToolResult { summary, .. } => summary,
        other => panic!("{other:?}"),
    };
    let one = printed(&door, &format!("error: {}", &SECRET[..9]));
    let two = printed(&door, &SECRET[9..]);
    assert!(!format!("{one}{two}").contains(&SECRET[9..]), "{one} {two}");
    // What the worker said before does not finish a value that a tool began to print.
    let door = Door::new(cleaner());
    said(&door, "build", &SECRET[..9]);
    assert_eq!(printed(&door, &SECRET[9..]), &SECRET[9..]);
}

// ------------------------------------------------------- the variables whose values are short

#[test]
fn the_new_review_texts_are_cleaned_exactly_as_blockers_are() {
    let cleaner = cleaner();
    let said = format!("src/a.rs:3 the token {SECRET} is printed");
    let kind = EventKind::ReviewFinished {
        passed: false,
        blockers: vec![said.clone()],
        warnings: Vec::new(),
        earlier: vec![crate::EarlierBlocker { text: said.clone(), fixed: false, why: said.clone() }],
        open_in_work: vec![said.clone()],
        open_elsewhere: vec![said.clone()],
    };
    let cleaned = cleaner.text(&said);
    assert!(!cleaned.contains(SECRET), "{cleaned}");
    match cleaner.kind(kind) {
        EventKind::ReviewFinished { blockers, earlier, open_in_work, open_elsewhere, .. } => {
            assert_eq!(blockers, std::slice::from_ref(&cleaned));
            assert_eq!((earlier[0].text.as_str(), earlier[0].why.as_str(), earlier[0].fixed), (cleaned.as_str(), cleaned.as_str(), false));
            assert_eq!(open_in_work, std::slice::from_ref(&cleaned));
            assert_eq!(open_elsewhere, [cleaned]);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_variables_whose_values_are_too_short_to_take_out_are_named_and_no_value_is() {
    let vars = os(&[
        ("NK_NOTE", "plan"),
        ("GH_TOKEN", SECRET),
        ("AWS_REGION", "eu-west"),
        ("HOME", "/Users/example"),
        ("OTHER", "tiny"),
        ("CREW_SERVER", ""),
        ("FEED", "https://h/x?token=ab"),
    ]);
    let names = short_value_names(vars);
    assert_eq!(names, ["AWS_REGION", "NK_NOTE"]);
    assert!(!names.iter().any(|n| n.contains("plan") || n.contains("eu-west")));
}
