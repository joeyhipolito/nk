//! What the Mac says about itself: memory pressure, swap in use and free disk.
//!
//! Each is read through [`Signals`], so a test can stand in for the Mac. A reading that cannot
//! be had is `None`: the room counts it as normal and the status shows it as `unknown`. On a
//! system that is not macOS every reading is `None`.
//!
//! The real readings are taken on a thread of their own and given at most [`READ_LIMIT`] (2
//! seconds): a reading that takes longer (a hung network volume under the home folder, say) counts
//! as unknown, so that neither a cancel nor the wait limit is ever held up by it. Free disk is
//! read with `statvfs` (`nk_proc::free_bytes_on`); memory pressure and swap with `/usr/sbin/sysctl`.

use std::fmt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// One gibibyte, the unit the disk floor is counted in.
pub const GIB: u64 = 1024 * 1024 * 1024;

/// The longest a real reading is waited for. A reading that takes longer counts as unknown.
pub const READ_LIMIT: Duration = Duration::from_secs(2);

/// The most readings that may be stuck at once. When this many are, a new reading is not even
/// tried: it is unknown at once, so stuck readings cannot pile up.
const MOST_STUCK: usize = 4;

/// How hard the Mac says it is pressed for memory (`kern.memorystatus_vm_pressure_level`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pressure {
    /// Level 1: plenty of memory.
    Normal,
    /// Level 2: the system is compressing and swapping to keep up.
    Warning,
    /// Level 4: the system is about to start killing programs.
    Critical,
}

impl Pressure {
    /// The word the status and the waiting line use.
    pub fn word(self) -> &'static str {
        match self {
            Pressure::Normal => "normal",
            Pressure::Warning => "warning",
            Pressure::Critical => "critical",
        }
    }
}

/// The three readings the room takes. Each is `None` when it cannot be read.
pub trait Signals: Send + Sync + fmt::Debug {
    /// The Mac's memory pressure.
    fn memory_pressure(&self) -> Option<Pressure>;
    /// Swap in use, in bytes.
    fn swap_used_bytes(&self) -> Option<u64>;
    /// Free space on the home volume, in bytes.
    fn free_disk_bytes(&self) -> Option<u64>;
}

/// The real readings. Nothing is cached.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacSignals;

impl Signals for MacSignals {
    fn memory_pressure(&self) -> Option<Pressure> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        bounded(READ_LIMIT, || parse_pressure(&run("/usr/sbin/sysctl", &["-n", "kern.memorystatus_vm_pressure_level"])?))
    }

    fn swap_used_bytes(&self) -> Option<u64> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        bounded(READ_LIMIT, || parse_swap_used(&run("/usr/sbin/sysctl", &["-n", "vm.swapusage"])?))
    }

    fn free_disk_bytes(&self) -> Option<u64> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let home = std::env::var("HOME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "/".to_string());
        bounded(READ_LIMIT, move || nk_proc::free_bytes_on(&PathBuf::from(home)))
    }
}

/// A Mac that is always calm: normal memory pressure, no swap, 500 GB free. The stand-in a test of
/// the real `nk` program asks for with `NK_ROOM_SIGNALS=fixed`, so that no test of the program
/// reads the memory pressure of the machine it runs on. Not documented for people.
#[derive(Clone, Copy, Debug, Default)]
pub struct FixedSignals;

impl Signals for FixedSignals {
    fn memory_pressure(&self) -> Option<Pressure> {
        Some(Pressure::Normal)
    }
    fn swap_used_bytes(&self) -> Option<u64> {
        Some(0)
    }
    fn free_disk_bytes(&self) -> Option<u64> {
        Some(500 * GIB)
    }
}

/// Readings that have not come back yet.
static STUCK: AtomicUsize = AtomicUsize::new(0);

