//! The room. Every test has a room folder of its own and stands in for the Mac's
//! signals; none reads the real `~/.alluka` or the real memory pressure. The ones that need a
//! real process start the test program itself again as a child (see `a_child_that_holds_a_slot`).
//!
//! The room of these tests has a wait limit of 5 seconds (`room_in`), so that a rule that is broken
//! (an order, a dead ticket, a pressure that never lets go) fails in seconds instead of waiting for
//! the hour of the default. A test waits for a state to be reached (`wait_until`) and not for a
//! time to pass, except where it must show that something does NOT happen, and then for a tenth of
//! a second or so.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use nk_core::{CancelToken, Fault, FaultKind, now_ms};
use nk_proc::HeldLock;
use nk_room::{GIB, Held, How, Pressure, Room, RoomEnv, Signals};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// A Mac that says what the test tells it to.
#[derive(Debug)]
struct Stand {
    pressure: Mutex<Option<Pressure>>,
    disk: Mutex<Option<u64>>,
    /// How many times the pressure was asked for.
    pressure_reads: AtomicUsize,
}

impl Stand {
    fn calm() -> Arc<Stand> {
        Arc::new(Stand { pressure: Mutex::new(Some(Pressure::Normal)), disk: Mutex::new(Some(500 * GIB)), pressure_reads: AtomicUsize::new(0) })
    }
    fn set_pressure(&self, pressure: Pressure) {
        *self.pressure.lock().unwrap() = Some(pressure);
    }
    fn set_disk(&self, bytes: u64) {
        *self.disk.lock().unwrap() = Some(bytes);
    }
}

impl Signals for Stand {
    fn memory_pressure(&self) -> Option<Pressure> {
        self.pressure_reads.fetch_add(1, Ordering::SeqCst);
        *self.pressure.lock().unwrap()
    }
    fn swap_used_bytes(&self) -> Option<u64> {
        Some(3 * 1024 * 1024 * 1024)
    }
    fn free_disk_bytes(&self) -> Option<u64> {
        *self.disk.lock().unwrap()
    }
}

/// A room in `dir` with `slots` slots and a wait limit of 5 seconds, the stand-in Mac, and a quick
/// poll so that tests are short.
fn room_in(dir: &Path, slots: u32, stand: &Arc<Stand>) -> Room {
    std::fs::write(dir.join("room.json"), format!("{{\"heavy_slots\": {slots}, \"wait_secs\": 5}}")).unwrap();
    Room::at(dir).with_signals(stand.clone()).with_poll(Duration::from_millis(10))
}

fn never() -> CancelToken {
    CancelToken::new()
}

