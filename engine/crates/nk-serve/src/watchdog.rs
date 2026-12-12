//! Test-only: a loop that does not stop when it is told to must not hold a test up for ever.
//!
//! Every test drives [`crate::serve`] on a scoped thread and joins it after setting the cancel
//! token, so a loop that never returns would make the test wait without end (and Rust cannot
//! kill a thread). While `serve` runs, a watchdog watches its cancel token: if the loop has not
//! returned [`GRACE`] after the token was set, it says so on standard error and ends the test
//! program, instead of letting it hang.

use nk_core::CancelToken;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long the loop gets to return after it was told to stop.
const GRACE: Duration = Duration::from_secs(20);

/// Held by `serve` for as long as it runs.
pub(crate) struct Watchdog {
    returned: Arc<AtomicBool>,
}

impl Watchdog {
    /// Starts watching `cancel`.
    pub(crate) fn start(cancel: &CancelToken) -> Self {
        let returned = Arc::new(AtomicBool::new(false));
        let (flag, token) = (Arc::clone(&returned), cancel.clone());
        std::thread::spawn(move || {
            while !token.is_cancelled() {
                if flag.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let told = Instant::now();
            while told.elapsed() < GRACE {
                if flag.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            eprintln!(
                "nk-serve test watchdog: serve() was told to stop {} seconds ago and has not returned. \
                 A test is waiting to join it; it is most likely inside a `nika` call or a state-file step that \
                 does not look at the cancel token. Ending the test program.",
                GRACE.as_secs()
            );
            std::process::exit(101);
        });
        Self { returned }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.returned.store(true, Ordering::SeqCst);
    }
}
