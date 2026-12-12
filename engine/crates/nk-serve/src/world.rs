//! One loop for one world.
//!
//! Nothing else stops a second `nk serve` on the same state file, and two loops would take the
//! same tasks. So the loop holds a lock beside its state file, `<state file>.lock`, for as long
//! as it lives: a lock the system drops the moment the process dies, however it dies (not a file
//! that says "taken" and can be left behind), and that a program the loop started does not keep.
//! A second loop is refused before it reads the state: it says who holds the lock and touches
//! nothing.
//!
//! The lock is on the file, not on its name. A person or a cleaning job can remove the lock file
//! while the loop runs, and a second loop would then lock a new file of the same name and believe
//! it is alone. So at every poll the loop asks whether the name still names the file it holds
//! (`HeldLock::names_the_held_file`); when it does not, the loop takes the lock at the path
//! again, and when it cannot (another loop has it) it stops at once, without touching the state
//! and without a word to Nanika, because the agent's state is now the other loop's.

use nk_core::{Fault, Outcome};
use nk_proc::HeldLock;
use std::path::{Path, PathBuf};

/// What a refusal starts with, so that a caller can tell it from any other failure of the loop
/// (see [`is_another_loop`]).
const ANOTHER_LOOP: &str = "another loop is already serving this world";

/// The lock file of the loop that serves `state_file`: the state file's real path with `.lock`
/// added. The real path is the file's with every link followed; for a file that is not there yet,
/// its folder's real path and its own name. So one state file has one lock, however it is spelled
/// (through a link, with `..`, relative or whole). A path that cannot be resolved at all (not even
/// its folder exists) is used as written.
pub fn lock_path(state_file: &Path) -> PathBuf {
    beside(state_file, ".lock")
}

/// The file that asks the loop serving `state_file` to drain: the state file's real path
/// with `.drain` added, spelled as [`lock_path`] spells the lock, so that the loop and the command
/// that asks it name one file however the state file is written.
pub fn drain_path(state_file: &Path) -> PathBuf {
    beside(state_file, ".drain")
}

/// The state file's real path with `ending` added.
fn beside(state_file: &Path, ending: &str) -> PathBuf {
    let real = std::fs::canonicalize(state_file).ok().or_else(|| {
        let folder = state_file.parent().filter(|folder| !folder.as_os_str().is_empty()).map_or_else(|| Path::new("."), |folder| folder);
        Some(std::fs::canonicalize(folder).ok()?.join(state_file.file_name()?))
    });
    let mut name = real.unwrap_or_else(|| state_file.to_path_buf()).into_os_string();
    name.push(ending);
    PathBuf::from(name)
}

/// What [`ask_drain`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainAsked {
    /// The loop that serves the state file was asked: it sees the request at its next turn. Its process
    /// id, when the lock file says.
    Asked(Option<u32>),
    /// No loop serves this state file; nothing was written.
    NoLoop,
}

/// Asks the loop that serves `state_file` to drain: to finish what is in motion, start nothing new,
/// and then exit. It writes the file [`drain_path`] and returns at once. A state file no loop serves is
/// [`DrainAsked::NoLoop`], and nothing is written (a file left for a loop that starts later would make
/// it drain, and the loop removes such a file as stale).
pub fn ask_drain(state_file: &Path) -> Outcome<DrainAsked> {
    let pid = match holder(state_file) {
        Holder::Held(pid) => pid,
        Holder::Free => return Ok(DrainAsked::NoLoop),
        Holder::Unknown => return Err(Fault::io(format!("cannot tell whether a loop serves {}", state_file.display()))),
    };
    let path = drain_path(state_file);
    std::fs::write(&path, format!("{}\n", nk_core::now_ms())).map_err(|e| Fault::io(format!("cannot write {}: {e}", path.display())))?;
    Ok(DrainAsked::Asked(pid))
}

