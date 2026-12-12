//! The room's folder on disk: slots and tickets.
//!
//! ```text
//! <room>/room.json                       the settings (optional)
//! <room>/slots/slot-0.lock, slot-1.lock  one file per slot
//! <room>/tickets/<ms>-<pid>-<n>.ticket   one file per waiter
//! ```
//!
//! Both kinds of file work the same way: the file is **locked for as long as its owner lives**
//! (`nk_proc::HeldLock`, an `flock` that the system drops when the owner dies however it
//! dies, `kill -9` too). Nothing is ever marked "taken" or "full again" by hand, so nothing can
//! be left behind. Whether a slot is free, or a waiter is still there, is asked by trying to
//! take its lock: if that works, the owner is gone.
//!
//! What a file says about its owner (who, where, since when) is written after the lock is had
//! and is only for people to read. A reader that finds it empty or cut treats the owner as
//! unnamed; it never decides anything from it.
//!
//! A waiter also touches its ticket (sets its modification time) at every look, so that a ticket
//! whose owner is stopped or stuck can be told from one that is waiting: see [`Ticket::ahead`].

use nk_core::{Fault, Outcome};
use nk_proc::HeldLock;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

/// Who holds a slot or waits with a ticket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Who {
    pub pid: u32,
    pub name: String,
    pub folder: String,
    /// For a waiter, when it joined the line; for a holder, when it was given the slot.
    pub at_ms: u64,
}

impl Who {
    /// The name to show: what the owner called itself, or its process id when it left no name.
    pub fn shown(&self) -> String {
        if self.name.is_empty() { format!("process {}", self.pid) } else { self.name.clone() }
    }
}

/// The folder of the slot files.
fn slots_dir(room: &Path) -> PathBuf {
    room.join("slots")
}

/// The folder of the ticket files.
fn tickets_dir(room: &Path) -> PathBuf {
    room.join("tickets")
}

/// The file of slot number `index`.
pub(crate) fn slot_path(room: &Path, index: u32) -> PathBuf {
    slots_dir(room).join(format!("slot-{index}.lock"))
}

/// Writes who the owner is into the file it holds the lock on. The file is written in place, never
/// replaced: a replaced file is another file, and the lock is on the first. Best effort, because
/// it is only for people to read.
pub(crate) fn write_who(path: &Path, who: &Who) {
    let Ok(text) = serde_json::to_string(who) else { return };
    let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(path) else { return };
    if file.set_len(0).is_ok() {
        let _ = writeln!(file, "{text}");
    }
}

/// What the file says about its owner. A file that holds only a process id (what the lock writes
/// before the owner has said who it is) names the process.
pub(crate) fn read_who(path: &Path) -> Option<Who> {
    let text = std::fs::read_to_string(path).ok()?;
    if let Ok(who) = serde_json::from_str::<Who>(text.trim()) {
        return Some(who);
    }
    let pid: u32 = text.trim().parse().ok()?;
    Some(Who { pid, name: String::new(), folder: String::new(), at_ms: 0 })
}

/// A waiter's place in the line. Holding it is holding the lock on its file; letting it go
/// removes the file, and the lock goes with the process however the process ends.
#[derive(Debug)]
pub(crate) struct Ticket {
    /// Never read; held so that the lock lasts as long as the ticket.
    _lock: HeldLock,
    path: PathBuf,
    /// The file's name without its ending. Names sort in the order the waiters came: the
    /// time in milliseconds, then the process id, then a count for waiters of one process.
    key: String,
}

static TICKET_COUNT: AtomicU32 = AtomicU32::new(0);

impl Ticket {
    /// Joins the line. The ticket's name carries the time, so older tickets sort first; two
    /// waiters of the same millisecond are ordered by their process ids.
    pub fn create(room: &Path, who: &Who) -> Outcome<Ticket> {
        let dir = tickets_dir(room);
        std::fs::create_dir_all(&dir).map_err(|e| Fault::io(format!("cannot make {}: {e}", dir.display())))?;
        for _ in 0..64 {
            let count = TICKET_COUNT.fetch_add(1, Ordering::SeqCst) % 1_000_000;
            let key = format!("{:013}-{:010}-{:06}", who.at_ms, who.pid, count);
            let path = dir.join(format!("{key}.ticket"));
            match HeldLock::try_take(&path) {
                Ok(Some(lock)) => {
                    write_who(&path, who);
                    return Ok(Ticket { _lock: lock, path, key });
                }
                // Somebody (a prober that saw the file made) holds it for a moment: take the next name.
                Ok(None) => continue,
                Err(e) => return Err(Fault::io(format!("cannot make the ticket {}: {e}", path.display()))),
            }
        }
        Err(Fault::io(format!("cannot make a ticket in {}: every name was taken", dir.display())))
    }

