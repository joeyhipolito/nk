//! More than one run in motion in the loop, and a queue a person can see.
//!
//! Every test here runs the loop for real against the fake `nika` of the parent, with a stand-in runner that does what the test lets
//! it do: it begins, waits to be released (by the title of its mission), and ends; or it panics, asks a person, rests or is
//! stopped when the test says. No real worker is started. Every wait is limited to twenty seconds, and the loop is stopped
//! on every way out (a failed assertion included).

use super::beside::{approved, say_run};
use super::drain::drain_with;
use super::*;
use crate::state::{Pause, RunAsk};
use nk_core::{FaultKind, HumanAsk, HumanGate};
use nk_room::{GIB, Pressure, Room, Signals};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

mod fix;

/// The longest any wait of these tests is.
const LIMIT: Duration = Duration::from_secs(20);

fn title(n: usize) -> String {
    format!("mission for Do {n}")
}

/// What the stand-in runner does and what a test wants to know of it.
#[derive(Default)]
struct Wv {
    counter: AtomicU32,
    /// `start <title>`, `end <title>`, `cancelled <title>`, `rested <title>` and `asked <title>`, in the order they happened.
    trail: Mutex<Vec<String>>,
    /// The missions allowed to end (by title).
    released: Mutex<HashSet<String>>,
    /// The missions whose run panics (by title).
    panics: Mutex<HashSet<String>>,
    /// The missions whose run asks a person a question (by title).
    asks: Mutex<HashSet<String>>,
    /// The missions whose run says something new about itself (an attempt starts), once: the words the agent shows for it change.
    pokes: Mutex<HashSet<String>>,
    /// The missions whose run says it asks a person (a `HumanAsked` event), once: the agent's state for it is `blocked`.
    blocks: Mutex<HashSet<String>>,
    /// How long a run takes to wind down once it is asked to stop.
    wind_up: Mutex<Duration>,
}

impl Wv {
    fn release(&self, title: &str) {
        self.released.lock().unwrap().insert(title.to_string());
    }
    fn trail(&self) -> Vec<String> {
        self.trail.lock().unwrap().clone()
    }
    fn mark(&self, line: String) {
        self.trail.lock().unwrap().push(line);
    }
    fn has(&self, line: &str) -> bool {
        self.trail().iter().any(|seen| seen == line)
    }
    fn started(&self) -> Vec<String> {
        self.trail().iter().filter_map(|line| line.strip_prefix("start ").map(str::to_string)).collect()
    }
    fn at(&self, line: &str) -> usize {
        self.trail().iter().position(|seen| seen == line).unwrap_or_else(|| panic!("`{line}` is not in the trail {:?}", self.trail()))
    }
}

struct WvRunner {
    shared: Arc<Wv>,
    reporter: Arc<dyn Reporter>,
    gate: Arc<dyn HumanGate>,
    dir: PathBuf,
}

fn summary(run: &RunId, outcome: RunOutcome, log: PathBuf) -> RunSummary {
    RunSummary { run: run.clone(), outcome, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path: log }
}

