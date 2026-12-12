//! A held slot, and the thread that keeps it held.
//!
//! The lock is on a file, not on its name (see `nk_proc::HeldLock`). If somebody deletes the
//! slot's file while a job holds it, the next taker makes a new file under the same name and locks
//! that, and two heavy jobs run on one slot. So the holder looks, about once a second, whether its
//! file is still the one the name leads to. When it is not, it takes the lock on the new file
//! again and says so, loudly, on the room's notice (stderr unless a caller chose another).

use crate::Notice;
use crate::files::{self, Who};
use nk_proc::HeldLock;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A slot's lock, and the thread that watches its file. Dropping it stops the thread and gives the
/// slot back.
#[derive(Debug)]
pub(crate) struct SlotGuard {
    /// The lock; the watcher swaps it for the lock on the new file when the file was replaced.
    lock: Arc<Mutex<Option<HeldLock>>>,
    stop: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

impl SlotGuard {
    /// Holds `lock`, the lock on the slot's file `path`, for `who`, and looks at the file every `every`.
    pub fn start(lock: HeldLock, path: PathBuf, who: Who, every: Duration, notice: Notice) -> SlotGuard {
        let lock = Arc::new(Mutex::new(Some(lock)));
        let stop = Arc::new(AtomicBool::new(false));
        let (watched, stopped) = (lock.clone(), stop.clone());
        let watcher = std::thread::Builder::new().name("room-slot-watch".into()).spawn(move || watch(&watched, &stopped, &path, &who, every, &notice)).ok();
        SlotGuard { lock, stop, watcher }
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        // The lock itself is dropped after this, which gives the slot back.
        if let Ok(mut lock) = self.lock.lock() {
            lock.take();
        }
    }
}

/// Sleeps `total` in short slices and returns early, with `true`, when `stop` is set.
fn sleep_or_stop(total: Duration, stop: &AtomicBool) -> bool {
    let end = Instant::now() + total;
    loop {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        let now = Instant::now();
        if now >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10).min(end - now));
    }
}

fn watch(lock: &Mutex<Option<HeldLock>>, stop: &AtomicBool, path: &std::path::Path, who: &Who, every: Duration, notice: &Notice) {
    let folder = path.parent().and_then(std::path::Path::parent).map(|p| p.display().to_string()).unwrap_or_default();
    let rule = format!("Do not delete the files in {folder}: they are the locks.");
    // What was last said, so that each trouble is said once.
    let mut said_shared = false;
    loop {
        if sleep_or_stop(every, stop) {
            return;
        }
        let Ok(mut held) = lock.lock() else { return };
        let Some(current) = held.as_ref() else { return };
        if current.names_the_held_file() {
            said_shared = false;
            continue;
        }
        // The file was removed or replaced while this job holds it: lock the file the name leads to now.
        match HeldLock::try_take(path) {
            Ok(Some(new)) => {
                files::write_who(path, who);
                *held = Some(new);
                said_shared = false;
                notice(&format!(
                    "nk: the room's slot file {} was removed or replaced while {} held it: the lock is taken again on the new file. {rule}",
                    path.display(),
                    who.shown()
                ));
            }
            Ok(None) => {
                if !said_shared {
                    said_shared = true;
                    notice(&format!(
                        "nk: the room's slot file {} was removed or replaced while {} held it, and another job already holds the new file: two heavy jobs run on one slot until one ends. {rule}",
                        path.display(),
                        who.shown()
                    ));
                }
            }
            Err(e) => {
                if !said_shared {
                    said_shared = true;
                    notice(&format!("nk: the room's slot file {} was removed or replaced while {} held it, and cannot be locked again: {e}. {rule}", path.display(), who.shown()));
                }
            }
        }
    }
}
