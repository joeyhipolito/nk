//! What nk knows about the machine, kept in `~/.alluka/engine/remote/` so that every nk process on this Mac sees the same.
//!
//! Small files, each written whole and renamed into place so that a reader never sees half of one: when the machine was last
//! used, when remote checks are paused after a fault and why, the balance last read, which machine (by its endpoint) was
//! prepared and has had its setup run, which extra files it holds, and the counts per repository. The lock that lets one check
//! at a time use the machine is here too (`machine.lock`, an `nk_proc::HeldLock`: the system drops it the moment its holder
//! dies, so a killed nk never leaves the machine locked).

use nk_core::{CancelToken, Fault, Outcome};
use nk_proc::HeldLock;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How many files this process has written (for the names of their temporary files).
static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The lock that lets one check at a time use the machine.
pub const LOCK_FILE: &str = "machine.lock";

/// The lock that lets one call at a time reach the tool, with `checks_at_once` 2 or more. It is the last lock taken.
pub const CALL_LOCK_FILE: &str = "call.lock";

/// What a slot's copy on the machine is, as nk remembers it: the machine (its endpoint) and the workspace whose files were last put
/// there. Only a preference for which slot a check takes: nothing is trusted from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotCopy {
    /// The machine the copy is on.
    pub endpoint: String,
    /// The path of the workspace whose files were put in place last.
    pub workspace: String,
}

/// Whether a slot is in use, for `nk remote status` and for a stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotUse {
    /// Nobody holds it.
    Free,
    /// A check holds it; the process id that took it, when it can be read.
    InUse(Option<u32>),
}

/// The four counts kept for each repository (and a fifth for a fail on the machine that was not confirmed here, which only
/// happens when `confirm_fail_here` is false).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counts {
    /// Checks that passed on the machine.
    pub passed_there: u64,
    /// Checks that failed on the machine and failed here too.
    pub failed_there_and_here: u64,
    /// Checks that failed on the machine and passed here.
    pub failed_there_passed_here: u64,
    /// Checks that ran here because the machine could not be used.
    pub ran_here_after_fault: u64,
    /// Checks that failed on the machine and were not run here (`confirm_fail_here` false).
    pub failed_there_not_confirmed: u64,
    /// Checks that ran here because another check held the machine for the whole wait (the machine was fine, only busy).
    pub ran_here_busy: u64,
    /// Checks that failed on the machine before the work and were not run again here: the fail counts as it is.
    pub failed_there_before_work: u64,
}

/// Which count to add one to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    PassedThere,
    FailedThereAndHere,
    FailedTherePassedHere,
    RanHereAfterFault,
    FailedThereNotConfirmed,
    RanHereBusy,
    FailedThereBeforeWork,
}

#[derive(Serialize, Deserialize)]
struct CountsFile {
    repo: String,
    #[serde(flatten)]
    counts: Counts,
}

/// The folder where nk keeps what it knows about the machine.
#[derive(Clone, Debug)]
pub struct State {
    dir: PathBuf,
}

impl State {
    /// State kept in `dir` (made when something is first written).
    pub fn new(dir: impl Into<PathBuf>) -> State {
        State { dir: dir.into() }
    }