/// Waits (up to 10 seconds) until `state` is true, and fails with `what` when it never is.
fn wait_until(what: &str, mut state: impl FnMut() -> bool) {
    let began = Instant::now();
    while !state() {
        assert!(began.elapsed() < Duration::from_secs(10), "never reached: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A waiter on a thread of its own: its waiting lines, and the cancel that ends it.
struct Waiter {
    handle: thread::JoinHandle<Result<Held, Fault>>,
    lines: Arc<Mutex<Vec<String>>>,
    cancel: CancelToken,
}

impl Waiter {
    fn start(room: &Room, name: &'static str) -> Waiter {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cancel = CancelToken::new();
        let (room, sink, token) = (room.clone(), lines.clone(), cancel.clone());
        let handle = thread::spawn(move || room.acquire_in(name, Path::new("/"), &token, &mut |w| sink.lock().unwrap().push(w.to_string())));
        Waiter { handle, lines, cancel }
    }
    fn said(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
    fn done(&self) -> bool {
        self.handle.is_finished()
    }
    /// Ends the wait and returns how it ended.
    fn stop(self) -> Result<Held, Fault> {
        self.cancel.cancel();
        self.handle.join().unwrap()
    }
    fn join(self) -> Held {
        self.handle.join().unwrap().unwrap()
    }
}

/// Starts waiters one by one, each only when the one before is in the line (its ticket is there).
fn queue(room: &Room, names: &[&'static str]) -> Vec<Waiter> {
    let mut waiters = Vec::new();
    for (i, name) in names.iter().enumerate() {
        waiters.push(Waiter::start(room, name));
        wait_until(&format!("{name} is in the line"), || room.status().unwrap().waiters.len() == i + 1);
    }
    waiters
}

#[test]
fn one_slot_and_three_waiters_run_strictly_one_after_another_in_the_order_they_came() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    let holder = room.acquire("holder", &never()).unwrap();
    assert!(holder.holds_a_slot());
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut threads = Vec::new();
    for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
        let (mine, log) = (room.clone(), log.clone());
        threads.push(thread::spawn(move || {
            let held = mine.acquire(name, &never()).unwrap();
            log.lock().unwrap().push(format!("in {name}"));
            thread::sleep(Duration::from_millis(30));
            log.lock().unwrap().push(format!("out {name}"));
            drop(held);
        }));
        // The next one starts only when this one's ticket is there: the order they came is known, not hoped for.
        wait_until(&format!("{name}'s ticket"), || room.status().unwrap().waiters.len() == i + 1);
    }
    let names: Vec<String> = room.status().unwrap().waiters.iter().map(|w| w.name.clone()).collect();
    assert_eq!(names, ["a", "b", "c"], "the line is in the order they came");
    thread::sleep(Duration::from_millis(100));
    assert!(log.lock().unwrap().is_empty(), "nobody runs while the one slot is held: {:?}", log.lock().unwrap());
    drop(holder);
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(*log.lock().unwrap(), ["in a", "out a", "in b", "out b", "in c", "out c"]);
}

#[test]
fn two_slots_run_two_at_once_and_never_three() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 2, &Stand::calm());
    let (active, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let threads: Vec<_> = (0..6)
        .map(|i| {
            let (room, active, most) = (room.clone(), active.clone(), most.clone());
            thread::spawn(move || {
                let held = room.acquire(&format!("job-{i}"), &never()).unwrap();
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(80));
                active.fetch_sub(1, Ordering::SeqCst);
                drop(held);
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(most.load(Ordering::SeqCst), 2, "two ran at once, never three");
}

/// A child process (this test program, started again) that takes a slot, says `held`, and
/// holds it until it is killed. It is killed when this is dropped.
struct HoldingChild(Child);

impl Drop for HoldingChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const CHILD_VAR: &str = "NK_ROOM_TEST_CHILD_DIR";
const CHILD_TEST: &str = "a_holder_killed_with_sigkill_frees_its_slot_and_the_next_waiter_gets_it_within_two_seconds";

fn a_child_that_holds_a_slot(dir: &Path) -> HoldingChild {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CHILD_TEST, "--nocapture", "--test-threads=1"])
        .env(CHILD_VAR, dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let guard = HoldingChild(child);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            // The harness's own "test ... " prefix is on the same line.
            if line.trim().ends_with("held") {
                let _ = tx.send(());
                return;
            }
        }
    });
    rx.recv_timeout(Duration::from_secs(20)).expect("the child took its slot");
    guard
}

#[test]
fn a_holder_killed_with_sigkill_frees_its_slot_and_the_next_waiter_gets_it_within_two_seconds() {
    // Child mode: take the slot of the room the parent made and hold it until killed.
    if let Ok(dir) = std::env::var(CHILD_VAR) {
        let room = Room::at(dir).with_signals(Stand::calm());
        let _held = room.acquire("child", &never()).unwrap();
        println!("held");
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    let mut child = a_child_that_holds_a_slot(dir.path());

    let done = Arc::new(AtomicBool::new(false));
    let (waiter_room, flag) = (room.clone(), done.clone());
    let waiter = thread::spawn(move || {
        let held = waiter_room.acquire("next", &never()).unwrap();
        flag.store(true, Ordering::SeqCst);
        held
    });
    wait_until("the waiter is in the line", || room.status().unwrap().waiters.len() == 1);
    thread::sleep(Duration::from_millis(100));
    assert!(!done.load(Ordering::SeqCst), "the child's slot is held, so the waiter waits");
    let status = room.status().unwrap();
    assert!(!status.slots[0].free, "the status shows the child's slot as held");
    assert_eq!(status.slots[0].name.as_deref(), Some("child"));

    // SIGKILL: `Child::kill` on Unix. Nothing of the child gets to run.
    child.0.kill().unwrap();
    let killed = Instant::now();
    while !done.load(Ordering::SeqCst) && killed.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(done.load(Ordering::SeqCst) && killed.elapsed() < Duration::from_secs(2), "the next waiter got the slot in {:?}", killed.elapsed());
    let held = waiter.join().unwrap();
    assert_eq!(held.how(), &How::Granted);
}

#[test]
fn a_ticket_of_a_dead_process_is_cleared_and_does_not_block() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    // A ticket older than any real one, that nobody holds the lock on: its process is gone.
    let tickets = dir.path().join("tickets");
    std::fs::create_dir_all(&tickets).unwrap();
    let stale = tickets.join("0000000000001-0000099999-000000.ticket");
    std::fs::write(&stale, "{\"pid\":99999,\"name\":\"gone\",\"folder\":\"/x\",\"at_ms\":1}\n").unwrap();
    let began = Instant::now();
    let held = room.acquire("fresh", &never()).unwrap();
    assert!(began.elapsed() < Duration::from_secs(3), "a dead ticket does not make anybody wait");
    assert!(held.holds_a_slot());
    assert!(!stale.exists(), "whoever saw the dead ticket cleared it");
}

/// A ticket that is held by a live lock (as a stopped waiter's is) in `dir`, older than any real one.
fn ghost_ticket(dir: &Path) -> (HeldLock, std::path::PathBuf) {
    let tickets = dir.join("tickets");
    std::fs::create_dir_all(&tickets).unwrap();
    let path = tickets.join("0000000000001-0000000001-000000.ticket");
    let lock = HeldLock::try_take(&path).unwrap().expect("the ghost's lock is free");
    (lock, path)
}

fn set_touched(path: &Path, at: SystemTime) {
    std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(at).unwrap();
}

#[test]
fn a_waiter_that_is_stopped_does_not_block_the_line_for_ever_it_is_passed_over_after_30_seconds_and_not_removed() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    let (_ghost_lock, ghost) = ghost_ticket(dir.path());
    // Its owner touched it just now (it is waiting, not stopped): it is ahead, and the next waiter waits.
    let next = Waiter::start(&room, "next");
    wait_until("the waiter has looked at the line", || !next.said().is_empty());
    thread::sleep(Duration::from_millis(100));
    assert!(!next.done(), "a ticket that was touched just now is ahead");
    assert!(next.said()[0].contains("1 ahead of this"), "{:?}", next.said());
    // Its owner is stopped: nobody has touched it for a minute. The waiter goes past it.
    set_touched(&ghost, SystemTime::now() - Duration::from_secs(60));
    let began = Instant::now();
    wait_until("the waiter got the slot", || next.done());
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(next.join().holds_a_slot());
    assert!(ghost.exists(), "the stopped waiter's ticket is passed over, not removed: its owner may come back");
}