    /// Says that this waiter is still there: the ticket's modification time is set to now. A waiter
    /// does this at every look, so that a ticket nobody touches any more (its owner is stopped, or
    /// stuck) can be told from one that is waiting. Best effort.
    pub fn touch(&self) {
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&self.path) {
            let _ = file.set_modified(SystemTime::now());
        }
    }

    /// How many waiters that are still alive came before this one. A ticket whose owner is gone
    /// is removed by whoever sees it, so it never blocks anybody. A ticket whose owner holds it
    /// but has not touched it for `stale_after` (a waiter that is stopped, or stuck) is passed
    /// over: it is not counted, and it is not removed, because its owner may yet come back.
    pub fn ahead(&self, room: &Path, stale_after: Duration) -> usize {
        let mut older = 0;
        for (key, path) in list_tickets(room) {
            if key >= self.key {
                break;
            }
            match HeldLock::try_take(&path) {
                // The lock was free: nobody holds this ticket any more. Remove it while it is ours.
                Ok(Some(_dead)) => {
                    let _ = std::fs::remove_file(&path);
                }
                // Held, or not to be told: counted as a waiter that is there, unless nobody has touched it for long.
                Ok(None) | Err(_) => {
                    if !untouched_for(&path, stale_after) {
                        older += 1;
                    }
                }
            }
        }
        older
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // The file first; the lock (a field) is dropped after this body.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether the file has not been modified for longer than `limit`. A file whose time cannot be
/// read counts as touched.
fn untouched_for(path: &Path, limit: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age > limit)
}

/// The tickets in the folder as (name without its ending, path), oldest first.
fn list_tickets(room: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(tickets_dir(room)) else { return Vec::new() };
    let mut found: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let key = name.strip_suffix(".ticket")?.to_string();
            Some((key, entry.path()))
        })
        .collect();
    found.sort();
    found
}

/// What looking for a free slot found.
pub(crate) enum SlotTry {
    /// A slot is taken: its number and its lock.
    Taken(u32, HeldLock),
    /// Every slot that can be used is held, by these (what each file says about its holder), the
    /// one held longest first.
    Full(Vec<Option<Who>>),
    /// No slot can be used at all: the folder or every slot file is broken. The words say what.
    Unusable(String),
}

/// Takes the first free slot of `count`, if there is one. The slot is the file's lock. A slot
/// whose file cannot be used (a link in its place, a file that is not ours to write) is passed
/// over and the ones after it are still tried; only when none can be used is the room unusable.
pub(crate) fn try_slots(room: &Path, count: u32) -> SlotTry {
    let dir = slots_dir(room);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return SlotTry::Unusable(format!("cannot make {}: {e}", dir.display()));
    }
    let mut held: Vec<Option<Who>> = Vec::new();
    let mut broken: Vec<String> = Vec::new();
    for index in 0..count {
        let path = slot_path(room, index);
        match HeldLock::try_take(&path) {
            Ok(Some(lock)) => return SlotTry::Taken(index, lock),
            Ok(None) => held.push(read_who(&path)),
            Err(e) => broken.push(format!("cannot take the slot {}: {e}", path.display())),
        }
    }
    if held.is_empty() && !broken.is_empty() {
        return SlotTry::Unusable(broken.join("; "));
    }
    held.sort_by_key(|who| who.as_ref().map_or(u64::MAX, |w| w.at_ms));
    SlotTry::Full(held)
}

/// Who holds the slots that are held, the one that has held longest first, found by a look that
/// takes nothing (a free slot is tried and given back at once). A free slot's file still names its
/// last holder, who is not named here.
pub(crate) fn held_by(room: &Path, count: u32) -> Vec<Option<Who>> {
    let mut found: Vec<Option<Who>> = (0..count)
        .filter_map(|index| match look_at_slot(room, index) {
            SlotLook::Free => None,
            SlotLook::Held(who) => Some(who),
        })
        .collect();
    found.sort_by_key(|who| who.as_ref().map_or(u64::MAX, |w| w.at_ms));
    found
}

/// What a look at slot `index` found: free, or held by whoever the file names.
pub(crate) enum SlotLook {
    Free,
    Held(Option<Who>),
}

/// Looks at a slot without keeping it: the lock is tried and, when it was free, given back at
/// once. A slot whose file does not exist is free and is not made.
pub(crate) fn look_at_slot(room: &Path, index: u32) -> SlotLook {
    let path = slot_path(room, index);
    if !path.exists() {
        return SlotLook::Free;
    }
    match HeldLock::try_take(&path) {
        Ok(Some(_free)) => SlotLook::Free,
        Ok(None) | Err(_) => SlotLook::Held(read_who(&path)),
    }
}