impl WvRunner {
    fn go(&self, spec: &MissionSpec, run: &RunId, cancel: &CancelToken) -> Outcome<RunSummary> {
        let title = spec.title.clone();
        self.shared.mark(format!("start {title}"));
        self.reporter.on_event(&Event {
            seq: 1,
            at_ms: 1,
            run: run.clone(),
            phase: None,
            attempt: None,
            kind: EventKind::RunStarted { title: title.clone(), repo: None, phases: vec![], spec: spec.clone(), effort_recorded: false },
        });
        let log_path = self.dir.join(format!("{run}.jsonl"));
        std::fs::write(&log_path, "").unwrap();
        let (mut asked, mut poked, mut blocked) = (false, false, false);
        loop {
            if !blocked && self.shared.blocks.lock().unwrap().contains(&title) {
                blocked = true;
                let ask = HumanAsk { ask_id: "b1".into(), title: "Out of attempts".into(), detail: "what now".into(), options: vec!["try again".into(), "stop".into()] };
                self.reporter.on_event(&Event { seq: 3, at_ms: 3, run: run.clone(), phase: None, attempt: None, kind: EventKind::HumanAsked { ask } });
            }
            if !poked && self.shared.pokes.lock().unwrap().contains(&title) {
                poked = true;
                self.reporter.on_event(&Event {
                    seq: 2,
                    at_ms: 2,
                    run: run.clone(),
                    phase: Some("build".into()),
                    attempt: Some(1),
                    kind: EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier: nk_core::Tier::Work, effort: None },
                });
            }
            if self.shared.released.lock().unwrap().contains(&title) {
                self.shared.mark(format!("end {title}"));
                return Ok(summary(run, RunOutcome::Accepted, log_path));
            }
            if self.shared.panics.lock().unwrap().contains(&title) {
                panic!("runs_in_motion test: the run of {title} panics on purpose");
            }
            if cancel.is_cancelled() {
                // (Copied first: a guard held across the sleep would make the runs wind down one after the other.)
                let wind_up = *self.shared.wind_up.lock().unwrap();
                std::thread::sleep(wind_up);
                // A cancelled run's log ends, as the engine's does.
                let end = Event { seq: 9, at_ms: 9, run: run.clone(), phase: None, attempt: None, kind: EventKind::RunFinished { outcome: RunOutcome::Cancelled } };
                std::fs::write(&log_path, format!("{}\n", serde_json::to_string(&end).unwrap())).unwrap();
                self.shared.mark(format!("cancelled {title}"));
                return Ok(summary(run, RunOutcome::Cancelled, log_path));
            }
            // A rest (the hold): the log has no end, as the engine leaves it at a boundary.
            if cancel.is_rest_asked() {
                self.shared.mark(format!("rested {title}"));
                return Ok(summary(run, RunOutcome::Cancelled, log_path));
            }
            if !asked && self.shared.asks.lock().unwrap().contains(&title) {
                asked = true;
                self.shared.mark(format!("asked {title}"));
                let ask = HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: "what now".into(), options: vec!["try again".into(), "stop".into()] };
                match self.gate.ask(run, &ask, cancel) {
                    // The gate answers "cancelled" with a live token: the run rests on its question.
                    Err(fault) if fault.kind == FaultKind::Cancelled && !cancel.is_cancelled() => {
                        self.shared.mark(format!("rested on its question {title}"));
                        return Ok(summary(run, RunOutcome::Cancelled, log_path));
                    }
                    Err(fault) => return Err(fault),
                    Ok(_) => self.shared.mark(format!("answered {title}")),
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl MissionRunner for WvRunner {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        let run = self.new_run_id().unwrap_or_else(|| RunId::from("run_w0"));
        self.go(spec, &run, cancel)
    }
    fn run_as(&self, spec: &MissionSpec, run: &RunId, cancel: &CancelToken) -> Outcome<RunSummary> {
        self.go(spec, run, cancel)
    }
    fn new_run_id(&self) -> Option<RunId> {
        Some(RunId::from(format!("run_w{}", self.shared.counter.fetch_add(1, Ordering::SeqCst) + 1).as_str()))
    }
}

/// What `serve` is given to build a run: the stand-in runner.
fn make(shared: &Arc<Wv>, dir: PathBuf) -> impl Fn(Arc<dyn Reporter>, Arc<dyn HumanGate>) -> Outcome<Arc<dyn MissionRunner>> + Send + Sync + use<> {
    let shared = Arc::clone(shared);
    move |reporter, gate| Ok(Arc::new(WvRunner { shared: Arc::clone(&shared), reporter, gate, dir: dir.clone() }) as Arc<dyn MissionRunner>)
}

/// Runs the loop until `until` is true of the world (or twenty seconds pass), then stops it. Gives the loop's log.
fn live_wv(world: &World, config: &ServeConfig, planner: &Planner, shared: &Arc<Wv>, until: impl Fn(&World) -> bool) -> Vec<String> {
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let build = make(shared, world.dir.path().to_path_buf());
    let result = std::thread::scope(|scope| {
        struct Stop<'a>(&'a CancelToken);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _stop = Stop(&cancel);
        let handle = scope.spawn(|| serve(config, &|ask, _cancel| planner.plan(ask), &build, &|line| log.lock().unwrap().push(line.to_string()), &cancel));
        let started = Instant::now();
        while !until(world) {
            if started.elapsed() > LIMIT {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point within {LIMIT:?}.\ntrail: {:#?}\ncalls: {:#?}\nlog: {:#?}", shared.trail(), world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap()
    });
    assert_eq!(result, Ok(()));
    log.into_inner().unwrap()
}

fn told_in(world: &World, thread: &str, text: &str) -> bool {
    world.said_in(thread).iter().any(|said| said == text)
}

fn tasks_asked(world: &World) -> usize {
    world.calls_of("tasks").len()
}

/// A config that keeps `places` runs in motion.
fn places(world: &World, places: usize) -> ServeConfig {
    let mut config = world.carrying();
    config.runs_at_once = places;
    config
}

// ------------------------------------------------------------------------------------------ the tests

#[test]
fn runs_in_motion_with_two_places_two_approved_plans_are_in_motion_together_the_third_and_fourth_wait_and_are_told_why_and_start_in_the_order_of_the_yes() {
    let world = World::new(4);
    let (planner, shared, done) = (Planner::default(), Arc::new(Wv::default()), Mutex::new(HashSet::new()));
    let config = places(&world, 2);
    let stage = Mutex::new(0_u32);
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            // The first two yeses: both runs are in motion at the same time.
            0 => {
                say_run(w, 1, &done, 100);
                say_run(w, 2, &done, 200);
                if shared.started().len() == 2 {
                    *stage = 1;
                }
            }
            // The third and fourth yeses are taken while both places are taken: each is told why, once.
            1 => {
                say_run(w, 3, &done, 300);
                say_run(w, 4, &done, 400);
                if told_in(w, "msg_t3", "Taken. This waits for a free place: 2 runs are going.") && told_in(w, "msg_t4", "Taken. This waits for a free place: 2 runs are going. 1 plan or run is before it.") {
                    *stage = 2;
                }
            }
            // Neither has started; the first run ends: the third takes the place, not the fourth.
            2 => {
                assert_eq!(shared.started().len(), 2, "no third run beside two: {:?}", shared.trail());
                assert!(!shared.has("end mission for Do 1") && !shared.has("end mission for Do 2"));
                shared.release(&title(1));
                *stage = 3;
            }
            3 => {
                if shared.has(&format!("start {}", title(3))) {
                    assert!(!shared.has(&format!("start {}", title(4))), "the fourth waits: {:?}", shared.trail());
                    shared.release(&title(2));
                    *stage = 4;
                }
            }
            4 => {
                if shared.has(&format!("start {}", title(4))) {
                    for n in 3..=4 {
                        shared.release(&title(n));
                    }
                    *stage = 5;
                }
            }
            _ => return (1..=4).all(|n| w.closed(n).is_some()),
        }
        false
    });
    let trail = shared.trail();
    assert!(shared.at(&format!("end {}", title(1))) < shared.at(&format!("start {}", title(3))), "the third started when the first ended: {trail:?}");
    assert!(shared.at(&format!("start {}", title(3))) < shared.at(&format!("start {}", title(4))), "in the order of the yes: {trail:?}");
    assert_eq!(world.said_in("msg_t3").iter().filter(|said| said.starts_with("Taken. This waits")).count(), 1, "said once");
    for n in 1..=4 {
        assert_eq!(world.closed(n).map(|closed| closed.0).as_deref(), Some("done"), "task {n} was closed when its run ended");
    }
}

#[test]
fn runs_in_motion_with_one_place_the_second_plan_waits_as_it_always_did_and_the_setting_is_one_unless_it_is_given() {
    assert_eq!(ServeConfig::new("nika", "nk", "/tmp/state.json").runs_at_once, 1, "the default is one run at a time");
    assert_eq!(crate::DEFAULT_RUNS_AT_ONCE, 1);
    let world = World::new(2);
    let (planner, shared, done) = (Planner::default(), Arc::new(Wv::default()), Mutex::new(HashSet::new()));
    let config = world.carrying();
    assert_eq!(config.runs_at_once, 1);
    let (stage, waited_from) = (Mutex::new(0_u32), Mutex::new(0_usize));
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                say_run(w, 1, &done, 100);
                if shared.started().len() == 1 {
                    *stage = 1;
                }
            }
            1 => {
                say_run(w, 2, &done, 200);
                // The words of the loop that keeps one run in motion, to the letter.
                if told_in(w, "msg_t2", "Taken. This runs next, when the run that is going now has ended.") {
                    *waited_from.lock().unwrap() = tasks_asked(w);
                    *stage = 2;
                }
            }
            2 => {
                assert_eq!(shared.started(), [title(1)], "the second plan waits for the first run to end");
                if tasks_asked(w) >= *waited_from.lock().unwrap() + 15 {
                    shared.release(&title(1));
                    *stage = 3;
                }
            }
            3 => {
                if shared.has(&format!("start {}", title(2))) {
                    shared.release(&title(2));
                    *stage = 4;
                }
            }
            _ => return w.closed(1).is_some() && w.closed(2).is_some(),
        }
        false
    });
    assert_eq!(shared.trail(), [format!("start {}", title(1)), format!("end {}", title(1)), format!("start {}", title(2)), format!("end {}", title(2))], "one run at a time, as before");
    assert!(!world.agent_notes().iter().any(|note| note.contains("runs in motion")), "nothing in the note speaks of runs in motion: {:?}", world.agent_notes());
}

