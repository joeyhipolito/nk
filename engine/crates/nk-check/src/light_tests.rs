//! A light check takes no room. Each test has a room folder of its own and a stand-in for the Mac's signals; none
//! reads the real `~/.alluka` or the real memory pressure.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_room::{Pressure, Room, Signals};
use std::fs;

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

/// A check as a mission line gives it: `bash -o pipefail -c <command>`.
fn bash(name: &str, command: &str, timeout_secs: u64) -> CheckSpec {
    CheckSpec { name: name.into(), argv: ["bash", "-o", "pipefail", "-c", command].iter().map(|s| (*s).to_string()).collect(), timeout_secs }
}

/// A room in a folder of the test's own with `settings` in its `room.json` (a wait limit of 5 seconds unless the settings say one).
fn room_with(dir: &Path, settings: &str) -> Room {
    let settings = if settings.contains("wait_secs") { settings.to_string() } else { settings.replacen('}', ", \"wait_secs\": 5}", 1) };
    fs::write(dir.join("room.json"), settings).unwrap();
    Room::at(dir).with_signals(Arc::new(Calm)).with_poll(Duration::from_millis(10)).with_note_after(Duration::from_millis(300))
}

fn never() -> CancelToken {
    CancelToken::new()
}

/// The room's one slot is held by another job for 3 seconds. Returns the room, what ran the check, and whether the holder still held
/// the slot when the check ended.
fn with_the_slot_held(settings: &str, check: &CheckSpec) -> (CheckResult, bool, Vec<nk_room::WaitNote>) {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), settings);
    let holder = room.acquire("the-holder", &never()).unwrap();
    assert!(holder.holds_a_slot());
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(2500));
        drop(holder);
    });
    let checker = ProcessChecker::new().with_room(room.clone());
    let _ = nk_room::take_wait_notes();
    let result = checker.run(check, work.path(), &never()).unwrap();
    let still_held = !room.status().unwrap().slots[0].free;
    let notes = nk_room::take_wait_notes();
    release.join().unwrap();
    (result, still_held, notes)
}

/// Rule 1: a light check runs while the only slot is held by another job, ends before that job gives the slot back, and writes no note.
#[test]
fn a_light_check_runs_while_the_only_room_slot_is_held_and_ends_before_it_is_given_back_with_no_note() {
    let (result, still_held, notes) = with_the_slot_held(r#"{"heavy_slots": 1}"#, &bash("light", "echo light-ran | grep -q light && test -n x", 5));
    assert!(result.passed, "{result:?}");
    assert!(still_held, "the check ended while the holder still had the slot: it did not wait for it");
    assert!(notes.is_empty(), "a light check writes no room note: {notes:?}");
    assert!(result.duration_ms < 2000, "{} ms", result.duration_ms);
}

/// Rule 1: a heavy check still waits, and writes its note.
#[test]
fn a_heavy_check_still_waits_for_the_room_and_writes_its_note() {
    // `sleep` is not a light program.
    let (result, still_held, notes) = with_the_slot_held(r#"{"heavy_slots": 1}"#, &bash("heavy", "sleep 0.1", 10));
    assert!(result.passed, "{result:?}");
    assert!(!still_held, "the check ran only after the holder gave the slot back");
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].text.contains("for room on this Mac (held by the-holder)"), "{}", notes[0].text);
}

