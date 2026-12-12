//! `RunLog::create` takes up the folder of a run that never began. The loop names a run
//! before the engine makes its log, so a crash can leave the folder with no events in it; starting that run under
//! its id must work. Anything else that exists is refused as before.

use super::*;
use nk_core::{EventKind, Level};

fn run() -> RunId {
    RunId::new(1_700_000_000_000, 9)
}

fn note() -> EventKind {
    EventKind::Note { level: Level::Info, message: "x".into() }
}

/// The folder of `run` as a cut-off start leaves it, with `events` as the events file (`None`: no file at all).
fn cut_off(runs: &Path, events: Option<&str>) -> PathBuf {
    let dir = runs.join(run().as_str());
    fs::create_dir_all(&dir).unwrap();
    if let Some(text) = events {
        fs::write(dir.join(EVENTS_FILE), text).unwrap();
    }
    dir
}

fn started_fine(runs: &Path) {
    let log = RunLog::create(runs, &run()).unwrap_or_else(|fault| panic!("a run that never began is taken up: {fault}"));
    let first = log.emit(None, None, note()).unwrap();
    assert_eq!(first.seq, 1, "numbering begins at 1");
    assert_eq!(read_events(log.path()).unwrap().len(), 1);
}

#[test]
fn a_folder_with_no_events_file_is_taken_up() {
    let runs = tempfile::tempdir().unwrap();
    cut_off(runs.path(), None);
    started_fine(runs.path());
}

#[test]
fn a_folder_with_an_empty_events_file_is_taken_up() {
    let runs = tempfile::tempdir().unwrap();
    cut_off(runs.path(), Some(""));
    started_fine(runs.path());
}

#[test]
fn a_folder_whose_events_file_holds_only_a_torn_first_line_is_taken_up_and_the_torn_bytes_are_gone() {
    let runs = tempfile::tempdir().unwrap();
    let dir = cut_off(runs.path(), Some("{\"seq\":1,\"at_ms\":5,\"run\":\"run_"));
    started_fine(runs.path());
    let text = fs::read_to_string(dir.join(EVENTS_FILE)).unwrap();
    assert!(!text.contains("at_ms\":5"), "the torn line was cut off: {text}");
}

#[test]
fn a_folder_whose_lock_another_writer_holds_is_refused_as_already_existing() {
    let runs = tempfile::tempdir().unwrap();
    let dir = cut_off(runs.path(), Some(""));
    let _writer = acquire_lock(&dir).unwrap();
    let refused = RunLog::create(runs.path(), &run());
    assert!(refused.as_ref().is_err_and(|fault| fault.message.contains("already exists")), "{:?}", refused.err());
}

#[test]
fn a_run_that_has_an_event_is_refused_as_already_existing_and_its_log_is_left_alone() {
    let runs = tempfile::tempdir().unwrap();
    let first = RunLog::create(runs.path(), &run()).unwrap();
    first.emit(None, None, note()).unwrap();
    let path = first.path().to_path_buf();
    drop(first);
    let before = fs::read(&path).unwrap();
    let refused = RunLog::create(runs.path(), &run());
    assert!(refused.as_ref().is_err_and(|fault| fault.message.contains("already exists")), "{:?}", refused.err());
    assert_eq!(fs::read(&path).unwrap(), before);
}