/// The Mac, as a test says it is: the memory pressure (1, 2 or 4, as `sysctl` prints it) and the free disk in whole gigabytes.
#[derive(Debug)]
struct Mac {
    level: AtomicU32,
    free_gb: AtomicU64,
    /// How many times the loop read the memory pressure.
    reads: AtomicU32,
}

impl Mac {
    fn calm() -> Arc<Self> {
        Arc::new(Self { level: AtomicU32::new(1), free_gb: AtomicU64::new(500), reads: AtomicU32::new(0) })
    }
}

impl Signals for Mac {
    fn memory_pressure(&self) -> Option<Pressure> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Some(match self.level.load(Ordering::SeqCst) {
            1 => Pressure::Normal,
            2 => Pressure::Warning,
            _ => Pressure::Critical,
        })
    }
    fn swap_used_bytes(&self) -> Option<u64> {
        Some(0)
    }
    fn free_disk_bytes(&self) -> Option<u64> {
        Some(self.free_gb.load(Ordering::SeqCst) * GIB)
    }
}

/// Two yeses with the Mac as `mac` says: the first run starts, the second must not while `bad` is true of the Mac; it then does when
/// `mend` has made the Mac fine. Gives the loop's log. `reason` is what the person, the log and the note are told.
fn the_mac_holds_the_second_run_back(mac: &Arc<Mac>, reason: &str, mend: impl Fn(&Mac)) {
    let world = World::new(2);
    let dir = world.dir.path().join("room");
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = places(&world, 2);
    config.room = Some(Room::at(&dir).with_signals(mac.clone()));
    let (planner, shared, done) = (Planner::default(), Arc::new(Wv::default()), Mutex::new(HashSet::new()));
    let (stage, waited_from) = (Mutex::new(0_u32), Mutex::new(0_usize));
    let told = format!("Taken. This waits for room on this Mac: {reason}.");
    let note = format!("waiting for room on this Mac: {reason}");
    let log = live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                say_run(w, 1, &done, 100);
                say_run(w, 2, &done, 200);
                if told_in(w, "msg_t2", &told) && w.agent_notes().iter().any(|said| said.contains(&note)) {
                    // The first run was never held back, though the Mac was already in the state that holds the second.
                    assert_eq!(shared.started(), [title(1)], "the first run starts whatever the Mac says; the second waits");
                    *waited_from.lock().unwrap() = tasks_asked(w);
                    *stage = 1;
                }
            }
            1 => {
                assert_eq!(shared.started(), [title(1)], "the second run stays held back while the Mac says no: {:?}", shared.trail());
                if tasks_asked(w) >= *waited_from.lock().unwrap() + 15 {
                    // The Mac is read again at every turn: it is fine now, and the second run starts.
                    mend(mac);
                    *stage = 2;
                }
            }
            2 => {
                if shared.started().len() == 2 {
                    shared.release(&title(1));
                    shared.release(&title(2));
                    *stage = 3;
                }
            }
            _ => return w.closed(1).is_some() && w.closed(2).is_some(),
        }
        false
    });
    let said: Vec<&String> = log.iter().filter(|line| line.contains("a run waits for room on this Mac")).collect();
    assert_eq!(said.len(), 1, "said once in the loop's log, not at every turn: {log:#?}");
    assert!(said[0].contains(reason), "{said:?}");
    assert_eq!(world.said_in("msg_t2").iter().filter(|said| said.starts_with("Taken. This waits for room")).count(), 1, "and told to the person once");
}