#[test]
fn a_waiter_touches_its_ticket_at_every_look() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    let holder = room.acquire("holder", &never()).unwrap();
    let waiter = Waiter::start(&room, "waiting");
    wait_until("the waiter is in the line", || room.status().unwrap().waiters.len() == 1);
    let ticket = std::fs::read_dir(dir.path().join("tickets")).unwrap().next().unwrap().unwrap().path();
    // Make it look old; a waiter that looks every 10 ms touches it again at once.
    set_touched(&ticket, SystemTime::now() - Duration::from_secs(600));
    wait_until("the ticket is touched again", || {
        std::fs::metadata(&ticket).and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age < Duration::from_secs(5))
    });
    drop(holder);
    assert!(waiter.join().holds_a_slot());
}

#[test]
fn pressure_at_warning_or_critical_holds_a_free_slot_back_and_says_why_and_normal_lets_it_go() {
    for (pressure, word) in [(Pressure::Warning, "warning"), (Pressure::Critical, "critical")] {
        let dir = tempfile::tempdir().unwrap();
        let stand = Stand::calm();
        let room = room_in(dir.path(), 1, &stand).with_signal_every(Duration::from_millis(20));
        stand.set_pressure(pressure);
        let waiter = Waiter::start(&room, "pressed");
        wait_until("the waiting line is said", || !waiter.said().is_empty());
        thread::sleep(Duration::from_millis(100));
        assert!(!waiter.done(), "a free slot is not taken at {word}");
        let said = waiter.said().join("\n");
        assert!(said.contains(&format!("waiting for room on this Mac: memory pressure is {word}")), "the waiting line says why: {said}");
        stand.set_pressure(Pressure::Normal);
        assert!(waiter.join().holds_a_slot(), "at normal it takes the slot");
    }
}

#[test]
fn free_disk_under_the_floor_holds_a_free_slot_back_and_says_why_and_enough_disk_lets_it_go() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    let room = room_in(dir.path(), 1, &stand).with_signal_every(Duration::from_millis(20));
    stand.set_disk(10 * GIB); // under the default floor of 40 GB
    let waiter = Waiter::start(&room, "tight");
    wait_until("the waiting line is said", || !waiter.said().is_empty());
    thread::sleep(Duration::from_millis(100));
    assert!(!waiter.done(), "a free slot is not taken under the disk floor");
    let said = waiter.said().join("\n");
    assert!(said.contains("free disk is 10 GB, under the 40 GB floor"), "{said}");
    stand.set_disk(100 * GIB);
    assert!(waiter.join().holds_a_slot());
}

#[test]
fn a_signal_that_cannot_be_read_counts_as_normal() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    *stand.pressure.lock().unwrap() = None;
    *stand.disk.lock().unwrap() = None;
    let room = room_in(dir.path(), 1, &stand);
    assert!(room.acquire("blind", &never()).unwrap().holds_a_slot());
    let status = room.status().unwrap();
    assert_eq!(status.memory_pressure, "unknown");
    assert_eq!(status.free_disk_gb, None);
}

#[test]
fn a_waiter_that_is_held_back_reads_the_mac_at_most_once_every_signal_interval() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_pressure(Pressure::Warning);
    // It looks every 10 ms, and may read the Mac only every 300 ms.
    let room = room_in(dir.path(), 1, &stand).with_signal_every(Duration::from_millis(300));
    let began = Instant::now();
    let waiter = Waiter::start(&room, "pressed");
    wait_until("it has been held back for a second", || began.elapsed() > Duration::from_millis(1100));
    let reads = stand.pressure_reads.load(Ordering::SeqCst);
    let elapsed = began.elapsed();
    drop(waiter.stop());
    let most = usize::try_from(elapsed.as_millis() / 300).unwrap() + 1;
    assert!(reads >= 2 && reads <= most, "{reads} reads in {elapsed:?}: at most {most} are allowed, and it did read again");
}

#[test]
fn the_wait_limit_runs_the_command_anyway_and_says_who_held_the_room() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    std::fs::write(dir.path().join("room.json"), r#"{"heavy_slots": 1, "wait_secs": 1}"#).unwrap();
    let holder = room.acquire("the-release-pipeline", &never()).unwrap();
    let began = Instant::now();
    let held = room.acquire("late", &never()).unwrap();
    let waited = began.elapsed();
    assert!(waited >= Duration::from_secs(1) && waited < Duration::from_secs(4), "it waited the limit, no more: {waited:?}");
    assert_eq!(held.how(), &How::WithoutRoom { held_by: "held by the-release-pipeline".to_string() });
    assert!(!held.holds_a_slot(), "it ran without room and took nothing");
    let note = held.note().expect("running without room is written down");
    assert!(note.without_room && note.text.contains("the-release-pipeline") && note.text.contains("ran without"), "{}", note.text);
    assert!(holder.holds_a_slot(), "the holder was not disturbed");
}