/// A check whose argv is not the `bash -o pipefail -c` shape cannot be read, so it is heavy, whatever it says.
#[test]
fn a_check_that_is_not_bash_pipefail_c_is_heavy_even_when_its_text_is_light() {
    let check = CheckSpec { name: "old".into(), argv: vec!["sh".into(), "-c".into(), "echo hi".into()], timeout_secs: 10 };
    let (result, still_held, notes) = with_the_slot_held(r#"{"heavy_slots": 1}"#, &check);
    assert!(result.passed && !still_held, "{result:?}: it waited for the room");
    assert_eq!(notes.len(), 1, "{notes:?}");
}

/// `light_programs` replaces the default: a program it names is light, one it leaves out is heavy.
#[test]
fn light_programs_in_room_json_replaces_the_default_list() {
    let (result, still_held, notes) = with_the_slot_held(r#"{"heavy_slots": 1, "light_programs": ["sleep"]}"#, &bash("added", "sleep 0.1", 10));
    assert!(result.passed && still_held && notes.is_empty(), "sleep is light here: {result:?} {still_held} {notes:?}");
    let (result, still_held, notes) = with_the_slot_held(r#"{"heavy_slots": 1, "light_programs": ["sleep"]}"#, &bash("gone", "echo hi | grep -q hi", 10));
    assert!(result.passed && !still_held, "grep is not in the list any more, so the check waited: {result:?}");
    assert_eq!(notes.len(), 1, "{notes:?}");
}

/// An empty `light_programs` means no check is light.
#[test]
fn an_empty_light_programs_list_makes_no_check_light() {
    let (result, still_held, notes) = with_the_slot_held(r#"{"heavy_slots": 1, "light_programs": []}"#, &bash("none", "echo hi", 10));
    assert!(result.passed && !still_held, "{result:?}: even `echo` waited");
    assert_eq!(notes.len(), 1, "{notes:?}");
}

/// A bad `light_programs` is refused by name, and the check is not run: the room cannot tell whether it is light, so it is heavy, and a
/// heavy check meets the room's refusal.
#[test]
fn a_bad_light_programs_value_fails_the_check_with_the_rooms_words_and_starts_no_command() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), r#"{"light_programs": "grep"}"#);
    let checker = ProcessChecker::new().with_room(room);
    let fault = checker.run(&bash("x", "echo hi > ran", 5), work.path(), &never()).expect_err("refused");
    assert!(fault.message.contains("`light_programs`") && fault.message.contains("check `x`"), "{}", fault.message);
    assert!(!work.path().join("ran").exists(), "the command was not started under settings nobody chose");
}

/// A light check starts as any check does, with one difference: it holds no room, so its command is not told it does.
#[test]
fn a_light_check_is_not_started_as_a_holder_and_a_heavy_one_is() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let room = room_with(dir.path(), r#"{"heavy_slots": 1, "light_programs": ["echo", "printenv"]}"#);
    let checker = ProcessChecker::new().with_room(room);
    let light = checker.run(&bash("light", "echo \"held=${NK_ROOM_HELD-unset}\"", 5), work.path(), &never()).unwrap();
    assert!(light.passed && light.output_tail.contains("held=unset"), "{light:?}");
    let heavy = checker.run(&bash("heavy", "sh -c 'echo held=$NK_ROOM_HELD'", 5), work.path(), &never()).unwrap();
    assert!(heavy.passed && heavy.output_tail.contains("held=1"), "{heavy:?}");
}

/// The time limit of a light check is what it was.
#[test]
fn the_time_limit_of_a_light_check_is_unchanged() {
    // The slot is held for 2.5 s: a check that waited for it would end after that, not after its own second; and the limit counts from
    // the start of the command, not from the start of any wait (W5 of the review: with a free slot a heavy check times out at 1 s too).
    let began = Instant::now();
    let (result, still_held, notes) = with_the_slot_held(r#"{"heavy_slots": 1, "light_programs": ["sleep"]}"#, &bash("slow", "sleep 5", 1));
    assert!(result.timed_out && !result.passed, "{result:?}");
    assert!(still_held && notes.is_empty(), "it did not wait for the slot: {still_held} {notes:?}");
    assert!(result.duration_ms >= 900 && result.duration_ms < 2000, "{} ms", result.duration_ms);
    assert!(began.elapsed() < Duration::from_secs(4), "{:?}", began.elapsed());
}

/// With no room given at all, a check with the mission line's shape is what it was: no variable, no note.
#[test]
fn a_light_check_with_no_room_given_is_what_it_was() {
    let work = tempfile::tempdir().unwrap();
    let result = ProcessChecker::new().run(&bash("plain", "echo \"held=${NK_ROOM_HELD-unset}\"", 5), work.path(), &never()).unwrap();
    assert!(result.passed && result.output_tail.contains("held=unset"), "{result:?}");
}

/// N1 of the review: the signal that ended a command is told apart from its exit code, for a caller that says `128 plus the signal`.
#[test]
fn the_signal_that_ended_a_command_can_be_asked_for_once() {
    let work = tempfile::tempdir().unwrap();
    let checker = ProcessChecker::new();
    let _ = take_signal();
    let ended = checker.run(&bash("killed", "kill -TERM $$", 10), work.path(), &never()).unwrap();
    assert_eq!(ended.exit_code, None);
    assert_eq!(take_signal(), Some(15));
    assert_eq!(take_signal(), None, "once");
    let exited = checker.run(&bash("exited", "exit 3", 10), work.path(), &never()).unwrap();
    assert_eq!((exited.exit_code, take_signal()), (Some(3), None));
}