    /// The folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(name)).ok()
    }

    /// Writes `text` as the whole of `name`: to a file of its own first, then renamed into place.
    fn write(&self, name: &str, text: &str) -> Outcome<()> {
        std::fs::create_dir_all(&self.dir).map_err(|e| Fault::io(format!("cannot make {}: {e}", self.dir.display())))?;
        // A name of its own for each write (the process and a counter): two threads of one nk, or two nk, never share a temporary file.
        let tmp = self.dir.join(format!("{name}.{}.{}.tmp", std::process::id(), WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::write(&tmp, text).map_err(|e| Fault::io(format!("cannot write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, self.dir.join(name)).map_err(|e| Fault::io(format!("cannot write {}/{name}: {e}", self.dir.display())))
    }

    fn remove(&self, name: &str) {
        let _ = std::fs::remove_file(self.dir.join(name));
    }

    /// When the machine was last used (a check, a send, `nk remote check`), in milliseconds.
    pub fn last_use_ms(&self) -> Option<u64> {
        self.read("last-use")?.trim().parse().ok()
    }

    /// Writes down that the machine was used at `now_ms`.
    pub fn touch_use(&self, now_ms: u64) {
        let _ = self.write("last-use", &now_ms.to_string());
    }

    /// Forgets the time of the last use (the machine was stopped).
    pub fn clear_use(&self) {
        self.remove("last-use");
    }

    /// Remote checks are paused until this time (milliseconds), and why, after a fault.
    pub fn paused(&self, now_ms: u64) -> Option<(u64, String)> {
        let text = self.read("paused")?;
        let (until, why) = text.split_once('\n')?;
        let until: u64 = until.trim().parse().ok()?;
        (until > now_ms).then(|| (until, why.trim().to_string()))
    }

    /// Pauses remote checks until `until_ms`, for `why`.
    pub fn pause(&self, until_ms: u64, why: &str) {
        let _ = self.write("paused", &format!("{until_ms}\n{}", why.lines().next().unwrap_or("")));
    }

    /// The balance read less than `max_age` before `now_ms`, in compute units.
    pub fn balance(&self, now_ms: u64, max_age: Duration) -> Option<f64> {
        let text = self.read("balance")?;
        let (at, units) = text.trim().split_once(' ')?;
        let at: u64 = at.parse().ok()?;
        (now_ms.saturating_sub(at) < u64::try_from(max_age.as_millis()).unwrap_or(u64::MAX)).then(|| units.parse().ok()).flatten()
    }

    /// Writes down the balance read at `now_ms`.
    pub fn set_balance(&self, now_ms: u64, units: f64) {
        let _ = self.write("balance", &format!("{now_ms} {units}"));
    }

    /// The endpoint of the machine that was last prepared, and the hash of the runner put on it.
    pub fn prepared(&self) -> Option<(String, String)> {
        let text = self.read("prepared")?;
        let (endpoint, hash) = text.trim().split_once(' ')?;
        Some((endpoint.to_string(), hash.to_string()))
    }

    /// Writes down that the machine at `endpoint` has its folder and the runner with this hash.
    pub fn set_prepared(&self, endpoint: &str, hash: &str) -> Outcome<()> {
        self.write("prepared", &format!("{endpoint} {hash}"))
    }

    /// The same, for the runner the slotted way uses (`R/nk-runner-<hash>.py`): a record of its own, so that an older nk that
    /// writes `prepared` on each of its visits neither makes a slotted check prepare again nor is made to by one.
    pub fn prepared_slotted(&self) -> Option<(String, String)> {
        let text = self.read("prepared-slotted")?;
        let (endpoint, hash) = text.trim().split_once(' ')?;
        Some((endpoint.to_string(), hash.to_string()))
    }

    /// Writes down that the machine at `endpoint` has its folder and the runner of this hash under its own name.
    pub fn set_prepared_slotted(&self, endpoint: &str, hash: &str) -> Outcome<()> {
        self.write("prepared-slotted", &format!("{endpoint} {hash}"))
    }

    /// The setup record of repository `key`: the endpoint it ran on and the hash of its text.
    pub fn setup_done(&self, key: &str) -> Option<(String, String)> {
        let text = self.read(&format!("setup-{key}"))?;
        let (endpoint, hash) = text.trim().split_once(' ')?;
        Some((endpoint.to_string(), hash.to_string()))
    }

    /// Writes down that the setup with this hash ran on the machine at `endpoint`.
    pub fn set_setup(&self, key: &str, endpoint: &str, hash: &str) -> Outcome<()> {
        self.write(&format!("setup-{key}"), &format!("{endpoint} {hash}"))
    }

    /// What was last sent of the extra file with this name (a hash of its path): the endpoint, its size and its time.
    pub fn extra_sent(&self, name: &str) -> Option<(String, u64, u64)> {
        let text = self.read(&format!("extra-{name}"))?;
        let mut parts = text.split_whitespace();
        Some((parts.next()?.to_string(), parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
    }

    /// Writes down that the extra file was sent to the machine at `endpoint`, as big as `size` and as old as `mtime_ms`.
    pub fn set_extra(&self, name: &str, endpoint: &str, size: u64, mtime_ms: u64) -> Outcome<()> {
        self.write(&format!("extra-{name}"), &format!("{endpoint} {size} {mtime_ms}"))
    }

    /// Removes the cell files (`cell-*.py`) of calls that never got to remove their own (nk was killed), when they are over an hour old.
    pub fn sweep_old_cells(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(3600));
            if name.starts_with("cell-") && name.ends_with(".py") && old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Forgets everything known of the machine: what was prepared, every setup that ran and every extra file that was sent. Done
    /// when it is stopped, and after a fault that came once the machine was found (a machine that was reset keeps its name and its
    /// endpoint), so that the next visit has all of it done again.
    pub fn forget_everything(&self) {
        self.remove("prepared");
        self.remove("prepared-slotted");
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Which slot holds a copy of which workspace goes with the machine too (the slots' lock files are not records).
            if name.starts_with("setup-") || name.starts_with("extra-") || (name.starts_with("slot-") && name.ends_with(".json")) {
                self.remove(&name);
            }
        }
    }

    /// The counts of every repository that has any, by repository path.
    pub fn all_counts(&self) -> Vec<(String, Counts)> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return found };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("counts-") && name.ends_with(".json")) {
                continue;
            }
            if let Some(file) = std::fs::read_to_string(entry.path()).ok().and_then(|text| serde_json::from_str::<CountsFile>(&text).ok()) {
                found.push((file.repo, file.counts));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    /// The counts of one repository (by its key).
    pub fn counts(&self, key: &str) -> Counts {
        self.read(&format!("counts-{key}.json")).and_then(|text| serde_json::from_str::<CountsFile>(&text).ok()).map(|file| file.counts).unwrap_or_default()
    }

    /// Adds one to a count of the repository `repo` (kept under `key`). Two nk processes adding at once do not lose a count: the
    /// read and the write happen under a lock of their own. A count that cannot be written is dropped; it never fails a check.
    pub fn add_count(&self, key: &str, repo: &Path, which: Count) {
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let Ok(Ok(_lock)) = HeldLock::take_waiting(&self.dir.join("counts.lock"), Duration::from_secs(5)) else { return };
        let mut counts = self.counts(key);
        match which {
            Count::PassedThere => counts.passed_there += 1,
            Count::FailedThereAndHere => counts.failed_there_and_here += 1,
            Count::FailedTherePassedHere => counts.failed_there_passed_here += 1,
            Count::RanHereAfterFault => counts.ran_here_after_fault += 1,
            Count::FailedThereNotConfirmed => counts.failed_there_not_confirmed += 1,
            Count::RanHereBusy => counts.ran_here_busy += 1,
            Count::FailedThereBeforeWork => counts.failed_there_before_work += 1,
        }
        if let Ok(text) = serde_json::to_string(&CountsFile { repo: repo.display().to_string(), counts }) {
            let _ = self.write(&format!("counts-{key}.json"), &text);
        }
    }

    // ------------------------------------------------------------------------------------------- slots

    /// The path of slot `n`'s lock (`slot-<n>.lock`).
    pub fn slot_lock_path(&self, n: u32) -> PathBuf {
        self.dir.join(format!("slot-{n}.lock"))
    }

    /// Whether slot `n`'s lock file is there. A stop looks at the slots that exist, so that it does not make any with `checks_at_once` 1.
    pub fn slot_file_exists(&self, n: u32) -> bool {
        self.slot_lock_path(n).exists()
    }

    /// Takes slot `n` without waiting; `Ok(None)` when a check holds it. Made the way the machine's lock is.
    pub fn try_slot(&self, n: u32) -> Outcome<Option<HeldLock>> {
        std::fs::create_dir_all(&self.dir).map_err(|e| Fault::io(format!("cannot make {}: {e}", self.dir.display())))?;
        HeldLock::try_take(&self.slot_lock_path(n)).map_err(|e| Fault::io(format!("cannot take slot {n} ({}): {e}", self.slot_lock_path(n).display())))
    }

    /// Whether slot `n` is in use right now (it is taken for an instant to find out, and given back).
    pub fn slot_use(&self, n: u32) -> SlotUse {
        match self.try_slot(n) {
            Ok(Some(_free)) => SlotUse::Free,
            Ok(None) | Err(_) => SlotUse::InUse(HeldLock::holder(&self.slot_lock_path(n))),
        }
    }

    fn slot_record_name(n: u32, key: &str) -> String {
        format!("slot-{n}-{key}.json")
    }

    /// What slot `n` holds of repository `key`, as it was last written down.
    pub fn slot_copy(&self, n: u32, key: &str) -> Option<SlotCopy> {
        serde_json::from_str(&self.read(&Self::slot_record_name(n, key))?).ok()
    }

    /// Writes down that slot `n` holds a copy of repository `key` on the machine at `endpoint`, whose files came from `workspace`. Done
    /// while the slot's lock is held.
    pub fn set_slot_copy(&self, n: u32, key: &str, endpoint: &str, workspace: &str) -> Outcome<()> {
        let record = SlotCopy { endpoint: endpoint.to_string(), workspace: workspace.to_string() };
        let text = serde_json::to_string(&record).map_err(|e| Fault::internal(format!("cannot write down a slot's copy: {e}")))?;
        self.write(&Self::slot_record_name(n, key), &text)
    }

    /// Every copy slot `n` holds, by the key of its repository.
    pub fn slot_copies(&self, n: u32) -> Vec<(String, SlotCopy)> {
        let prefix = format!("slot-{n}-");
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return found };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(key) = name.strip_prefix(&prefix).and_then(|rest| rest.strip_suffix(".json")) else { continue };
            if let Some(copy) = std::fs::read_to_string(entry.path()).ok().and_then(|text| serde_json::from_str::<SlotCopy>(&text).ok()) {
                found.push((key.to_string(), copy));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    /// The path of the lock that lets one call at a time reach the tool.
    pub fn call_lock_path(&self) -> PathBuf {
        self.dir.join(CALL_LOCK_FILE)
    }

    /// The path of the machine's lock.
    pub fn lock_path(&self) -> PathBuf {
        self.dir.join(LOCK_FILE)
    }

    /// Takes the machine's lock without waiting. `Ok(None)` when a check holds it.
    pub fn try_lock(&self) -> Outcome<Option<HeldLock>> {
        std::fs::create_dir_all(&self.dir).map_err(|e| Fault::io(format!("cannot make {}: {e}", self.dir.display())))?;
        HeldLock::try_take(&self.lock_path()).map_err(|e| Fault::io(format!("cannot take the machine's lock {}: {e}", self.lock_path().display())))
    }

    /// Takes the machine's lock, waiting at most `wait` for another holder and looking at `cancel` while it waits. `Ok(None)` when
    /// the wait ran out; a cancel is the fault `FaultKind::Cancelled`.
    pub fn lock(&self, wait: Duration, cancel: &CancelToken) -> Outcome<Option<HeldLock>> {
        let began = Instant::now();
        loop {
            if let Some(held) = self.try_lock()? {
                return Ok(Some(held));
            }
            if cancel.is_cancelled() {
                return Err(Fault::new(nk_core::FaultKind::Cancelled, "cancelled while waiting for the machine"));
            }
            if began.elapsed() >= wait {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_the_balance_and_the_use_are_kept_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::new(dir.path().join("remote"));
        assert_eq!((state.last_use_ms(), state.paused(0)), (None, None));
        state.touch_use(1_000);
        assert_eq!(state.last_use_ms(), Some(1_000));
        state.pause(5_000, "the tool is not signed in\nmore");
        assert_eq!(state.paused(4_999), Some((5_000, "the tool is not signed in".into())));
        assert_eq!(state.paused(5_000), None, "a pause that has run out is not one");
        state.set_balance(10_000, 91.5);
        assert_eq!(state.balance(10_000 + 599_000, Duration::from_secs(600)), Some(91.5));
        assert_eq!(state.balance(10_000 + 600_000, Duration::from_secs(600)), None, "a balance read ten minutes ago is read again");
        state.clear_use();
        assert_eq!(state.last_use_ms(), None);
    }

    #[test]
    fn the_counts_of_a_repository_add_up_and_are_listed_with_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::new(dir.path());
        assert_eq!(state.counts("a-1"), Counts::default());
        state.add_count("a-1", Path::new("/r/a"), Count::PassedThere);
        state.add_count("a-1", Path::new("/r/a"), Count::PassedThere);
        state.add_count("a-1", Path::new("/r/a"), Count::FailedTherePassedHere);
        state.add_count("b-2", Path::new("/r/b"), Count::RanHereAfterFault);
        assert_eq!(state.counts("a-1"), Counts { passed_there: 2, failed_there_passed_here: 1, ..Counts::default() });
        let all = state.all_counts();
        assert_eq!(all.iter().map(|(repo, _)| repo.as_str()).collect::<Vec<_>>(), ["/r/a", "/r/b"]);
        assert_eq!(all[1].1.ran_here_after_fault, 1);
    }

    #[test]
    fn cell_files_over_an_hour_old_are_swept_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::new(dir.path());
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
        for (name, old) in [("cell-a.py", true), ("cell-b.py", false), ("balance", true)] {
            std::fs::write(dir.path().join(name), "x").unwrap();
            if old {
                std::fs::File::options().write(true).open(dir.path().join(name)).unwrap().set_modified(long_ago).unwrap();
            }
        }
        state.sweep_old_cells();
        assert!(!dir.path().join("cell-a.py").exists() && dir.path().join("cell-b.py").exists() && dir.path().join("balance").exists());
    }

    #[test]
    fn the_lock_lets_one_holder_in_and_a_waiter_gives_up_at_its_limit_or_its_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::new(dir.path());
        let held = state.lock(Duration::from_secs(1), &CancelToken::new()).unwrap();
        assert!(held.is_some());
        let began = Instant::now();
        assert!(state.lock(Duration::from_millis(300), &CancelToken::new()).unwrap().is_none(), "the wait ran out");
        assert!(began.elapsed() >= Duration::from_millis(300));
        let token = CancelToken::new();
        token.cancel();
        assert_eq!(state.lock(Duration::from_secs(30), &token).err().map(|f| f.kind), Some(nk_core::FaultKind::Cancelled));
        drop(held);
        assert!(state.try_lock().unwrap().is_some(), "given back when its holder lets go");
    }
}