/// The waiters that are still there, oldest first. Tickets whose owners are gone are left out
/// (and left alone: a look changes nothing).
pub(crate) fn live_waiters(room: &Path) -> Vec<Who> {
    let mut found = Vec::new();
    for (_, path) in list_tickets(room) {
        match HeldLock::try_take(&path) {
            Ok(Some(_dead)) => {}
            Ok(None) | Err(_) => {
                if let Some(who) = read_who(&path) {
                    found.push(who);
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(pid: u32, at_ms: u64) -> Who {
        Who { pid, name: format!("p{pid}"), folder: "/".into(), at_ms }
    }

    #[test]
    fn two_waiters_of_one_millisecond_are_ordered_by_their_process_ids() {
        let dir = tempfile::tempdir().unwrap();
        // The higher pid joins first, in the same millisecond: the lower pid is still served first.
        let high = Ticket::create(dir.path(), &who(900, 5_000)).unwrap();
        let low = Ticket::create(dir.path(), &who(100, 5_000)).unwrap();
        assert_eq!(low.ahead(dir.path(), Duration::from_secs(30)), 0, "pid 100 is first");
        assert_eq!(high.ahead(dir.path(), Duration::from_secs(30)), 1, "pid 900 has one ahead");
        // A waiter of an earlier millisecond is ahead of both, whatever its pid.
        let early = Ticket::create(dir.path(), &who(999_999, 4_999)).unwrap();
        assert_eq!((early.ahead(dir.path(), Duration::from_secs(30)), low.ahead(dir.path(), Duration::from_secs(30))), (0, 1));
    }

    #[test]
    fn a_ticket_nobody_has_touched_for_long_is_passed_over_not_removed_and_touching_brings_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let first = Ticket::create(dir.path(), &who(1, 1_000)).unwrap();
        let second = Ticket::create(dir.path(), &who(2, 2_000)).unwrap();
        let limit = Duration::from_secs(30);
        assert_eq!(second.ahead(dir.path(), limit), 1, "a fresh ticket counts");
        // Its owner stops: the ticket's time is a minute old.
        let old = SystemTime::now() - Duration::from_secs(60);
        let file = std::fs::OpenOptions::new().write(true).open(&first.path).unwrap();
        file.set_modified(old).unwrap();
        assert_eq!(second.ahead(dir.path(), limit), 0, "a ticket untouched for 30 seconds is passed over");
        assert!(first.path.exists(), "and it is not removed");
        first.touch();
        assert_eq!(second.ahead(dir.path(), limit), 1, "its owner looks again and is ahead again");
    }

    #[test]
    fn a_slot_file_that_cannot_be_used_does_not_hide_the_free_slots_after_it() {
        let dir = tempfile::tempdir().unwrap();
        // Slot 0 is a link: the lock never follows a link, so it cannot be taken.
        std::fs::create_dir_all(slots_dir(dir.path())).unwrap();
        let elsewhere = dir.path().join("elsewhere");
    std::fs::write(&elsewhere, "x").unwrap();
    std::os::unix::fs::symlink(&elsewhere, slot_path(dir.path(), 0)).unwrap();
        match try_slots(dir.path(), 2) {
            SlotTry::Taken(index, _lock) => assert_eq!(index, 1, "slot 1 is taken"),
            other => panic!("slot 1 was free: {}", describe(&other)),
        }
        // With one slot and that one broken, nothing can be used, and that is said.
        match try_slots(dir.path(), 1) {
            SlotTry::Unusable(why) => assert!(why.contains("slot-0.lock"), "{why}"),
            other => panic!("the only slot is broken: {}", describe(&other)),
        }
    }

    fn describe(found: &SlotTry) -> &'static str {
        match found {
            SlotTry::Taken(..) => "taken",
            SlotTry::Full(_) => "full",
            SlotTry::Unusable(_) => "unusable",
        }
    }

    #[test]
    fn only_slots_that_are_held_are_named_and_a_free_slot_names_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let SlotTry::Taken(0, lock) = try_slots(dir.path(), 2) else { panic!("slot 0 is free") };
        write_who(&slot_path(dir.path(), 0), &who(7, 77));
        assert_eq!(held_by(dir.path(), 2).iter().flatten().map(|w| w.pid).collect::<Vec<_>>(), [7]);
        drop(lock);
        // The file still says pid 7, but nobody holds the slot.
        assert!(held_by(dir.path(), 2).is_empty(), "a slot that is free names nobody");
    }
}