#[test]
fn at_the_wait_limit_the_first_in_line_keeps_a_free_slot_that_the_macs_signals_held_back() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_pressure(Pressure::Warning);
    let room = room_in(dir.path(), 1, &stand).with_wait_limit(Duration::from_millis(400));
    let began = Instant::now();
    let held = room.acquire("patient", &never()).unwrap();
    let waited = began.elapsed();
    assert!(waited >= Duration::from_millis(400) && waited < Duration::from_secs(5), "{waited:?}");
    let How::Despite { reason, signal } = held.how() else { panic!("a free slot is kept: {:?}", held.how()) };
    assert!(reason.contains("memory pressure is warning") && *signal, "{reason}");
    assert!(held.holds_a_slot(), "it holds the slot, so nobody behind it is let go at once as well");
    let note = held.note().unwrap();
    assert!(note.without_room && note.text.contains("ran despite: memory pressure is warning"), "{}", note.text);
    // The slot is really held: the next one cannot have it.
    assert!(!room.status().unwrap().slots[0].free);
    assert_eq!(room.status().unwrap().slots[0].name.as_deref(), Some("patient"));
}

#[test]
fn at_the_wait_limit_a_waiter_behind_others_takes_a_free_slot_too_and_runs_slotless_only_when_every_slot_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_pressure(Pressure::Warning);
    let room = room_in(dir.path(), 1, &stand).with_signal_every(Duration::from_millis(20));
    // The first in line is held back by the pressure, with a long limit.
    let first = Waiter::start(&room, "first");
    wait_until("the first waiter is held back", || !first.said().is_empty());
    // The second has a short limit: the slot is free, so it takes it.
    let second = room.clone().with_wait_limit(Duration::from_millis(300)).acquire("second", &never()).unwrap();
    assert!(second.holds_a_slot(), "it keeps the free slot");
    let How::Despite { reason, signal } = second.how() else { panic!("{:?}", second.how()) };
    assert!(reason.contains("1 ahead in the line") && !*signal, "{reason}");
    // Now every slot is held: a third at its limit runs without room, and says who holds it.
    let third = room.clone().with_wait_limit(Duration::from_millis(300)).acquire("third", &never()).unwrap();
    assert!(!third.holds_a_slot());
    let How::WithoutRoom { held_by } = third.how() else { panic!("{:?}", third.how()) };
    assert!(held_by.contains("held by second"), "{held_by}");
    drop(first.stop());
}

const ENV_CHILD_VAR: &str = "NK_ROOM_TEST_ENV_CHILD_DIR";
const ENV_CHILD_TEST: &str = "a_room_made_with_at_takes_nothing_from_the_environment_it_runs_in";

/// A room of a test is made by `Room::at` and is given its environment explicitly: whatever `NK_ROOM_HELD`, `NK_ROOM` and
/// `NK_ROOM_DIR` say in the environment the test happens to run in (inside `nk room run`, which sets the first, for one), it takes a
/// slot of its own folder like any other. Run as a process of its own with those three set to the worst values.
#[test]
fn a_room_made_with_at_takes_nothing_from_the_environment_it_runs_in() {
    if let Ok(dir) = std::env::var(ENV_CHILD_VAR) {
        let room = Room::at(&dir).with_signals(Stand::calm());
        let held = room.acquire("env-child", &never()).unwrap();
        assert_eq!(held.how(), &How::Granted, "a slot of the test's own room, whatever the environment says");
        assert!(held.holds_a_slot());
        assert_eq!(room.status().unwrap().slots[0].name.as_deref(), Some("env-child"));
        println!("env-independent");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", ENV_CHILD_TEST, "--nocapture", "--test-threads=1"])
        .env(ENV_CHILD_VAR, dir.path())
        .env("NK_ROOM_HELD", "1")
        .env("NK_ROOM", "off")
        .env("NK_ROOM_DIR", "/this/folder/is/not/there")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && text.contains("env-independent"), "{text}");
}

#[test]
fn a_holders_child_passes_straight_through_and_takes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    let room = room_in(dir.path(), 1, &stand);
    let holder = room.acquire("holder", &never()).unwrap();
    // Even with the one slot held, a child of a holder runs at once and the slot stays the holder's.
    let child = room.clone().with_env(RoomEnv { held: true, off: false });
    let began = Instant::now();
    let held = child.acquire("child", &never()).unwrap();
    assert!(began.elapsed() < Duration::from_secs(3));
    assert_eq!(held.how(), &How::PassedThrough);
    assert!(!held.holds_a_slot());
    assert!(held.note().is_none());
    let status = room.status().unwrap();
    assert_eq!(status.slots[0].name.as_deref(), Some("holder"), "the slot is still the holder's");
    assert!(holder.holds_a_slot());
}

