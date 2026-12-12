//! A dropped writer lets go of the log at once.
//!
//! The lock is the operating system's `flock`, which belongs to the open file description, not
//! to the descriptor. A program that was forked while the lock file was open (another thread of
//! the process starting a child) holds a copy of that description from the fork until it has
//! finished starting, and starting a program that is new to the machine can take seconds (the
//! system checks it first). While it does, a lock that is released only by closing the file is
//! still held after the writer was dropped. Found as the `nk-cli` test
//! `listing_a_real_log_with_an_unpriced_attempt_gives_its_floor` failing now and then with "the
//! run log ... already has a writer", on a busy Mac.

use super::*;
use nk_core::{EventKind, Level};

fn run() -> RunId {
    RunId::new(1_700_000_000_000, 4)
}

fn note() -> EventKind {
    EventKind::Note { level: Level::Info, message: "x".into() }
}

#[test]
fn a_dropped_writer_lets_go_although_a_copy_of_its_lock_file_is_still_open_somewhere() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &run()).unwrap();
    log.emit(None, None, note()).unwrap();
    let path = log.path().to_path_buf();
    // What a child forked just now holds until it has started: a copy of the same open file
    // description.
    let copy = log._lock.try_clone().unwrap();

    drop(log);

    let again = RunLog::open(&path);
    assert!(again.is_ok(), "a dropped writer still holds the log: {:?}", again.err());
    drop(copy);
}

#[test]
fn a_writer_that_is_alive_still_refuses_a_second_one() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &run()).unwrap();
    let copy = log._lock.try_clone().unwrap();
    let refused = RunLog::open(log.path()).err().map(|fault| fault.message);
    assert!(refused.is_some_and(|message| message.contains("already has a writer")));
    drop(copy);
}

#[test]
fn a_log_reopened_over_and_over_after_each_drop_never_finds_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let log = RunLog::create(dir.path(), &run()).unwrap();
    let path = log.path().to_path_buf();
    drop(log);
    for round in 0..200 {
        let log = RunLog::open(&path).unwrap_or_else(|fault| panic!("round {round}: {fault}"));
        log.emit(None, None, note()).unwrap();
    }
    assert_eq!(read_events(&path).unwrap().len(), 200);
}