#[test]
fn runs_in_motion_a_start_beside_another_run_waits_while_the_memory_pressure_is_at_warning_and_says_so_and_the_first_run_does_not() {
    let mac = Mac::calm();
    mac.level.store(2, Ordering::SeqCst);
    the_mac_holds_the_second_run_back(&mac, "memory pressure is warning", |mac| mac.level.store(1, Ordering::SeqCst));
}

#[test]
fn runs_in_motion_a_start_beside_another_run_waits_while_the_free_disk_is_under_the_floor_and_says_so_and_the_first_run_does_not() {
    let mac = Mac::calm();
    mac.free_gb.store(10, Ordering::SeqCst);
    // The room's own floor is 40 GB unless its settings say another.
    the_mac_holds_the_second_run_back(&mac, "free disk is 10 GB, under the 40 GB floor", |mac| mac.free_gb.store(300, Ordering::SeqCst));
}

#[test]
fn runs_in_motion_a_run_in_motion_is_never_stopped_for_the_mac_and_a_critical_mac_holds_a_start_as_warning_does() {
    // Two runs go; the Mac turns bad afterwards: both go on (nothing is cancelled or rested) and a third is not started.
    let world = World::new(3);
    let dir = world.dir.path().join("room");
    std::fs::create_dir_all(&dir).unwrap();
    let mac = Mac::calm();
    let mut config = places(&world, 3);
    config.room = Some(Room::at(&dir).with_signals(mac.clone()));
    let (planner, shared, done) = (Planner::default(), Arc::new(Wv::default()), Mutex::new(HashSet::new()));
    let (stage, from) = (Mutex::new(0_u32), Mutex::new(0_usize));
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                say_run(w, 1, &done, 100);
                say_run(w, 2, &done, 200);
                if shared.started().len() == 2 {
                    mac.level.store(4, Ordering::SeqCst);
                    *stage = 1;
                }
            }
            1 => {
                say_run(w, 3, &done, 300);
                if told_in(w, "msg_t3", "Taken. This waits for room on this Mac: memory pressure is critical.") {
                    *from.lock().unwrap() = tasks_asked(w);
                    *stage = 2;
                }
            }
            2 => {
                assert_eq!(shared.started().len(), 2, "{:?}", shared.trail());
                assert_eq!(shared.trail().len(), 2, "the runs in motion were not stopped, rested or ended: {:?}", shared.trail());
                if tasks_asked(w) >= *from.lock().unwrap() + 10 {
                    for n in 1..=2 {
                        shared.release(&title(n));
                    }
                    mac.level.store(1, Ordering::SeqCst);
                    *stage = 3;
                }
            }
            3 => {
                if shared.has(&format!("start {}", title(3))) {
                    shared.release(&title(3));
                    *stage = 4;
                }
            }
            _ => return (1..=3).all(|n| w.closed(n).is_some()),
        }
        false
    });
}