#[test]
fn room_folder_off_takes_nothing_and_touches_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let off = Room::at(dir.path().join("never-made")).with_signals(Stand::calm()).with_env(RoomEnv { held: false, off: true });
    assert_eq!(off.acquire("any", &never()).unwrap().how(), &How::Off);
    assert!(!dir.path().join("never-made").exists(), "nothing was written");
    // It also holds when the settings are broken: the off switch is the way out of a bad file.
    std::fs::write(dir.path().join("room.json"), "nonsense").unwrap();
    let broken = Room::at(dir.path()).with_env(RoomEnv { held: false, off: true });
    assert!(broken.acquire("any", &never()).is_ok());
}

#[test]
fn an_unknown_key_and_a_slot_count_of_zero_are_refused_by_name_and_the_defaults_are_not_used() {
    for (text, key) in [(r#"{"heavy_slot": 2}"#, "heavy_slot"), (r#"{"heavy_slots": 0}"#, "heavy_slots"), (r#"{"wait_secs": 0}"#, "wait_secs")] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("room.json"), text).unwrap();
        let room = Room::at(dir.path()).with_signals(Stand::calm());
        let refused = room.acquire("x", &never()).expect_err("refused");
        assert_eq!(refused.kind, FaultKind::Invalid);
        assert!(refused.message.contains(&format!("`{key}`")), "{}", refused.message);
        assert!(room.status().is_err(), "the status refuses too");
        assert!(!dir.path().join("slots").exists(), "no slot was taken under defaults nobody chose");
    }
}

/// What a job that finds the room unusable gets: no slot, at once, and the reason in its words.
fn assert_runs_without_room(room: &Room, mentions: &str) {
    let began = Instant::now();
    let held = room.acquire("job", &never()).expect("a fault of the room is never a fault of the job");
    assert!(began.elapsed() < Duration::from_secs(3), "no waiting for a room that cannot be used");
    assert!(!held.holds_a_slot());
    let How::WithoutRoom { held_by } = held.how() else { panic!("without room: {:?}", held.how()) };
    assert!(held_by.contains("the room could not be used") && held_by.contains(mentions), "{held_by}");
    let note = held.note().expect("it is written down");
    assert!(note.without_room && note.text.contains("then ran without it"), "{}", note.text);
}

#[test]
fn a_room_folder_that_cannot_be_made_or_read_runs_the_job_without_room_and_says_why() {
    // The folder's parent is a file: nothing can be made under it (a sandboxed worker's room is like this).
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a-file");
    std::fs::write(&file, "x").unwrap();
    assert_runs_without_room(&Room::at(file.join("room")).with_signals(Stand::calm()), "a-file");
    // The settings file cannot be read (its permissions refuse the reader): a fault of the room, not of the job.
    let unreadable = dir.path().join("unreadable");
    std::fs::create_dir_all(&unreadable).unwrap();
    std::fs::write(unreadable.join("room.json"), "{}").unwrap();
    std::fs::set_permissions(unreadable.join("room.json"), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    assert_runs_without_room(&Room::at(&unreadable).with_signals(Stand::calm()), "room.json");
    // A settings file that is not an ordinary file (a folder, a pipe, a link) is REFUSED by name, as a bad
    // key is, and stops the job: whoever put it there did it on purpose, and a silent fall back would run work under no limit.
    let folder = dir.path().join("folder");
    std::fs::create_dir_all(folder.join("room.json")).unwrap();
    let refused = Room::at(&folder).with_signals(Stand::calm()).acquire("job", &never()).err().unwrap();
    assert_eq!(refused.kind, FaultKind::Invalid);
    assert!(refused.message.contains("room.json") && refused.message.contains("not an ordinary file"), "{}", refused.message);
    // Settings the room REFUSES are still the one thing that stops a job.
    let refused = dir.path().join("refused");
    std::fs::create_dir_all(&refused).unwrap();
    std::fs::write(refused.join("room.json"), r#"{"heavy_slots": 0}"#).unwrap();
    assert_eq!(Room::at(&refused).acquire("job", &never()).err().map(|f| f.kind), Some(FaultKind::Invalid));
}

#[test]
fn a_slot_file_that_cannot_be_used_does_not_hide_the_free_slots_after_it_and_when_none_can_be_used_the_job_runs() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 2, &Stand::calm());
    // Slot 0's file is a link (made by something else): the lock never follows a link, so it cannot be taken.
    let slots = dir.path().join("slots");
    std::fs::create_dir_all(&slots).unwrap();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::write(&elsewhere, "x").unwrap();
    std::os::unix::fs::symlink(&elsewhere, slots.join("slot-0.lock")).unwrap();
    let held = room.acquire("job", &never()).unwrap();
    assert_eq!(held.how(), &How::Granted, "slot 1 is free and is taken");
    assert!(held.holds_a_slot());
    assert!(slots.join("slot-1.lock").exists());
    drop(held);
    // With one slot only, and that one broken, there is nothing to wait for.
    let one = tempfile::tempdir().unwrap();
    let room = room_in(one.path(), 1, &Stand::calm());
    std::fs::create_dir_all(one.path().join("slots")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, one.path().join("slots").join("slot-0.lock")).unwrap();
    assert_runs_without_room(&room, "slot-0.lock");
}

#[test]
fn a_cancel_ends_a_wait_at_once() {
    let dir = tempfile::tempdir().unwrap();
    // The default poll of 250 ms: a cancel must not wait for the next look.
    let room = Room::at(dir.path()).with_signals(Stand::calm());
    let holder = room.acquire("holder", &never()).unwrap();
    let waiter = Waiter::start(&room, "waiter");
    wait_until("the waiter is in the line", || room.status().unwrap().waiters.len() == 1);
    let asked = Instant::now();
    waiter.cancel.cancel();
    let ended = waiter.handle.join().unwrap();
    assert_eq!(ended.err().map(|f| f.kind), Some(FaultKind::Cancelled));
    assert!(asked.elapsed() < Duration::from_secs(3), "ended in {:?}", asked.elapsed());
    // A token that is already cancelled never starts a wait.
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert_eq!(room.acquire("late", &cancelled).err().map(|f| f.kind), Some(FaultKind::Cancelled));
    drop(holder);
    // The cancelled waiter left no ticket behind.
    assert!(room.status().unwrap().waiters.is_empty());
}

#[test]
fn a_long_wait_is_a_note_and_a_short_one_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm()).with_note_after(Duration::from_millis(200));
    assert!(room.acquire("quick", &never()).unwrap().note().is_none(), "room at once leaves no trace");

    let holder = room.acquire("lane-a", &never()).unwrap();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        drop(holder);
    });
    let held = room.acquire("lane-b", &never()).unwrap();
    release.join().unwrap();
    let note = held.note().expect("a wait over the limit is a note");
    assert!(!note.without_room);
    assert!(note.text.starts_with("waited ") && note.text.contains("for room on this Mac (held by lane-a)"), "{}", note.text);
}

