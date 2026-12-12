//! What `nk room status` shows: the slots, the line of waiters, and the Mac's own signals.

use crate::GIB;
use crate::human;
use serde::Serialize;

/// One slot: free, or who holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SlotStatus {
    pub slot: u32,
    pub free: bool,
    /// Who holds it (what the holder called itself); `None` for a free slot.
    pub name: Option<String>,
    pub pid: Option<u32>,
    pub folder: Option<String>,
    /// When the holder got it, in milliseconds since the Unix epoch.
    pub since_ms: Option<u64>,
    /// How long the holder has had it, in seconds.
    pub held_secs: Option<u64>,
}

/// One waiter, in the order it will be served.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WaiterStatus {
    /// 1 is next.
    pub position: u32,
    pub name: String,
    pub pid: u32,
    pub folder: String,
    pub since_ms: u64,
    pub waited_secs: u64,
}

/// Everything `nk room status` says. A reading that could not be taken is `null` in JSON
/// (`memory_pressure` is the word `unknown`) and `unknown` in the text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    /// The room's folder.
    pub room_dir: String,
    /// `false` when `NK_ROOM=off`: every waiter then runs at once and takes nothing.
    pub enabled: bool,
    pub heavy_slots: u32,
    pub wait_secs: u64,
    pub min_free_disk_gb: u64,
    /// How long the Mac's signals may hold a start back, in seconds (0: never).
    pub signal_wait_secs: u64,
    pub slots: Vec<SlotStatus>,
    pub waiters: Vec<WaiterStatus>,
    /// `normal`, `warning`, `critical` or `unknown`.
    pub memory_pressure: String,
    /// Swap in use, in MB.
    pub swap_used_mb: Option<u64>,
    /// Free space on the home volume, in whole GB.
    pub free_disk_gb: Option<u64>,
}

/// How many slot lines, and how many waiter lines, the text shows before it says "and N more":
/// the text is never more than 12 lines (a header, a signals line, the line that says the room's
/// files are not to be deleted, and these).
const SLOT_LINES: usize = 4;
const WAITER_LINES: usize = 3;

impl Status {
    /// The text form: at most 12 lines.
    pub fn text(&self, now_ms: u64) -> String {
        let mut lines = Vec::new();
        let off = if self.enabled { "" } else { " (OFF: NK_ROOM=off, every job runs at once and takes nothing)" };
        let slots = if self.heavy_slots == 1 { "1 heavy job".to_string() } else { format!("{} heavy jobs", self.heavy_slots) };
        lines.push(format!(
            "This Mac's room: {slots} at a time; a job waits up to {} and keeps {} GB of disk free; {}{off}",
            human(self.wait_secs),
            self.min_free_disk_gb,
            if self.signal_wait_secs == 0 { "the Mac's signals never hold a start back".to_string() } else { format!("the Mac's signals hold a start back for {} at most", human(self.signal_wait_secs)) }
        ));
        for slot in self.slots.iter().take(SLOT_LINES) {
            if slot.free {
                lines.push(format!("slot {}: free", slot.slot));
            } else {
                let name = slot.name.clone().unwrap_or_else(|| "someone".to_string());
                let pid = slot.pid.map(|p| format!("pid {p}, ")).unwrap_or_default();
                let held = slot.held_secs.map(|s| format!("{} so far", human(s))).unwrap_or_else(|| "for a time not known".to_string());
                let folder = slot.folder.clone().filter(|f| !f.is_empty()).map(|f| format!(" in {f}")).unwrap_or_default();
                lines.push(format!("slot {}: held by {name} ({pid}{held}){folder}", slot.slot));
            }
        }
        if self.slots.len() > SLOT_LINES {
            let rest = &self.slots[SLOT_LINES..];
            let free = rest.iter().filter(|s| s.free).count();
            lines.push(format!("and {} more slots ({free} free)", rest.len()));
        }
        if self.waiters.is_empty() {
            lines.push("nobody is waiting".to_string());
        }
        for waiter in self.waiters.iter().take(WAITER_LINES) {
            let waited = now_ms.saturating_sub(waiter.since_ms) / 1000;
            lines.push(format!("waiting, number {}: {} (pid {}, {} so far)", waiter.position, waiter.name, waiter.pid, human(waited)));
        }
        if self.waiters.len() > WAITER_LINES {
            lines.push(format!("and {} more waiting", self.waiters.len() - WAITER_LINES));
        }
        let swap = self.swap_used_mb.map_or("unknown".to_string(), |mb| format!("{mb} MB"));
        let disk = self.free_disk_gb.map_or("unknown".to_string(), |gb| format!("{gb} GB"));
        lines.push(format!("memory pressure: {}; swap in use: {swap}; free disk: {disk}", self.memory_pressure));
        lines.push(format!("the files in {} are the locks: do not delete them", self.room_dir));
        lines.join("\n")
    }
}

/// Whole GB in a number of bytes.
pub(crate) fn whole_gb(bytes: u64) -> u64 {
    bytes / GIB
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(n: u32, free: bool) -> SlotStatus {
        if free {
            SlotStatus { slot: n, free, name: None, pid: None, folder: None, since_ms: None, held_secs: None }
        } else {
            SlotStatus { slot: n, free, name: Some("cargo test".into()), pid: Some(10 + n), folder: Some("/w".into()), since_ms: Some(1), held_secs: Some(250) }
        }
    }

    fn status(slots: Vec<SlotStatus>, waiters: usize) -> Status {
        Status {
            room_dir: "/r".into(),
            enabled: true,
            heavy_slots: slots.len() as u32,
            wait_secs: 3600,
            min_free_disk_gb: 40,
            signal_wait_secs: 120,
            slots,
            waiters: (0..waiters)
                .map(|i| WaiterStatus { position: i as u32 + 1, name: format!("w{i}"), pid: 99, folder: "/x".into(), since_ms: 0, waited_secs: 0 })
                .collect(),
            memory_pressure: "unknown".into(),
            swap_used_mb: None,
            free_disk_gb: None,
        }
    }

    #[test]
    fn the_text_is_never_more_than_twelve_lines_however_many_slots_and_waiters() {
        for (slots, waiters) in [(1, 0), (2, 5), (64, 50), (6, 4)] {
            let text = status((0..slots).map(|n| slot(n, n % 2 == 0)).collect(), waiters).text(10_000);
            assert!(text.lines().count() <= 12, "{slots} slots, {waiters} waiters:\n{text}");
        }
    }

    #[test]
    fn the_text_says_who_holds_a_slot_and_that_an_unread_signal_is_unknown() {
        let text = status(vec![slot(0, false)], 1).text(60_000);
        assert!(text.contains("slot 0: held by cargo test (pid 10, 4m 10s so far) in /w"), "{text}");
        assert!(text.contains("waiting, number 1: w0 (pid 99, 1m 0s so far)"), "{text}");
        assert!(text.contains("memory pressure: unknown; swap in use: unknown; free disk: unknown"), "{text}");
        assert!(text.contains("the files in /r are the locks: do not delete them"), "{text}");
        assert!(text.contains("the Mac's signals hold a start back for 2m 0s at most"), "the status prints the signal_wait_secs setting: {text}");
    }
}
