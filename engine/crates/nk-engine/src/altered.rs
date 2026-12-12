//! A run whose stored mission was changed by the cleaner is not carried on.
//!
//! The run log cleans every text where it writes it, and that includes the mission: its title, a
//! phase's objective and a check's command. When the cleaner changes any of them (a value of an
//! environment variable it hides, the password of an address), the log no longer holds the
//! exact mission, and carrying on with it would run words the person did not write (an objective
//! that says "deploy to [redacted]") without a word of warning. The log says so in its first line
//! (`"mission_altered":true`, written by `nk-log`); a resume reads that line and refuses.
//!
//! The field name is repeated here, not imported: this crate depends on `nk-core` and no other
//! crate of the engine. `nk-cli`'s end-to-end test (`tests/altered.rs`) runs a real run and a real
//! resume, so the two names cannot drift apart unseen.

use nk_core::{Fault, Outcome};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// The field of a log's first line that says the stored mission is not the exact one.
pub(crate) const FIELD: &str = "mission_altered";

/// What a refused resume says, in plain words.
pub(crate) const REFUSAL: &str = "the log of this run does not hold the exact mission: the mission text or a check held a value that is hidden from logs (a value of an environment variable, or a password in an address), and it was replaced by [redacted] when the mission was stored. Carrying on would run words that are not yours, so start the run again";

/// Refuses (`Fault::invalid`) a log whose first line says the stored mission was changed by the
/// cleaner. A log that cannot be read, or whose first line is not an event, is not refused here:
/// resuming has its own checks for those.
pub(crate) fn refuse_if_altered(log: &Path) -> Outcome<()> {
    let Ok(file) = File::open(log) else { return Ok(()) };
    let mut first = String::new();
    if BufReader::new(file).read_line(&mut first).is_err() {
        return Ok(());
    }
    let altered = serde_json::from_str::<serde_json::Value>(first.trim()).ok().and_then(|line| line.get(FIELD).and_then(serde_json::Value::as_bool)).unwrap_or(false);
    if altered { Err(Fault::invalid(REFUSAL)) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_with(first_line: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        std::fs::write(&path, format!("{first_line}\n{{\"seq\":2}}\n")).unwrap();
        (dir, path)
    }

    #[test]
    fn a_log_whose_first_line_says_the_mission_was_altered_is_refused_in_plain_words() {
        let (_dir, path) = log_with(r#"{"seq":1,"at_ms":1,"run":"run_1","phase":null,"attempt":null,"type":"run_started","mission_altered":true}"#);
        let fault = refuse_if_altered(&path).unwrap_err();
        assert_eq!(fault.kind, nk_core::FaultKind::Invalid);
        assert!(fault.message.contains("does not hold the exact mission") && fault.message.contains("start the run again"), "{}", fault.message);
    }

    #[test]
    fn a_log_that_says_nothing_or_says_no_resumes_as_before() {
        let (_dir, path) = log_with(r#"{"seq":1,"at_ms":1,"run":"run_1","phase":null,"attempt":null,"type":"run_started"}"#);
        assert!(refuse_if_altered(&path).is_ok());
        let (_dir, path) = log_with(r#"{"seq":1,"mission_altered":false}"#);
        assert!(refuse_if_altered(&path).is_ok());
    }

    #[test]
    fn a_log_that_cannot_be_read_is_left_to_the_checks_of_resuming() {
        let dir = tempfile::tempdir().unwrap();
        assert!(refuse_if_altered(&dir.path().join("missing.jsonl")).is_ok());
        let (_dir, path) = log_with("not json at all");
        assert!(refuse_if_altered(&path).is_ok());
        let empty = dir.path().join("empty.jsonl");
        std::fs::write(&empty, "").unwrap();
        assert!(refuse_if_altered(&empty).is_ok());
    }

    #[test]
    fn only_the_first_line_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        std::fs::write(&path, "{\"seq\":1}\n{\"seq\":2,\"mission_altered\":true}\n").unwrap();
        assert!(refuse_if_altered(&path).is_ok());
    }
}
