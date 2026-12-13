//! `nk room usage [--hours N] [--json]`: how busy the room's slots were, from the ledger that
//! `nk-room` appends to (`ledger.jsonl`, and `ledger.1.jsonl` after a rotation) in the room's folder.
//! It reads only.

use crate::commands::EXIT_OK;
use crate::room::exit_for;
use crate::wiring::stderr_line;
use nk_core::{Fault, Outcome, now_ms};
use nk_room::{Room, human};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

/// A wait longer than this counts as a long wait.
const LONG_WAIT_MS: u64 = 5 * 60 * 1000;
/// How many holders the report names.
const TOP: usize = 10;

/// One line of the ledger, as `nk-room` writes it.
#[derive(Debug, Deserialize)]
struct Line {
    name: String,
    slot: Option<u32>,
    waited_ms: u64,
    start_ms: u64,
    end_ms: u64,
}

/// One holder in the report.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Holder {
    pub name: String,
    pub holds: u64,
    pub held_secs: u64,
    pub waited_secs: u64,
}

/// The report; its JSON keys are the ones `--json` prints.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Usage {
    pub window_secs: u64,
    pub heavy_slots: u32,
    pub busy_pct: f64,
    pub waited_secs: u64,
    pub holds: u64,
    pub long_waits: u64,
    pub without_room: u64,
    pub skipped: u64,
    pub holders: Vec<Holder>,
}

/// `nk room usage`.
pub(crate) fn run_room_usage(hours: u64, json: bool) -> i32 {
    match usage_in(&Room::from_env(), hours, json, now_ms()) {
        Ok(text) => {
            // A closed pipe is not an error.
            let _ = writeln!(std::io::stdout(), "{text}");
            EXIT_OK
        }
        Err(fault) => {
            stderr_line(&format!("nk: {}", fault.message));
            exit_for(fault.kind)
        }
    }
}

fn usage_in(room: &Room, hours: u64, json: bool, now: u64) -> Outcome<String> {
    let dir = room.dir()?;
    let heavy_slots = room.settings()?.heavy_slots;
    let Some(lines) = read_ledger(dir) else {
        return Ok("no holds are recorded yet".to_string());
    };
    let usage = measure(&lines.0, lines.1, heavy_slots, hours, now);
    if json {
        serde_json::to_string_pretty(&usage).map_err(|e| Fault::internal(format!("cannot encode the usage: {e}")))
    } else {
        Ok(text(&usage))
    }
}

/// The lines of both ledger files (the older first) and how many could not be read; `None` when neither file exists.
fn read_ledger(dir: &Path) -> Option<(Vec<Line>, u64)> {
    let (mut lines, mut skipped, mut found) = (Vec::new(), 0, false);
    for file in ["ledger.1.jsonl", "ledger.jsonl"] {
        let Ok(content) = std::fs::read(dir.join(file)) else { continue };
        found = true;
        for raw in String::from_utf8_lossy(&content).lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str::<Line>(raw) {
                Ok(line) => lines.push(line),
                Err(_) => skipped += 1,
            }
        }
    }
    found.then_some((lines, skipped))
}

