//! Every check takes room on this Mac. Each test has a room folder of its own and a
//! stand-in for the Mac's signals; none reads the real `~/.alluka` or the real memory pressure.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_room::{Pressure, Room, Signals, WaitNote};
use std::fs;

/// A Mac that is fine.
#[derive(Debug)]
struct Calm;

impl Signals for Calm {
    fn memory_pressure(&self) -> Option<Pressure> {
        Some(Pressure::Normal)
    }
    fn swap_used_bytes(&self) -> Option<u64> {
        Some(0)
    }
    fn free_disk_bytes(&self) -> Option<u64> {
        Some(500 * nk_room::GIB)
    }
}

fn sh(name: &str, script: &str, timeout_secs: u64) -> CheckSpec {
    CheckSpec { name: name.into(), argv: vec!["sh".into(), "-c".into(), script.into()], timeout_secs }
}

/// A room in a folder of the test's own, with `settings` in its `room.json`, and a wait limit of 5
/// seconds unless the settings say one: a broken rule fails in seconds instead of waiting an hour.
fn room_with(dir: &Path, settings: &str) -> Room {
    let settings = if settings.contains("wait_secs") { settings.to_string() } else { settings.replacen('}', ", \"wait_secs\": 5}", 1) };
    fs::write(dir.join("room.json"), settings).unwrap();
    Room::at(dir).with_signals(Arc::new(Calm)).with_poll(Duration::from_millis(10))
}

fn never() -> CancelToken {
    CancelToken::new()
}

#[test]
fn the_checks_time_limit_starts_at_the_spawn_not_at_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), r#"{"heavy_slots": 1}"#);
    let holder = room.acquire("holder", &never()).unwrap();
    // The room is given back after 3 s, far longer than the check's whole limit of 1 s.
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(3000));
        drop(holder);
    });
    let checker = ProcessChecker::new().with_room(room);
    let result = checker.run(&sh("quick", "exit 0", 1), work.path(), &never()).unwrap();
    release.join().unwrap();
    assert!(result.passed && !result.timed_out, "a limit that ran during the wait would have ended it: {result:?}");
    // Compared with the 3000 ms wait, not with a clock guess: the check's own time must be well under it (a loaded Mac may take
    // more than a second to start and run `exit 0`).
    assert!(result.duration_ms < 1500, "the check's own time leaves the wait out: {} ms", result.duration_ms);
}

#[test]
fn a_long_wait_is_recorded_on_the_thread_and_a_short_one_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), r#"{"heavy_slots": 1}"#).with_note_after(Duration::from_millis(300));
    let checker = ProcessChecker::new().with_room(room.clone());
    let _ = nk_room::take_wait_notes();

    // Room at once: no note.
    assert!(checker.run(&sh("free", "exit 0", 5), work.path(), &never()).unwrap().passed);
    assert!(nk_room::take_wait_notes().is_empty(), "a check that got room at once leaves no note");

    // A wait of 0.7 s, over the 0.3 s the room was told to count as long.
    let holder = room.acquire("lane-a", &never()).unwrap();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(700));
        drop(holder);
    });
    assert!(checker.run(&sh("slow", "exit 0", 5), work.path(), &never()).unwrap().passed);
    release.join().unwrap();
    let notes: Vec<WaitNote> = nk_room::take_wait_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(!notes[0].without_room);
    assert!(notes[0].text.starts_with("waited ") && notes[0].text.contains("for room on this Mac (held by lane-a)"), "{}", notes[0].text);
}

#[test]
fn a_check_that_ran_without_room_says_so_and_who_held_it() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), r#"{"heavy_slots": 1, "wait_secs": 1}"#);
    let _holder = room.acquire("the-release-pipeline", &never()).unwrap();
    let checker = ProcessChecker::new().with_room(room);
    let _ = nk_room::take_wait_notes();
    let result = checker.run(&sh("late", "exit 0", 5), work.path(), &never()).unwrap();
    assert!(result.passed, "a check is never lost to a slot: {result:?}");
    let notes = nk_room::take_wait_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].without_room && notes[0].text.contains("the-release-pipeline") && notes[0].text.contains("ran without it"), "{}", notes[0].text);
}

#[test]
fn with_no_room_given_the_checker_is_what_it_was() {
    let work = tempfile::tempdir().unwrap();
    let _ = nk_room::take_wait_notes();
    let result = ProcessChecker::new().run(&sh("plain", "echo \"${NK_ROOM_HELD-unset}\"", 5), work.path(), &never()).unwrap();
    assert!(result.passed);
    assert_eq!(result.output_tail, "unset\n", "no variable is added when no room is given");
    assert!(nk_room::take_wait_notes().is_empty(), "no note either");
    assert!(ProcessChecker::default().room.is_none(), "the default checker has no room");
}