#[test]
fn the_status_lists_slots_waiters_and_signals_and_takes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    let free = room.status().unwrap();
    assert!(free.slots[0].free && free.waiters.is_empty());
    assert!(room.acquire("after-a-look", &never()).unwrap().holds_a_slot(), "a look took nothing");

    let holder = room.acquire("lane-a", &never()).unwrap();
    let waiters = queue(&room, &["lane-b"]);
    let status = room.status().unwrap();
    assert_eq!(status.slots[0].name.as_deref(), Some("lane-a"));
    assert_eq!(status.slots[0].pid, Some(std::process::id()));
    assert_eq!(status.waiters.len(), 1);
    assert_eq!((status.waiters[0].position, status.waiters[0].name.as_str()), (1, "lane-b"));
    assert_eq!(status.memory_pressure, "normal");
    assert_eq!((status.swap_used_mb, status.free_disk_gb), (Some(3072), Some(500)));
    let text = status.text(nk_core::now_ms());
    assert!(text.lines().count() <= 12, "{text}");
    assert!(text.contains("do not delete them"), "the status says the files are the locks: {text}");
    let json = serde_json::to_value(&status).unwrap();
    for key in ["room_dir", "enabled", "heavy_slots", "wait_secs", "min_free_disk_gb", "signal_wait_secs", "slots", "waiters", "memory_pressure", "swap_used_mb", "free_disk_gb"] {
        assert!(json.get(key).is_some(), "{key} is in the JSON");
    }
    drop(holder);
    for waiter in waiters {
        waiter.join();
    }
}

#[test]
fn the_waiting_line_names_who_holds_the_room_and_then_how_many_are_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    let holder = room.acquire("lane-a", &never()).unwrap();
    // `b` is first in line; `c` comes behind it, so `c` has one ahead and the slot is held by lane-a.
    let mut waiters = queue(&room, &["lane-b", "lane-c"]);
    let c = waiters.pop().unwrap();
    wait_until("c says where it is", || !c.said().is_empty());
    let line = c.said()[0].clone();
    assert!(line.starts_with("waiting for room on this Mac: lane-a has it ("), "the holder comes first: {line}");
    assert!(line.ends_with("); 1 ahead of this"), "and then the line: {line}");
    // The first in line names the holder too.
    wait_until("b says where it is", || !waiters[0].said().is_empty());
    assert!(waiters[0].said()[0].starts_with("waiting for room on this Mac: lane-a has it ("), "{:?}", waiters[0].said());
    drop(c.stop());
    drop(waiters.pop().unwrap().stop());
    drop(holder);
}

#[test]
fn a_waiting_line_is_said_at_the_start_and_again_every_report_interval() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm()).with_report_every(Duration::from_millis(100));
    let holder = room.acquire("lane-a", &never()).unwrap();
    let waiter = Waiter::start(&room, "lane-b");
    wait_until("three lines are said", || waiter.said().len() >= 3);
    let said = waiter.said();
    assert!(said.iter().all(|l| l.starts_with("waiting for room on this Mac: lane-a has it (")), "{said:?}");
    drop(waiter.stop());
    drop(holder);
    // At the default, nothing is said again within a minute: one line, at the start.
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    let holder = room.acquire("lane-a", &never()).unwrap();
    let waiter = Waiter::start(&room, "lane-b");
    wait_until("the first line", || !waiter.said().is_empty());
    thread::sleep(Duration::from_millis(300));
    assert_eq!(waiter.said().len(), 1, "one line at the start, the next a minute later");
    drop(waiter.stop());
    drop(holder);
}