/// The report for the `hours` that end at `now`.
fn measure(lines: &[Line], skipped: u64, heavy_slots: u32, hours: u64, now: u64) -> Usage {
    let window_ms = hours * 3_600_000;
    let from = now.saturating_sub(window_ms);
    let (mut waited_ms, mut holds, mut long_waits, mut without_room) = (0u64, 0u64, 0u64, 0u64);
    let mut per_slot: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
    // name -> (holds, held ms, waited ms)
    let mut holders: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    for line in lines {
        // A hold counts when any of it falls inside the window.
        if line.end_ms < from || line.start_ms > now {
            continue;
        }
        waited_ms += line.waited_ms;
        if line.waited_ms > LONG_WAIT_MS {
            long_waits += 1;
        }
        let Some(slot) = line.slot else {
            without_room += 1;
            continue;
        };
        holds += 1;
        let (start, end) = (line.start_ms.max(from), line.end_ms.min(now));
        let held = end.saturating_sub(start);
        per_slot.entry(slot).or_default().push((start, end.max(start)));
        let who = line.name.split([' ', ':']).next().unwrap_or_default().to_string();
        let entry = holders.entry(who).or_default();
        entry.0 += 1;
        entry.1 += held;
        entry.2 += line.waited_ms;
    }
    let busy_ms: u64 = per_slot.values_mut().map(|spans| union_ms(spans)).sum();
    // Slots numbered at or above a lowered `heavy_slots` still show in the ledger: count them too.
    let seen = u32::try_from(per_slot.len()).unwrap_or(u32::MAX);
    let capacity_ms = window_ms as f64 * f64::from(heavy_slots.max(seen));
    let busy_pct = if capacity_ms > 0.0 { ((busy_ms as f64 * 100.0 / capacity_ms * 10.0).round() / 10.0).min(100.0) } else { 0.0 };
    let mut top: Vec<Holder> = holders
        .into_iter()
        .map(|(name, (holds, held, waited))| Holder { name, holds, held_secs: held / 1000, waited_secs: waited / 1000 })
        .collect();
    top.sort_by(|a, b| b.held_secs.cmp(&a.held_secs).then(b.holds.cmp(&a.holds)).then_with(|| a.name.cmp(&b.name)));
    top.truncate(TOP);
    Usage { window_secs: window_ms / 1000, heavy_slots, busy_pct, waited_secs: waited_ms / 1000, holds, long_waits, without_room, skipped, holders: top }
}

/// The time covered by `spans`, an overlap counted once.
fn union_ms(spans: &mut [(u64, u64)]) -> u64 {
    spans.sort_unstable();
    let (mut total, mut reach) = (0u64, 0u64);
    for &(start, end) in spans.iter() {
        let start = start.max(reach);
        if end > start {
            total += end - start;
        }
        reach = reach.max(end);
    }
    total
}

fn text(u: &Usage) -> String {
    let mut out = vec![
        format!("window: {} ({} slot{})", human(u.window_secs), u.heavy_slots, if u.heavy_slots == 1 { "" } else { "s" }),
        format!("busy: {:.1}%", u.busy_pct),
        format!("holds: {} ({} waited more than 5 minutes, {} ran without room)", u.holds, u.long_waits, u.without_room),
        format!("total waited: {}", human(u.waited_secs)),
    ];
    if u.skipped > 0 {
        out.push(format!("skipped {} unreadable lines", u.skipped));
    }
    if !u.holders.is_empty() {
        out.push("top holders:".to_string());
        for h in &u.holders {
            out.push(format!("  {}: {} hold{}, held {}, waited {}", h.name, h.holds, if h.holds == 1 { "" } else { "s" }, human(h.held_secs), human(h.waited_secs)));
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;
    const NOW: u64 = 100 * HOUR;

    fn line(slot: u32, start_ms: u64, end_ms: u64) -> Line {
        Line { name: "job".into(), slot: Some(slot), waited_ms: 0, start_ms, end_ms }
    }

    #[test]
    fn busy_share_never_over_100_after_slots_lowered() {
        let lines = [line(0, NOW - HOUR, NOW), line(1, NOW - HOUR, NOW)];
        let u = measure(&lines, 0, 1, 1, NOW);
        assert_eq!(u.busy_pct, 100.0);
    }

    #[test]
    fn hold_across_window_edge_is_clipped() {
        let half = HOUR / 2;
        let edge = [line(0, NOW - HOUR - half, NOW - HOUR + half)];
        assert_eq!(measure(&edge, 0, 1, 1, NOW).busy_pct, 50.0);
        let inside = [line(0, NOW - HOUR, NOW - half)];
        assert_eq!(measure(&inside, 0, 1, 1, NOW).busy_pct, 50.0);
        let both = [line(0, NOW - HOUR - half, NOW - HOUR + half), line(0, NOW - half, NOW)];
        assert_eq!(measure(&both, 0, 1, 1, NOW).busy_pct, 100.0);
    }
}