#[test]
fn a_check_holds_a_slot_while_its_command_runs_and_starts_it_as_a_holder() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), r#"{"heavy_slots": 1}"#);
    let checker = ProcessChecker::new().with_room(room.clone());
    let path = work.path().to_path_buf();
    let slow = thread::spawn(move || checker.run(&sh("slow", "echo \"held=$NK_ROOM_HELD\"; sleep 1", 10), &path, &CancelToken::new()).unwrap());
    // While the command runs, the one slot is the check's.
    let until = Instant::now() + Duration::from_secs(5);
    let mut held_by = None;
    while Instant::now() < until {
        let status = room.status().unwrap();
        if !status.slots[0].free {
            held_by = status.slots[0].name.clone();
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(held_by.as_deref(), Some("check slow"));
    let result = slow.join().unwrap();
    assert!(result.passed && result.output_tail.contains("held=1"), "{result:?}");
    assert!(room.status().unwrap().slots[0].free, "the slot is given back when the command ends");
}

#[test]
fn settings_the_room_refuses_fail_the_check_with_the_rooms_words_and_start_no_command() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), r#"{"heavy_slot": 2}"#);
    let checker = ProcessChecker::new().with_room(room);
    let fault = checker.run(&sh("x", "touch ran", 5), work.path(), &never()).expect_err("refused");
    assert!(fault.message.contains("`heavy_slot`") && fault.message.contains("check `x`"), "{}", fault.message);
    assert!(!work.path().join("ran").exists(), "the command was not started under settings nobody chose");
}

#[test]
fn a_cancel_while_waiting_for_room_stops_the_check_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), r#"{"heavy_slots": 1}"#);
    let _holder = room.acquire("holder", &never()).unwrap();
    let checker = ProcessChecker::new().with_room(room.clone());
    let cancel = CancelToken::new();
    let (token, path) = (cancel.clone(), work.path().to_path_buf());
    let waiting = thread::spawn(move || checker.run(&sh("waits", "touch ran", 5), &path, &token));
    // Wait until the check is in the line, then cancel.
    let until = Instant::now() + Duration::from_secs(10);
    while room.status().unwrap().waiters.is_empty() {
        assert!(Instant::now() < until, "the check never joined the line");
        thread::sleep(Duration::from_millis(5));
    }
    let asked = Instant::now();
    cancel.cancel();
    let fault = waiting.join().unwrap().expect_err("cancelled");
    assert_eq!(fault.kind, FaultKind::Cancelled);
    assert!(asked.elapsed() < Duration::from_secs(3), "{:?}", asked.elapsed());
    assert!(!work.path().join("ran").exists(), "the command never started");
}

#[test]
fn a_room_that_cannot_be_used_does_not_fail_the_check_it_runs_without_room_and_the_note_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    // The room's folder is under a file, as a sandboxed worker's room is: nothing can be made there.
    let file = dir.path().join("a-file");
    fs::write(&file, "x").unwrap();
    let room = Room::at(file.join("room")).with_signals(Arc::new(Calm));
    let checker = ProcessChecker::new().with_room(room);
    let _ = nk_room::take_wait_notes();
    let result = checker.run(&sh("sandboxed", "echo ran > ran; exit 0", 5), work.path(), &never()).unwrap();
    assert!(result.passed, "a check is never lost to the room: {result:?}");
    assert!(work.path().join("ran").exists(), "the command ran");
    let notes = nk_room::take_wait_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].without_room && notes[0].text.contains("the room could not be used") && notes[0].text.contains("ran without it"), "{}", notes[0].text);
}

#[test]
fn a_check_that_took_a_free_slot_at_the_limit_despite_the_macs_signals_says_so() {
    #[derive(Debug)]
    struct Pressed;
    impl Signals for Pressed {
        fn memory_pressure(&self) -> Option<Pressure> {
            Some(Pressure::Warning)
        }
        fn swap_used_bytes(&self) -> Option<u64> {
            None
        }
        fn free_disk_bytes(&self) -> Option<u64> {
            None
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("room.json"), r#"{"heavy_slots": 1, "wait_secs": 1}"#).unwrap();
    let room = Room::at(dir.path()).with_signals(Arc::new(Pressed)).with_poll(Duration::from_millis(10));
    let checker = ProcessChecker::new().with_room(room.clone());
    let _ = nk_room::take_wait_notes();
    let result = checker.run(&sh("pressed", "exit 0", 5), work.path(), &never()).unwrap();
    assert!(result.passed);
    let notes = nk_room::take_wait_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].without_room && notes[0].text.contains("ran despite: memory pressure is warning"), "{}", notes[0].text);
    assert!(room.status().unwrap().slots[0].free, "and the slot was given back when the command ended");
}

#[test]
fn a_check_held_back_by_a_signal_runs_after_signal_wait_secs_and_the_note_says_it_ran_despite_it() {
    #[derive(Debug)]
    struct Pressed;
    impl Signals for Pressed {
        fn memory_pressure(&self) -> Option<Pressure> {
            Some(Pressure::Warning)
        }
        fn swap_used_bytes(&self) -> Option<u64> {
            None
        }
        fn free_disk_bytes(&self) -> Option<u64> {
            None
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    // A long wait limit, a short signal wait: only the signal rule can start this check.
    fs::write(dir.path().join("room.json"), r#"{"heavy_slots": 1, "wait_secs": 60, "signal_wait_secs": 1}"#).unwrap();
    let room = Room::at(dir.path()).with_signals(Arc::new(Pressed)).with_poll(Duration::from_millis(10));
    let checker = ProcessChecker::new().with_room(room.clone());
    let _ = nk_room::take_wait_notes();
    let result = checker.run(&sh("pressed", "exit 0", 5), work.path(), &never()).unwrap();
    assert!(result.passed);
    let notes = nk_room::take_wait_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].without_room && notes[0].text.contains("ran despite: memory pressure is warning"), "{}", notes[0].text);
}