#[test]
fn runs_in_motion_a_stop_of_one_task_stops_its_run_and_leaves_the_other_running() {
    let world = World::new(2);
    approved(&world, 1);
    approved(&world, 2);
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let mut config = world.holding();
    config.runs_at_once = 2;
    let (stage, from) = (Mutex::new(0_u32), Mutex::new(0_usize));
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                if shared.started().len() == 2 {
                    // A person presses Stop on the first task's run (the first to start is `run_w1`, for task 1).
                    let hold = serde_json::json!({ "seq": 3, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
                    let stop = serde_json::json!({ "run_id": "run_w1", "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 7 });
                    w.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
                    *stage = 1;
                }
            }
            1 => {
                if shared.has(&title_cancelled(1)) && w.closed(1).is_some() {
                    *from.lock().unwrap() = tasks_asked(w);
                    *stage = 2;
                }
            }
            2 => {
                assert!(!shared.has(&title_cancelled(2)) && !shared.has(&format!("end {}", title(2))), "the other run goes on: {:?}", shared.trail());
                assert!(w.closed(2).is_none(), "and its task stays open");
                if tasks_asked(w) >= *from.lock().unwrap() + 15 {
                    shared.release(&title(2));
                    *stage = 3;
                }
            }
            _ => return w.closed(2).is_some(),
        }
        false
    });
    assert_eq!(world.closed(1).map(|closed| closed.0).as_deref(), Some("cancelled"), "the stopped run's task was closed as stopped");
    assert!(world.closed(1).is_some_and(|closed| closed.1.starts_with("Stopped by @joan.")), "{:?}", world.closed(1));
    assert_eq!(world.closed(2).map(|closed| closed.0).as_deref(), Some("done"), "the other run ended on its own");
}

