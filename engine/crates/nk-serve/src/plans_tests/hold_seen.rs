//! `say_hold` is called from two threads (the loop's, and the watcher's report thread).
//! One caller sends at a time, and the count is read again under the lock, so the last count Nanika is given is the
//! current one. These tests build the loop's `Server` themselves, to call it from two threads of their own.

use super::*;
use crate::nika::Nika;
use crate::screen::Screen;
use crate::server::{HoldState, Motion, Server, StopState};
use nk_nika::NikaCli;
use std::sync::atomic::AtomicBool;

/// The counts Nanika was given by `nika hold seen`, in the order the calls finished.
fn told_counts(world: &World) -> Vec<u32> {
    std::fs::read_to_string(world.dir.path().join("seen.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_whitespace().skip_while(|word| *word != "--active").nth(1).and_then(|n| n.parse().ok()))
        .collect()
}

/// Waits until the fake `nika` has taken the flag that makes its next `hold seen` slow, that is, until the slow call is
/// under way (a fixed pause is not enough on a busy machine: starting the fake can take longer than the pause).
fn wait_until_slow_call_began(world: &World) {
    let started = Instant::now();
    while !world.dir.path().join("seen-slow.used").exists() {
        assert!(started.elapsed() < crate::fakenika::LONG, "the slow call never began");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The loop's parts, made the way `serve` makes them, without its threads.
pub(super) fn with_server<T>(world: &World, f: impl FnOnce(&Server) -> T) -> T {
    let config = world.holding();
    let state = Arc::new(StateFile::open(&config.state_file).unwrap());
    let cli = NikaCli::new(config.nika_program.clone(), config.server.clone(), config.token.clone(), config.command_timeout);
    let nika = Nika { cli, retries: config.retries, pause: config.retry_pause, cancel: CancelToken::new() };
    let (motion, _workers) = Motion::new(1);
    let (plan, runner, log) = (
        |_: &PlanAsk, _: &CancelToken| -> Outcome<Plan> { Err(Fault::invalid("no plan")) },
        |_: Arc<dyn Reporter>, _: Arc<dyn HumanGate>| -> Outcome<Arc<dyn MissionRunner>> { Err(Fault::invalid("no runner")) },
        |_: &str| {},
    );
    let server = Server {
        config: &config,
        nika,
        plan: &plan,
        runner: &runner,
        state,
        log: &log,
        screen: Arc::new(Screen::new(None)),
        no_approval_id: AtomicBool::new(false),
        places: Mutex::new(Default::default()),
        planned: Mutex::new(Default::default()),
        no_mac: Mutex::new(None),
        waiting: Mutex::new(Default::default()),
        no_sync: AtomicBool::new(false),
        flagged: AtomicBool::new(false),
        no_clear: AtomicBool::new(false),
        stop: StopState::default(),
        hold: HoldState::default(),
        agent_told: Mutex::new(None),
        unchecked: Mutex::new(Default::default()),
        ask_run: std::sync::OnceLock::new(),
        motion,
        fresh_yes: Mutex::new(Default::default()),
        drain: crate::server::DrainState::new(crate::world::drain_path(&config.state_file)),
    };
    f(&server)
}

#[test]
fn two_callers_with_different_counts_leave_nika_told_the_current_count_even_when_the_first_call_is_slow() {
    let world = World::new(0);
    world.hold(false, 3);
    with_server(&world, |server| {
        server.read_hold_for_turn();
        // Reading the hold tells Nanika the count (0) once; the next call, the first caller's, is the slow one.
        world.set("seen-slow", "");
        std::thread::scope(|scope| {
            // The first caller's step makes the count 1 and its call is slow; the second makes it 2 meanwhile.
            scope.spawn(|| server.step_begin());
            wait_until_slow_call_began(&world);
            scope.spawn(|| server.step_begin());
        });
    });
    let told = told_counts(&world);
    assert!(!told.is_empty(), "Nanika was told something");
    assert_eq!(told.last(), Some(&2), "the last count Nanika was given is the current one: {told:?}");
}

#[test]
fn the_report_thread_does_not_wait_for_a_hold_seen_call_of_the_loop_and_keeps_its_report_due() {
    let world = World::new(0);
    world.hold(false, 3);
    with_server(&world, |server| {
        server.read_hold_for_turn();
        // The loop's thread is in a slow `hold seen` call (its step count just changed).
        world.set("seen-slow", "");
        let done = AtomicBool::new(false);
        let cancel = CancelToken::new();
        let read_now = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| server.step_begin());
            wait_until_slow_call_began(&world);
            // The watcher read a hold: the report is due. The run ends meanwhile (`done`): the report thread must end
            // with it, not wait for the loop's call.
            server.hold.report_due.store(true, std::sync::atomic::Ordering::SeqCst);
            let reporter = scope.spawn(|| server.report_loop(&cancel, &done, &read_now));
            std::thread::sleep(Duration::from_millis(100));
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            let ended = Instant::now();
            reporter.join().unwrap();
            assert!(ended.elapsed() < Duration::from_millis(250), "the report thread waited {:?} for the loop's call", ended.elapsed());
            assert!(server.hold.report_due.load(std::sync::atomic::Ordering::SeqCst), "the report is still due: it is tried again at the next turn");
        });
    });
}
