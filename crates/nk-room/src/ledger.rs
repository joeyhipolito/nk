//! The ledger: one JSON line in `ledger.jsonl` of the room's folder for every hold that ended.
//!
//! It is written when a [`crate::Held`] is dropped, and it is best effort: a ledger that cannot be
//! opened or written costs the job nothing but one line on stderr. The slot lock files are never
//! touched. Over [`LIMIT`] the file is renamed to `ledger.1.jsonl` (replacing an older one) and a
//! new one is started, so that the ledger is bounded at about twice the limit.

use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The size at which `ledger.jsonl` is rotated, checked before an append.
const LIMIT: u64 = 5 * 1024 * 1024;

/// What the room's folder keeps the ledger in.
pub const FILE: &str = "ledger.jsonl";
/// The rotated ledger.
pub const OLD_FILE: &str = "ledger.1.jsonl";

/// What a job that held a slot (or ran without one) leaves in the ledger.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Entry {
    pub name: String,
    /// `None` for a job that ran without room.
    pub slot: Option<u32>,
    /// `granted`, `despite` or `without_room`.
    pub how: &'static str,
    pub waited_ms: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub pid: u32,
}

/// Appends `entry` to the ledger in `room`, rotating first when it is over the limit.
pub(crate) fn append(room: &Path, entry: &Entry) {
    append_with_limit(room, entry, LIMIT);
}

/// [`append`] with a limit of the caller's choice (the tests lower it).
pub(crate) fn append_with_limit(room: &Path, entry: &Entry, limit: u64) {
    if let Err(why) = try_append(room, entry, limit) {
        // Not the stderr print macro: it panics on a closed stderr, and this runs inside `Drop for Held`.
        let _ = writeln!(std::io::stderr(), "nk: room ledger not written: {why}");
    }
}

fn try_append(room: &Path, entry: &Entry, limit: u64) -> std::io::Result<()> {
    let path: PathBuf = room.join(FILE);
    if std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() > limit) {
        std::fs::rename(&path, room.join(OLD_FILE))?;
    }
    let mut line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{How, Room};
    use nk_core::CancelToken;

    fn lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn entry(how: &'static str) -> Entry {
        Entry { name: "job".into(), slot: Some(0), how, waited_ms: 1, start_ms: 10, end_ms: 20, pid: 1 }
    }

    #[test]
    fn ledger_records_hold_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let room = Room::at(dir.path());
        let held = room.acquire("lane-a: build", &CancelToken::new()).unwrap();
        assert!(held.holds_a_slot());
        assert!(!dir.path().join(FILE).exists(), "nothing is written while the slot is held");
        drop(held);
        let got = lines(&dir.path().join(FILE));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["name"], "lane-a: build");
        assert_eq!(got[0]["how"], "granted");
        assert_eq!(got[0]["slot"], 0);
        assert_eq!(got[0]["pid"], std::process::id());
        assert!(got[0]["end_ms"].as_u64().unwrap() >= got[0]["start_ms"].as_u64().unwrap());
    }

    #[test]
    fn ledger_records_without_room() {
        let dir = tempfile::tempdir().unwrap();
        // One slot, wait limit zero, and the slot is taken by a lock held here.
        std::fs::write(dir.path().join("room.json"), r#"{"heavy_slots": 1}"#).unwrap();
        let room = Room::at(dir.path()).with_wait_limit(std::time::Duration::from_millis(50)).with_poll(std::time::Duration::from_millis(10));
        let first = room.acquire("first", &CancelToken::new()).unwrap();
        let second = room.acquire("second", &CancelToken::new()).unwrap();
        assert!(matches!(second.how(), How::WithoutRoom { .. }), "{:?}", second.how());
        drop(second);
        let got = lines(&dir.path().join(FILE));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["name"], "second");
        assert_eq!(got[0]["how"], "without_room");
        assert!(got[0]["slot"].is_null());
        drop(first);
        assert_eq!(lines(&dir.path().join(FILE)).len(), 2);
    }

    #[test]
    fn ledger_passed_through_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let room = Room::from_vars(&|name| match name {
            "NK_ROOM_DIR" => Some(dir.path().display().to_string()),
            "NK_ROOM_HELD" => Some("1".into()),
            _ => None,
        });
        let held = room.acquire("child", &CancelToken::new()).unwrap();
        assert_eq!(held.how(), &How::PassedThrough);
        drop(held);
        assert!(!dir.path().join(FILE).exists());
    }

    #[test]
    fn ledger_unwritable_does_not_fail_job() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(FILE)).unwrap();
        let room = Room::at(dir.path());
        let held = room.acquire("job", &CancelToken::new()).unwrap();
        assert!(held.holds_a_slot());
        drop(held);
        assert!(dir.path().join(FILE).is_dir());
    }

    #[test]
    fn ledger_failure_line_never_panics() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(FILE)).unwrap();
        append_with_limit(dir.path(), &entry("granted"), 1_000_000);
        assert!(dir.path().join(FILE).is_dir());
    }

    #[test]
    fn ledger_rotates_over_limit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "x".repeat(100)).unwrap();
        std::fs::write(dir.path().join(OLD_FILE), "older").unwrap();
        append_with_limit(dir.path(), &entry("granted"), 50);
        assert_eq!(std::fs::read_to_string(dir.path().join(OLD_FILE)).unwrap(), "x".repeat(100));
        assert_eq!(lines(&dir.path().join(FILE)).len(), 1);
        append_with_limit(dir.path(), &entry("granted"), 1_000_000);
        assert_eq!(lines(&dir.path().join(FILE)).len(), 2, "under the limit it appends");
    }
}