fn title_cancelled(n: usize) -> String {
    format!("cancelled {}", title(n))
}

#[test]
fn runs_in_motion_the_hold_rests_every_run_in_motion_and_both_are_kept_as_paused() {
    let world = World::new(2);
    approved(&world, 1);
    approved(&world, 2);
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let mut config = world.holding();
    config.runs_at_once = 2;
    world.hold(false, 3);
    let stage = Mutex::new(0_u32);
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                if shared.started().len() == 2 {
                    // Managed work is held: each run is asked to rest at its next boundary.
                    w.hold(true, 4);
                    *stage = 1;
                }
            }
            _ => {
                return (1..=2).all(|n| w.entry(n).and_then(|entry| entry.pause).is_some_and(|pause| pause.paused)) && shared.has(&format!("rested {}", title(1))) && shared.has(&format!("rested {}", title(2)));
            }
        }
        false
    });
    assert!(!shared.has(&format!("end {}", title(1))) && !shared.has(&format!("end {}", title(2))), "nothing ended: {:?}", shared.trail());
    for n in 1..=2 {
        assert!(w_closed_none(&world, n), "task {n} is paused, not closed");
    }
}

fn w_closed_none(world: &World, n: usize) -> bool {
    world.closed(n).is_none()
}

#[test]
fn runs_in_motion_a_drain_with_two_runs_in_motion_ends_only_after_both_and_starts_nothing() {
    let world = World::new(3);
    for n in 1..=3 {
        approved(&world, n);
    }
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let mut config = world.carrying();
    config.runs_at_once = 2;
    let build = make(&shared, world.dir.path().to_path_buf());
    // The test waits for STATES, never for time (every wait is bounded by the drain harness's own thirty seconds): each step is taken
    // when the loop has shown, on the agent, that it reached the one before.
    let stage = AtomicU32::new(0);
    let said = |w: &World, note: &str| w.agent_notes().iter().filter(|seen| *seen == note).count();
    let (log, was_cancelled) = drain_with(
        &world,
        &config,
        &planner,
        &build,
        &|| shared.trail(),
        |_| shared.started().len() == 2,
        |w| match stage.load(Ordering::SeqCst) {
            // The loop has been asked to drain and says so with both runs left: only then does the first run end.
            0 => {
                if said(w, "draining for a restart; 2 runs to finish") >= 1 {
                    shared.release(&title(1));
                    stage.store(1, Ordering::SeqCst);
                }
            }
            // The first has ended and the loop says one run is left: the second run now says something new about itself. A loop that is
            // still turning shows it on the agent; one that had left would not.
            1 => {
                if shared.has(&format!("end {}", title(1))) && said(w, "draining for a restart; 1 run to finish") >= 1 {
                    shared.pokes.lock().unwrap().insert(title(2));
                    stage.store(2, Ordering::SeqCst);
                }
            }
            // It said so again (a second note of the same words, after the poke): the loop kept turning with one run left. Only now does
            // the second run end.
            2 if said(w, "draining for a restart; 1 run to finish") >= 2 => {
                assert!(!shared.has(&format!("end {}", title(2))), "the second run was still in motion");
                shared.release(&title(2));
                stage.store(3, Ordering::SeqCst);
            }
            _ => {}
        },
    );
    assert!(!was_cancelled, "the loop left by itself");
    assert!(log.iter().any(|line| line.starts_with("asked to drain: 2 runs in motion")), "{log:#?}");
    assert_eq!(shared.started(), [title(1), title(2)], "nothing new was started: {:?}", shared.trail());
    assert!(shared.has(&format!("end {}", title(1))) && shared.has(&format!("end {}", title(2))), "the loop waited for both");
    assert!(world.closed(1).is_some() && world.closed(2).is_some(), "both ends were taken");
    assert!(world.carry(3).is_some_and(|carry| carry.approved), "the third plan stays approved for the next start");
    // The note counts the runs left to finish, and the loop kept turning after the first ended: it said so again when the second changed.
    let notes = world.agent_notes();
    assert!(notes.iter().any(|note| note == "draining for a restart; 2 runs to finish"), "{notes:?}");
    assert!(notes.iter().filter(|note| *note == "draining for a restart; 1 run to finish").count() >= 2, "{notes:?}");
}