/// Whether a loop holds the lock of a state file, as [`holder`] found out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// Nobody holds it: a loop started now would serve.
    Free,
    /// A loop holds it. Its process id, when the lock file says (what the holder wrote there).
    Held(Option<u32>),
    /// The lock could not be asked about (the folder cannot be read or written).
    Unknown,
}

/// Says whether a loop holds the lock beside `state_file`, without starting one. It looks at the
/// lock the way a loop would: it takes it for a moment and lets go again when it can.
pub fn holder(state_file: &Path) -> Holder {
    let path = lock_path(state_file);
    if !path.exists() {
        return Holder::Free;
    }
    match HeldLock::try_take(&path) {
        Ok(Some(_free)) => Holder::Free,
        Ok(None) => Holder::Held(HeldLock::holder(&path)),
        Err(_) => Holder::Unknown,
    }
}

/// The process id written in the lock file at `path`, as the holder wrote it.
#[cfg(test)]
pub(crate) fn holder_of_file(path: &Path) -> Option<u32> {
    HeldLock::holder(path)
}

/// Whether `fault` is the refusal of a loop that found another loop serving the same world
/// (when it started, or when it found at a poll that the other one had taken over).
pub fn is_another_loop(fault: &Fault) -> bool {
    fault.message.starts_with(ANOTHER_LOOP)
}

/// How many more times a loop tries for a lock that is taken, and how long it waits between tries.
const TRIES: u32 = 10;
const RETRY_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// The lock one loop holds for as long as it lives.
pub(crate) struct World {
    lock: HeldLock,
    path: PathBuf,
    /// The drain request file of this state file (see [`drain_path`]).
    drain: PathBuf,
    /// A drain request that was already there when this loop took the lock: it belongs to a loop that
    /// is gone, and was removed.
    pub(crate) stale_drain: bool,
}

impl Drop for World {
    /// The loop leaves: its drain request, which it has seen or never needed, goes with it.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.drain);
    }
}

fn refusal(path: &Path) -> Fault {
    let who = match HeldLock::holder(path) {
        Some(pid) => format!("process id {pid}"),
        None => "a process whose id the lock file does not give".to_string(),
    };
    Fault::invalid(format!("{ANOTHER_LOOP}: {who} holds {}. Nothing was touched.", path.display()))
}

impl World {
    /// Takes the lock beside `state_file`. Refused with the words of [`is_another_loop`] when
    /// another loop has it.
    ///
    /// A lock that is taken is tried again a few times over one second (every 100 ms) before the
    /// loop gives up, so that `nk serve check`, which holds the lock for an instant to ask about
    /// it, does not refuse a real start.
    pub(crate) fn take(state_file: &Path) -> Outcome<World> {
        let path = lock_path(state_file);
        for attempt in 0..=TRIES {
            match HeldLock::try_take(&path) {
                Ok(Some(lock)) => {
                    // Taken first, so this is the only loop that can say the request is stale.
                    let drain = drain_path(state_file);
                    let stale_drain = drain.exists() && std::fs::remove_file(&drain).is_ok();
                    return Ok(World { lock, path, drain, stale_drain });
                }
                Ok(None) if attempt < TRIES => std::thread::sleep(RETRY_EVERY),
                Ok(None) => return Err(refusal(&path)),
                Err(error) => return Err(Fault::io(format!("cannot take the lock {}: {error}", path.display()))),
            }
        }
        Err(refusal(&path))
    }

    /// Asked at every poll: is the lock file still the one this loop holds? When it is not (it
    /// was removed or replaced), the lock is taken again at the path; when that cannot be done
    /// because another loop has it, `Err`: the loop must stop at once.
    pub(crate) fn keep(&mut self) -> Outcome<()> {
        if self.lock.names_the_held_file() {
            return Ok(());
        }
        match HeldLock::try_take(&self.path) {
            Ok(Some(lock)) => {
                self.lock = lock;
                Ok(())
            }
            Ok(None) => Err(refusal(&self.path)),
            Err(error) => Err(Fault::io(format!("the lock file {} was removed and cannot be taken again: {error}", self.path.display()))),
        }
    }
}