#[test]
fn the_slot_says_the_time_it_was_given_not_the_time_its_holder_began_to_wait() {
    let dir = tempfile::tempdir().unwrap();
    let room = room_in(dir.path(), 1, &Stand::calm());
    let first = room.acquire("lane-a", &never()).unwrap();
    let waiters = queue(&room, &["lane-b"]);
    thread::sleep(Duration::from_millis(400));
    let released = now_ms();
    drop(first);
    let held = waiters.into_iter().next().unwrap().join();
    assert!(held.waited() >= Duration::from_millis(400));
    let slot = &room.status().unwrap().slots[0];
    assert_eq!(slot.name.as_deref(), Some("lane-b"));
    assert!(slot.since_ms.unwrap() >= released, "given at {:?}, after the release at {released}", slot.since_ms);
    assert_eq!(slot.held_secs, Some(0), "it has held the slot for no time, though it waited for 400 ms");
}

/// What a test's room says while a holder's file is deleted under it.
fn noticing(room: Room) -> (Room, Arc<Mutex<Vec<String>>>) {
    let said = Arc::new(Mutex::new(Vec::new()));
    let sink = said.clone();
    (room.with_notice(move |line| sink.lock().unwrap().push(line.to_string())), said)
}

#[test]
fn a_slot_file_deleted_under_its_holder_is_locked_again_and_said_loudly() {
    let dir = tempfile::tempdir().unwrap();
    let (room, said) = noticing(room_in(dir.path(), 1, &Stand::calm()).with_watch_every(Duration::from_millis(20)));
    let holder = room.acquire("lane-a", &never()).unwrap();
    let slot = dir.path().join("slots").join("slot-0.lock");
    std::fs::remove_file(&slot).unwrap();
    wait_until("the holder says its file was removed", || !said.lock().unwrap().is_empty());
    let line = said.lock().unwrap()[0].clone();
    assert!(line.contains("removed or replaced") && line.contains("lane-a") && line.contains("Do not delete"), "{line}");
    // The new file is locked by the holder: nobody else can take it, and the status shows the holder.
    assert!(slot.exists());
    assert!(HeldLock::try_take(&slot).unwrap().is_none(), "the holder holds the new file");
    let status = room.status().unwrap();
    assert_eq!((status.slots[0].free, status.slots[0].name.as_deref()), (false, Some("lane-a")));
    assert!(holder.holds_a_slot());
}

#[test]
fn a_waiter_that_locked_the_new_file_first_is_said_to_share_the_slot_and_the_holder_takes_it_when_that_one_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (room, said) = noticing(room_in(dir.path(), 1, &Stand::calm()).with_watch_every(Duration::from_millis(100)));
    let first = room.acquire("first", &never()).unwrap();
    let slot = dir.path().join("slots").join("slot-0.lock");
    std::fs::remove_file(&slot).unwrap();
    // Before the holder looks, another job finds the name free and locks the new file.
    let second = HeldLock::try_take(&slot).unwrap().expect("the new file is free");
    wait_until("the first holder says two jobs hold one slot", || said.lock().unwrap().iter().any(|l| l.contains("another job already holds the new file")));
    drop(second);
    wait_until("the first holder has the new file", || room.status().unwrap().slots[0].name.as_deref() == Some("first"));
    wait_until("the first holder says it took the lock again", || said.lock().unwrap().iter().any(|l| l.contains("the lock is taken again")));
    assert!(first.holds_a_slot());
}

/// A room of one slot whose Mac is pressed or tight as the test says, that lets a signal hold a start back for `signal_wait`.
fn signal_room(dir: &Path, stand: &Arc<Stand>, signal_wait: Duration) -> Room {
    room_in(dir, 1, stand).with_signal_every(Duration::from_millis(20)).with_signal_wait_limit(signal_wait)
}

#[test]
fn held_back_by_warning_with_a_free_slot_it_starts_after_signal_wait_secs_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_pressure(Pressure::Warning);
    let room = signal_room(dir.path(), &stand, Duration::from_millis(300));
    let waiter = Waiter::start(&room, "pressed");
    let lines = waiter.lines.clone();
    wait_until("the waiting line is said", || !waiter.said().is_empty());
    assert!(!waiter.done(), "at first the signal holds the free slot back");
    let held = waiter.join();
    assert!(held.waited() >= Duration::from_millis(300), "it waited for the signal for signal_wait: {:?}", held.waited());
    let How::Despite { reason, signal } = held.how() else { panic!("{:?}", held.how()) };
    assert!(reason == "memory pressure is warning" && *signal, "{reason}");
    assert!(held.holds_a_slot(), "it took the slot and runs");
    let note = held.note().unwrap();
    assert!(note.without_room && note.text.contains("ran despite: memory pressure is warning"), "{}", note.text);
    let said = lines.lock().unwrap().clone();
    assert!(said.last().unwrap().contains("ran despite: memory pressure is warning"), "the waiting line's last print says so: {said:?}");
    assert!(said[0].contains("memory pressure is warning") && !said[0].contains("ran despite"), "{said:?}");
}