#[test]
fn runs_in_motion_a_panic_on_the_loops_own_thread_still_asks_every_run_in_motion_to_stop() {
    let world = World::new(3);
    approved(&world, 1);
    approved(&world, 2);
    // A third request, not there yet: it is planned once both runs are in motion, and the planner panics on the loop's thread.
    world.set_task_state(3, "done");
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let config = places(&world, 2);
    let (cancel, safety_fired) = (CancelToken::new(), std::sync::atomic::AtomicBool::new(false));
    let build = make(&shared, world.dir.path().to_path_buf());
    let left = std::thread::scope(|scope| {
        let handle = scope.spawn(|| std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(&config, &|ask, _cancel| planner.plan(ask), &build, &|_line| {}, &cancel))));
        let began = Instant::now();
        while shared.started().len() < 2 && began.elapsed() < LIMIT {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(shared.started().len(), 2, "both runs are in motion: {:?}", shared.trail());
        *planner.during.lock().unwrap() = Some(Box::new(|| panic!("runs_in_motion test: the loop's own thread panics on purpose")));
        world.set_task_state(3, "created");
        // Nothing ends these runs but the guard: if it did not ask them to stop, this (after the limit) is what would, and the test says so.
        while !handle.is_finished() {
            if began.elapsed() > LIMIT && !safety_fired.swap(true, Ordering::SeqCst) {
                cancel.cancel();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.join().unwrap()
    });
    assert!(left.is_err(), "the panic ended the loop");
    assert!(!safety_fired.load(Ordering::SeqCst), "the runs were asked to stop by the loop's guard, not by the test: {:?}", shared.trail());
    assert!(shared.has(&title_cancelled(1)) && shared.has(&title_cancelled(2)), "every run in motion was asked to stop: {:?}", shared.trail());
}

#[test]
fn runs_in_motion_a_run_that_asks_a_person_rests_and_its_place_is_taken_by_the_next_plan() {
    let world = World::new(3);
    for n in 1..=3 {
        approved(&world, n);
    }
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let config = places(&world, 2);
    let stage = Mutex::new(0_u32);
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                if shared.started().len() == 2 {
                    assert!(!shared.has(&format!("start {}", title(3))), "the third waits for a place");
                    shared.asks.lock().unwrap().insert(title(1));
                    *stage = 1;
                }
            }
            1 => {
                if shared.has(&format!("start {}", title(3))) {
                    assert!(shared.has(&format!("rested on its question {}", title(1))), "the place was given up by the run that asked: {:?}", shared.trail());
                    for n in 2..=3 {
                        shared.release(&title(n));
                    }
                    *stage = 2;
                }
            }
            _ => return w.closed(2).is_some() && w.closed(3).is_some(),
        }
        false
    });
    let entry = world.entry(1).expect("the run at rest keeps its entry");
    assert!(entry.pause.as_ref().is_some_and(|pause| pause.paused && pause.asked.is_some()), "its question is kept: {:?}", entry.pause);
    assert!(world.closed(1).is_none(), "and its task is not closed");
}

#[test]
fn runs_in_motion_a_run_whose_thread_panics_frees_its_place_and_the_other_run_finishes() {
    let world = World::new(3);
    for n in 1..=3 {
        approved(&world, n);
    }
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let config = places(&world, 2);
    let stage = Mutex::new(0_u32);
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                if shared.started().len() == 2 {
                    shared.panics.lock().unwrap().insert(title(1));
                    *stage = 1;
                }
            }
            // Its place is free again: the third plan takes it while the second run goes on.
            1 => {
                if shared.has(&format!("start {}", title(3))) {
                    assert!(!shared.has(&format!("end {}", title(2))), "the other run was still going: {:?}", shared.trail());
                    for n in 2..=3 {
                        shared.release(&title(n));
                    }
                    *stage = 2;
                }
            }
            _ => return (1..=3).all(|n| w.closed(n).is_some()),
        }
        false
    });
    let closed = world.closed(1).expect("the panicked run's task was closed");
    assert_eq!(closed.0, "error", "{closed:?}");
    assert!(closed.1.contains("the run's thread panicked"), "{closed:?}");
    assert_eq!(world.closed(2).map(|closed| closed.0).as_deref(), Some("done"), "the other run finished");
    assert_eq!(world.closed(3).map(|closed| closed.0).as_deref(), Some("done"));
}