/// Takes `reading` on a thread of its own and waits at most `limit` for it. `None` when the
/// reading gives none, when it is late (the thread is left to finish by itself), or when too many
/// earlier readings are still stuck.
pub(crate) fn bounded<T: Send + 'static>(limit: Duration, reading: impl FnOnce() -> Option<T> + Send + 'static) -> Option<T> {
    if STUCK.load(Ordering::SeqCst) >= MOST_STUCK {
        return None;
    }
    let (send, receive) = mpsc::channel();
    STUCK.fetch_add(1, Ordering::SeqCst);
    let started = std::thread::Builder::new().name("room-reading".into()).spawn(move || {
        let found = reading();
        STUCK.fetch_sub(1, Ordering::SeqCst);
        // Nobody may be listening any more: that is the late reading's end.
        let _ = send.send(found);
    });
    if started.is_err() {
        STUCK.fetch_sub(1, Ordering::SeqCst);
        return None;
    }
    receive.recv_timeout(limit).ok().flatten()
}

/// Runs a program with no input and returns what it printed when it succeeded.
fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `1`, `2` or `4`, as `sysctl` prints the pressure level.
pub(crate) fn parse_pressure(text: &str) -> Option<Pressure> {
    match text.trim() {
        "1" => Some(Pressure::Normal),
        "2" => Some(Pressure::Warning),
        "4" => Some(Pressure::Critical),
        _ => None,
    }
}

/// The `used` figure of `total = 2048.00M  used = 1031.50M  free = 1016.50M  (encrypted)`, in bytes.
pub(crate) fn parse_swap_used(text: &str) -> Option<u64> {
    let after = text.split_once("used =")?.1;
    let figure = after.split_whitespace().next()?;
    let (digits, unit) = figure.split_at(figure.char_indices().last()?.0);
    let number: f64 = digits.parse().ok()?;
    let scale: f64 = match unit {
        "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    (number.is_finite() && number >= 0.0).then_some((number * scale) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn the_pressure_levels_the_mac_prints_are_read() {
        assert_eq!(parse_pressure("1\n"), Some(Pressure::Normal));
        assert_eq!(parse_pressure("2"), Some(Pressure::Warning));
        assert_eq!(parse_pressure("4\n"), Some(Pressure::Critical));
        assert_eq!(parse_pressure("3"), None, "a level nobody documents is unknown, not normal by guess");
        assert_eq!(parse_pressure(""), None);
        assert!(Pressure::Normal < Pressure::Warning && Pressure::Warning < Pressure::Critical);
    }

    #[test]
    fn swap_in_use_is_read_in_bytes() {
        let line = "total = 2048.00M  used = 1031.50M  free = 1016.50M  (encrypted)";
        assert_eq!(parse_swap_used(line), Some(1_081_606_144));
        assert_eq!(parse_swap_used("total = 1.00G  used = 0.00M  free = 1.00G"), Some(0));
        assert_eq!(parse_swap_used("nothing here"), None);
        assert_eq!(parse_swap_used("used = 12X"), None);
    }

    #[test]
    fn a_reading_that_takes_too_long_counts_as_unknown_and_does_not_hold_the_caller() {
        let began = Instant::now();
        let found = bounded(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_millis(4000));
            Some(1_u64)
        });
        assert_eq!(found, None, "a late reading is unknown");
        assert!(began.elapsed() < Duration::from_millis(2500), "the caller did not wait for it: {:?}", began.elapsed());
        assert_eq!(bounded(Duration::from_secs(5), || Some(7_u64)), Some(7), "a quick reading is given");
        assert_eq!(bounded(Duration::from_secs(5), || None::<u64>), None, "a reading that finds nothing is unknown");
    }

    #[test]
    fn the_fixed_stand_in_is_calm() {
        let calm = FixedSignals;
        assert_eq!((calm.memory_pressure(), calm.swap_used_bytes(), calm.free_disk_bytes()), (Some(Pressure::Normal), Some(0), Some(500 * GIB)));
    }
}