#[test]
fn signal_wait_secs_in_room_json_is_what_a_signal_may_hold_a_start_back() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_pressure(Pressure::Critical);
    std::fs::write(dir.path().join("room.json"), r#"{"heavy_slots": 1, "wait_secs": 10, "signal_wait_secs": 1}"#).unwrap();
    let room = Room::at(dir.path()).with_signals(stand).with_poll(Duration::from_millis(10));
    let began = Instant::now();
    let held = room.acquire("pressed", &never()).unwrap();
    let waited = began.elapsed();
    assert!(waited >= Duration::from_secs(1) && waited < Duration::from_secs(6), "{waited:?}");
    assert!(matches!(held.how(), How::Despite { signal: true, .. }), "{:?}", held.how());
    assert!(held.note().unwrap().text.contains("ran despite: memory pressure is critical"));
}

#[test]
fn pressure_that_goes_back_to_normal_before_signal_wait_starts_it_at_once_with_no_note() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_pressure(Pressure::Warning);
    let room = signal_room(dir.path(), &stand, Duration::from_secs(4));
    let waiter = Waiter::start(&room, "pressed");
    wait_until("the waiting line is said", || !waiter.said().is_empty());
    stand.set_pressure(Pressure::Normal);
    let began = Instant::now();
    let held = waiter.join();
    assert!(began.elapsed() < Duration::from_secs(3), "it did not wait out the signal wait: {:?}", began.elapsed());
    assert_eq!(held.how(), &How::Granted);
    assert!(held.holds_a_slot() && held.note().is_none(), "no note: {:?}", held.note());
}

#[test]
fn a_signal_wait_of_zero_never_holds_a_start_back_and_the_mac_is_not_even_read() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_pressure(Pressure::Critical);
    stand.set_disk(GIB);
    std::fs::write(dir.path().join("room.json"), r#"{"heavy_slots": 1, "wait_secs": 5, "signal_wait_secs": 0}"#).unwrap();
    let room = Room::at(dir.path()).with_signals(stand.clone()).with_poll(Duration::from_millis(10));
    let held = room.acquire("pressed", &never()).unwrap();
    assert_eq!(held.how(), &How::Granted);
    assert!(held.holds_a_slot() && held.note().is_none());
    assert_eq!(stand.pressure_reads.load(Ordering::SeqCst), 0, "a signal that cannot hold a start back is not read");
}

#[test]
fn the_disk_floor_holds_a_free_slot_back_for_signal_wait_secs_and_then_starts_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_disk(10 * GIB);
    let room = signal_room(dir.path(), &stand, Duration::from_millis(300));
    let waiter = Waiter::start(&room, "tight");
    let lines = waiter.lines.clone();
    wait_until("the waiting line is said", || !waiter.said().is_empty());
    assert!(!waiter.done());
    let held = waiter.join();
    assert!(held.waited() >= Duration::from_millis(300));
    let How::Despite { reason, signal } = held.how() else { panic!("{:?}", held.how()) };
    assert!(reason == "free disk is 10 GB, under the 40 GB floor" && *signal, "{reason}");
    assert!(held.note().unwrap().text.contains("ran despite: free disk is 10 GB, under the 40 GB floor"));
    assert!(lines.lock().unwrap().last().unwrap().contains("ran despite: free disk is 10 GB"));
    // And with a signal wait of 0 the floor holds nothing back.
    let calm_dir = tempfile::tempdir().unwrap();
    let tight = Stand::calm();
    tight.set_disk(10 * GIB);
    let zero = signal_room(calm_dir.path(), &tight, Duration::ZERO);
    assert_eq!(zero.acquire("tight", &never()).unwrap().how(), &How::Granted);
}

#[test]
fn a_signal_wait_that_is_unknown_or_out_of_range_is_refused_by_name() {
    for text in [r#"{"signal_wait_secs": 3601}"#, r#"{"signal_wait_secs": "soon"}"#, r#"{"signal_wait_secs": -5}"#] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("room.json"), text).unwrap();
        let refused = Room::at(dir.path()).with_signals(Stand::calm()).acquire("x", &never()).expect_err("refused");
        assert_eq!(refused.kind, FaultKind::Invalid);
        assert!(refused.message.contains("`signal_wait_secs`"), "{text}: {}", refused.message);
    }
}

#[test]
fn a_waiter_behind_another_is_not_let_through_by_the_signal_wait() {
    let dir = tempfile::tempdir().unwrap();
    let stand = Stand::calm();
    stand.set_pressure(Pressure::Warning);
    // The first in line is held back by the pressure for a long time; the second has a short signal wait.
    let first_room = signal_room(dir.path(), &stand, Duration::from_secs(60));
    let first = Waiter::start(&first_room, "first");
    wait_until("the first is held back", || !first.said().is_empty());
    let second = Waiter::start(&first_room.clone().with_signal_wait_limit(Duration::from_millis(200)), "second");
    wait_until("the second is in the line", || first_room.status().unwrap().waiters.len() == 2);
    thread::sleep(Duration::from_millis(800));
    assert!(!second.done(), "four times its signal wait has passed, and it is still behind the first: the rule is the first in line's");
    // The first is cancelled: the second is now first, finds the slot free, and after its own signal wait takes it.
    drop(first.stop());
    let held = second.join();
    assert!(matches!(held.how(), How::Despite { signal: true, .. }), "{:?}", held.how());
}