#[test]
fn runs_in_motion_the_screen_lists_the_runs_in_motion_the_approved_plan_that_waits_the_run_at_rest_and_the_plan_waiting_for_a_yes_in_that_order() {
    let world = World::new(5);
    // Task 5: a run at rest on a question nobody has answered yet.
    world.set_task_state(5, "working");
    world.set("q-9.json", r#"{"id":"apr_9","status":"pending","title":"Out of attempts","thread_root":"msg_t5","answer":null,"answered_by":null}"#);
    let repo = world.repo.clone();
    world
        .state()
        .update("task_5", |entry| {
            entry.run = Some("run_r".into());
            entry.carry = Some(Carry { goal: "Do 5".into(), repo: Some(repo), plan: Some(World::saved_plan(5, true)), approved: true, plan_no: 1, ..Carry::default() });
            let asked = RunAsk { put: true, approval: "apr_9".into(), title: "Out of attempts".into(), thread: "msg_t5".into(), channel: "chan_1".into(), ..RunAsk::default() };
            entry.pause = Some(Pause { run: "run_r".into(), paused: true, reported: true, said: true, asked: Some(asked), ..Pause::default() });
        })
        .unwrap();
    let (planner, shared, done) = (Planner::default(), Arc::new(Wv::default()), Mutex::new(HashSet::new()));
    let mut config = places(&world, 2);
    config.screen = Some(Duration::from_millis(40));
    let wanted = [
        "In motion, 2 of 2: mission for Do 1",
        "In motion, 2 of 2: mission for Do 2",
        "Approved, waits for a free place (2 runs are going, none before it): mission for Do 3",
        "At rest, waiting for an answer to \"Out of attempts\": mission for Do 5",
        "Waiting for a yes: mission for Do 4",
    ];
    live_wv(&world, &config, &planner, &shared, |w| {
        for n in 1..=3 {
            // Task 4 is planned and asked about, and nobody says yes.
            say_run(w, n, &done, 100 * n as u64);
        }
        let screen = std::fs::read_to_string(w.dir.path().join("screen.txt")).unwrap_or_default();
        wanted.iter().all(|line| screen.contains(line))
    });
    let screen = std::fs::read_to_string(world.dir.path().join("screen.txt")).unwrap();
    let at: Vec<usize> = wanted.iter().map(|line| screen.find(line).unwrap_or_else(|| panic!("`{line}` is not on the screen:\n{screen}"))).collect();
    assert!(at.windows(2).all(|pair| pair[0] < pair[1]), "in that order: {at:?}\n{screen}");
    let queue_lines = screen.lines().filter(|line| ["In motion, ", "Approved, ", "At rest, ", "Waiting for a yes"].iter().any(|label| line.starts_with(label))).count();
    assert_eq!(queue_lines, 5, "one line each:\n{screen}");
    assert!(queue_lines <= crate::server::queue::MOST_LINES, "the queue is at most twelve lines");
}

#[test]
fn runs_in_motion_with_one_place_the_screen_has_no_queue_and_the_run_has_no_heading() {
    let world = World::new(1);
    approved(&world, 1);
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let mut config = world.carrying();
    config.screen = Some(Duration::from_millis(40));
    live_wv(&world, &config, &planner, &shared, |w| {
        let screen = std::fs::read_to_string(w.dir.path().join("screen.txt")).unwrap_or_default();
        screen.contains("running task_1") && shared.started().len() == 1
    });
    let screen = std::fs::read_to_string(world.dir.path().join("screen.txt")).unwrap();
    assert!(!screen.contains("In motion,") && !screen.contains("run of task_1") && !screen.contains("Waiting for a yes"), "nothing of the queue with one place:\n{screen}");
}
