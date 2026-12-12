//! Round 7 (the sixth outside review): the log cleans every text where it writes it, so every
//! maker of text (a worker, a check, git's own words, the engine) is covered without knowing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::env::Cleaner;
use nk_core::{Level, RunOutcome};
use std::ffi::OsString;

const SECRET: &str = "ghp_0123456789abcdef";

fn door() -> Door {
    Door::new(Cleaner::from_vars([(OsString::from("GH_TOKEN"), OsString::from(SECRET)), (OsString::from("PATH"), OsString::from("/bin"))]))
}

fn rid() -> RunId {
    RunId::new(1_700_000_000_000, 7)
}

fn log_in(dir: &Path) -> RunLog {
    RunLog::create(dir, &rid()).unwrap().with_door(door())
}

fn note(message: &str) -> EventKind {
    EventKind::Note { level: Level::Warn, message: message.to_string() }
}

/// What the file holds, as one piece of text.
fn file_text(log: &RunLog) -> String {
    fs::read_to_string(log.path()).unwrap()
}

#[test]
fn a_git_failures_words_with_an_address_that_has_a_password_never_reach_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let log = log_in(dir.path());
    // What `nk-git` says when a fetch fails, as the wiring puts it in a note.
    let stored = log
        .emit(None, None, note("git fetch failed for origin: fatal: unable to access 'https://deploy:hunter2@git.example/crew.git/': Could not resolve host"))
        .unwrap();
    assert!(!file_text(&log).contains("hunter2"), "{}", file_text(&log));
    match &stored.kind {
        EventKind::Note { message, .. } => assert!(message.contains("https://deploy:[redacted]@git.example/crew.git/"), "{message}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_dropped_value_in_any_kind_of_text_is_taken_out_of_the_file_what_comes_back_and_what_the_reporters_see() {
    struct Seen(Mutex<Vec<Event>>);
    impl Reporter for Seen {
        fn on_event(&self, event: &Event) {
            lock(&self.0).push(event.clone());
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let log = log_in(dir.path());
    let seen = Arc::new(Seen(Mutex::new(Vec::new())));
    log.add_reporter(seen.clone());
    let returned = [
        log.emit(None, None, note(&format!("the token {SECRET} was refused"))).unwrap(),
        log.emit(Some(&"build".into()), Some(1), EventKind::CheckFinished { check: "tests".into(), passed: false, exit_code: Some(1), duration_ms: 1, output_tail: format!("curl -H {SECRET}"), place: None }).unwrap(),
        log.emit(None, None, EventKind::RunFinished { outcome: RunOutcome::Failed { phase: None, why: nk_core::FailReason::Internal { detail: format!("boom {SECRET}") } } }).unwrap(),
    ];
    assert!(!file_text(&log).contains(SECRET) && !file_text(&log).contains(&SECRET[..12]), "{}", file_text(&log));
    for event in returned.iter().chain(lock(&seen.0).iter()) {
        assert!(!format!("{event:?}").contains(&SECRET[..12]), "{event:?}");
    }
    assert_eq!(read_events(log.path()).unwrap().len(), 3);
}

#[test]
fn a_path_a_branch_a_commit_and_an_id_are_written_as_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let log = log_in(dir.path());
    let ready = EventKind::WorkspaceReady { path: "/Users/example/.alluka/engine/worktrees/run_x/repo".into(), branch: "nk/run_x".into(), base_commit: "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into() };
    let call = EventKind::ToolCall { call_id: "toolu_01ABCDEFGHIJ".into(), tool: "Bash".into(), summary: "git log lead/trunk -3".into() };
    let written = [log.emit(None, None, ready.clone()).unwrap(), log.emit(Some(&"build".into()), Some(2), call.clone()).unwrap()];
    assert_eq!((&written[0].kind, &written[1].kind), (&ready, &call));
    let back = read_events(log.path()).unwrap();
    assert_eq!((&back[0].kind, &back[1].kind, back[1].phase.as_ref().map(PhaseId::as_str), back[1].attempt), (&ready, &call, Some("build"), Some(2)));
}

#[test]
fn a_value_split_across_two_pieces_the_worker_said_does_not_stay_in_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let log = log_in(dir.path());
    let say = |text: &str| log.emit(Some(&"build".into()), Some(1), EventKind::WorkerText { text: text.to_string() }).unwrap();
    say(&format!("the key is {}", &SECRET[..9]));
    say(&format!("{} and so on", &SECRET[9..]));
    let text = file_text(&log);
    assert!(!text.contains(&SECRET[9..]) && !text.contains(&SECRET[..9]), "{text}");
    assert!(text.contains("the key is [redacted]") && text.contains("[redacted] and so on"), "{text}");
}

#[test]
fn a_reopened_log_cleans_what_it_writes_too_and_the_numbers_go_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = {
        let log = log_in(dir.path());
        log.emit(None, None, note("first")).unwrap();
        log.path().to_path_buf()
    };
    let log = RunLog::open(&path).unwrap().with_door(door());
    let next = log.emit(None, None, note(&format!("again {SECRET}"))).unwrap();
    assert_eq!(next.seq, 2);
    assert!(!file_text(&log).contains(SECRET));
}

#[test]
fn a_log_made_the_ordinary_way_cleans_a_password_in_an_address_whatever_the_environment_is() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &rid()).unwrap();
    log.emit(None, None, note("see https://a:pw9@host/x?token=ab&x=1")).unwrap();
    let text = file_text(&log);
    assert!(!text.contains("pw9") && !text.contains("token=ab&"), "{text}");
}
