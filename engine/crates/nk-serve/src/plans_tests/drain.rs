//! A loop that can drain. Asked with a file beside the state file, it finishes what is in motion, starts nothing
//! new and leaves, returning from `serve` without having been cancelled.

use super::beside::{ONE, Shared, approved, live_beside, runner};
use super::*;
use crate::state::Pause;
use crate::{DrainAsked, ask_drain, drain_path};
use std::sync::atomic::{AtomicBool, Ordering};

/// Serves until `until` is true, then asks the loop to drain (writes its file) and calls `between` every 10 ms until `serve`
/// has returned on its own. Panics when the loop does not leave in time. Gives the log and whether the loop was cancelled.
fn drain_when(world: &World, config: &ServeConfig, planner: &Planner, shared: &Arc<Shared>, until: impl Fn(&World) -> bool, between: impl Fn(&World)) -> (Vec<String>, bool) {
    let dir = world.dir.path().to_path_buf();
    drain_with(world, config, planner, &|reporter, _gate| Ok(Arc::new(runner(shared, reporter, &dir)) as Arc<dyn MissionRunner>), &|| shared.trail(), until, between)
}

/// [`drain_when`] with any runner (`make` is given the run's reporter and gate, as `serve` gives them) and any trail to show when the
/// loop does not get where it should.
#[allow(clippy::type_complexity)]
pub(super) fn drain_with(
    world: &World,
    config: &ServeConfig,
    planner: &Planner,
    make: &(dyn Fn(Arc<dyn Reporter>, Arc<dyn HumanGate>) -> Outcome<Arc<dyn MissionRunner>> + Send + Sync),
    trail: &(dyn Fn() -> Vec<String> + Sync),
    until: impl Fn(&World) -> bool,
    between: impl Fn(&World),
) -> (Vec<String>, bool) {
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let was_cancelled = std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            serve(
                config,
                &|ask, _cancel| planner.plan(ask),
                make,
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        let started = Instant::now();
        let give_up = |what: &str| {
            cancel.cancel();
            panic!("{what}.\ntrail: {:#?}\nlog: {:#?}", trail(), log.lock().unwrap());
        };
        // The loop holds the lock beside its state file once it serves: a drain is asked of a loop that is there.
        while !(until(world) && matches!(crate::holder(&config.state_file), crate::Holder::Held(_))) {
            if started.elapsed() > Duration::from_secs(30) {
                give_up("the loop did not reach the point before the drain");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !matches!(ask_drain(&config.state_file), Ok(DrainAsked::Asked(_))) {
            give_up("a loop serves this state file, so a drain can be asked of it");
        }
        while !handle.is_finished() {
            if started.elapsed() > Duration::from_secs(30) {
                give_up("the loop did not leave after it was asked to drain");
            }
            between(world);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle.join().unwrap(), Ok(()));
        cancel.is_cancelled()
    });
    (log.into_inner().unwrap(), was_cancelled)
}

#[test]
fn a_drain_with_nothing_in_motion_leaves_at_the_next_turn_without_a_cancel_and_takes_its_file_away() {
    let world = World::new(0);
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    let config = world.carrying();
    let (_log, was_cancelled) = drain_when(&world, &config, &planner, &shared, |_| true, |_| {});
    assert!(!was_cancelled, "the loop left by itself: nothing cancelled it");
    assert!(!drain_path(&config.state_file).exists(), "the loop removes the request when it leaves");
}

#[test]
fn a_drain_starts_nothing_new_lets_the_run_end_closes_its_task_says_what_it_waits_for_and_then_leaves() {
    let world = World::new(3);
    approved(&world, 1);
    approved(&world, 2);
    // A request that arrives after the drain was asked (task 3): it is not planned.
    world.set_task_state(3, "done");
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    let config = world.carrying();
    let (noted_at, released) = (Mutex::new(None::<Instant>), AtomicBool::new(false));
    let (log, was_cancelled) = drain_when(
        &world,
        &config,
        &planner,
        &shared,
        |_| shared.has(&format!("start {ONE}")),
        |w| {
            let mut noted_at = noted_at.lock().unwrap();
            if noted_at.is_none() && w.agent_notes().iter().any(|note| note == "draining for a restart; 1 run to finish") {
                w.set_task_state(3, "created");
                *noted_at = Some(Instant::now());
            }
            // The loop turns a good few times with the run in motion before the run is let go.
            if noted_at.is_some_and(|at| at.elapsed() > Duration::from_millis(400)) && !released.swap(true, Ordering::SeqCst) {
                shared.release(ONE);
            }
        },
    );
    assert!(!was_cancelled, "the loop left by itself");
    assert_eq!(log.iter().filter(|line| line.starts_with("asked to drain")).count(), 1, "the request is seen and said once, not at every turn: {log:#?}");
    assert!(log.iter().any(|line| line.starts_with("asked to drain: 1 run in motion")), "{log:#?}");
    assert_eq!(shared.trail(), [format!("start {ONE}"), format!("end {ONE}")], "the run in motion ended, and no other run started");
    assert!(world.closed(1).is_some(), "the run's end was taken as usual: its task is closed");
    assert!(world.carry(2).is_some_and(|carry| carry.approved), "an approved plan stays approved");
    assert_eq!(planner.goals().len(), 0, "and nothing was planned: {:?}", planner.goals());
    assert!(!world.asks().iter().any(|ask| ask == "msg_t3"), "no question was put about the request that came after the drain");
    assert_eq!(world.entry(3).map(|entry| entry.carry.is_some()), None, "and nothing is kept of it");
    assert!(!drain_path(&config.state_file).exists());
}

/// The lead's break of `start_queued_runs`: a run that waits its turn (carried on at a start while another run was in motion) is left
/// on its list while the loop drains. A stop pressed for it meanwhile is not finished either (it is at the next start): that stop is
/// the one thing `start_queued_runs` would do for a queued run during a drain, because `carry_on` has a guard of its own.
#[test]
fn a_queued_run_is_left_as_it_is_while_the_loop_drains_and_a_stop_pressed_for_it_waits_for_the_next_start() {
    use super::queue::{Carried, config_with, left_with_run};
    let world = World::new(2);
    left_with_run(&world, 1, "run_1");
    left_with_run(&world, 2, "run_2");
    world.hold(false, 1);
    let carried = Arc::new(Carried::default());
    let config = config_with(&world, &carried, true);
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    let (stop_written_at, released) = (Mutex::new(None::<Instant>), AtomicBool::new(false));
    let (_log, was_cancelled) = drain_when(
        &world,
        &config,
        &planner,
        &shared,
        |_| carried.has("start run_1"),
        |w| {
            let mut at = stop_written_at.lock().unwrap();
            // The loop has seen the drain once it says so in the agent's note: every turn after that drains.
            if at.is_none() && w.agent_notes().iter().any(|note| note == "draining for a restart; 1 run to finish") {
                let hold = serde_json::json!({ "seq": 1, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
                let stop = serde_json::json!({ "run_id": "run_2", "task_id": "task_2", "by": "mem_joan", "by_username": "joan", "at": 7 });
                w.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
                *at = Some(Instant::now());
            }
            // The loop turns a good few times with the stop there before the run in motion is let go.
            if at.is_some_and(|at| at.elapsed() > Duration::from_millis(600)) && !released.swap(true, Ordering::SeqCst) {
                carried.release("run_1");
            }
        },
    );
    assert!(!was_cancelled, "the loop left by itself");
    assert_eq!(carried.trail(), ["start run_1", "end run_1"], "the run in motion ended and the queued run was not started: {:?}", carried.trail());
    assert!(world.closed(2).is_none(), "the stop pressed for the queued run was not finished during the drain: {:?}", world.closed(2));
    assert_eq!(world.entry(2).and_then(|entry| entry.run).as_deref(), Some("run_2"), "the queued run is still named in its entry for the next start");
}

// ---------------------------------------------------------------------------------------- each guard, on its own
//
// The loop that drains is asked from outside, at a moment the test cannot pin down, so a test through `serve` cannot show that a guard
// of a path that starts something holds when nothing else would stop it (a loop that leaves at the first turn with nothing in motion
// never reaches the guard). These tests build the loop's `Server` as `hold_seen.rs` does, write the drain request and let it see it, and
// then call the guarded path itself: with the loop draining, nothing starts, nothing is closed and nothing is written.

/// A task as Nanika lists it.
fn listed(n: usize, state: &str) -> crate::nika::Task {
    serde_json::from_value(serde_json::json!({
        "id": format!("task_{n}"), "channel_id": "chan_1", "thread_root": format!("msg_t{n}"), "source_message_id": format!("msg_t{n}"),
        "requested_by": "mem_joan", "title": format!("Task {n}"), "request": format!("Do {n}"), "state": state, "created_at": n
    }))
    .unwrap()
}

/// The loop's `Server`, asked to drain and having seen it, handed to `f`.
fn while_draining<T>(world: &World, f: impl FnOnce(&crate::server::Server) -> T) -> T {
    std::fs::write(drain_path(&world.holding().state_file), "1\n").unwrap();
    super::hold_seen::with_server(world, |server| {
        server.look_for_drain();
        assert!(server.draining(), "the loop has seen the request");
        f(server)
    })
}

#[test]
fn a_loop_that_drains_carries_no_run_on_not_even_one_a_restart_left_working() {
    let world = World::new(1);
    super::queue::left_with_run(&world, 1, "run_1");
    world.set_task_state(1, "working");
    let before = world.entry(1).unwrap();
    while_draining(&world, |server| {
        // `carry_on` itself (the way in for a restart's leftovers, the queue and a hold's release).
        assert_eq!(server.carry_on(&listed(1, "working"), &before).unwrap(), Some(false), "not now: it is left for the next start");
    });
    assert!(world.closed(1).is_none(), "nothing was closed");
    assert_eq!(world.entry(1), Some(before), "and nothing was written");
}

#[test]
fn a_loop_that_drains_does_not_close_what_a_restart_left_working_it_is_for_the_next_start() {
    // No run, no plan: the start's recovery would close this task as interrupted (`recover`), at the first turn of a loop that serves.
    let world = World::new(1);
    world.set_task_state(1, "working");
    while_draining(&world, |server| {
        let mut recovered = false;
        server.tick(&mut recovered).unwrap();
        assert!(!recovered, "the recovery of a start did not run");
    });
    assert!(world.closed(1).is_none(), "the task was not marked error: {:?}", world.closed(1));
}

#[test]
fn a_loop_that_drains_neither_makes_nor_asks_a_plan_for_a_task_that_has_a_carry() {
    // A request that was sorted and has a carry but no plan yet: `advance` would make the plan (and ask about it).
    let world = World::new(1);
    world.seed(1, Carry::default());
    world.set_task_state(1, "working");
    let before = world.entry(1).unwrap();
    while_draining(&world, |server| {
        let step = server.advance(&listed(1, "working"), false).unwrap();
        assert_eq!(format!("{step:?}"), "Idle", "nothing was done");
    });
    assert!(world.closed(1).is_none() && world.asks().is_empty(), "no plan was asked about, nothing was closed");
    assert_eq!(world.entry(1), Some(before), "and nothing was written");
}

#[test]
fn a_loop_that_drains_plans_no_request_that_was_sorted_while_no_place_was_free() {
    // `created` in Nanika, sorted as work and kept: a loop that serves plans it from what the sorting found when a place is free.
    let world = World::new(1);
    world.state().update("task_1", |entry| entry.sorted = Some(crate::state::Sorted { goal: "Do 1".into(), ..Default::default() })).unwrap();
    let before = world.entry(1).unwrap();
    while_draining(&world, |server| {
        let mut recovered = true;
        server.tick(&mut recovered).unwrap();
    });
    assert!(world.closed(1).is_none() && world.asks().is_empty(), "it was not planned or asked about");
    assert_eq!(world.entry(1), Some(before), "and its entry is as it was");
}

#[test]
fn a_loop_that_drains_does_not_resume_a_run_the_hold_paused() {
    let world = World::new(1);
    world.set_task_state(1, "working");
    world
        .state()
        .update("task_1", |entry| {
            entry.run = Some("run_p".into());
            entry.pause = Some(Pause { run: "run_p".into(), paused: true, seq: 2, changes: 1, reported: true, said: true, ..Pause::default() });
        })
        .unwrap();
    let before = world.entry(1).unwrap();
    while_draining(&world, |server| {
        assert!(!server.resume_paused(&listed(1, "working"), &before).unwrap(), "nothing was resumed");
    });
    assert_eq!(world.entry(1), Some(before), "the run is left paused, as it was written");
}

#[test]
fn a_loop_that_drains_does_not_carry_on_a_run_at_rest_even_when_its_question_was_answered() {
    let world = World::new(1);
    world.set_task_state(1, "working");
    let asked = crate::state::RunAsk {
        approval: "apr_1".into(),
        put: true,
        title: "Phase build has reached the budget".into(),
        options: vec!["keep going".into(), "stop".into()],
        answer: Some(crate::state::RestAnswer { answer: "keep going".into(), by: "joan".into(), at: 5 }),
        ..Default::default()
    };
    world
        .state()
        .update("task_1", |entry| {
            entry.run = Some("run_p".into());
            entry.pause = Some(Pause { run: "run_p".into(), paused: true, seq: 2, changes: 1, reported: true, said: true, asked: Some(asked), ..Pause::default() });
        })
        .unwrap();
    let before = world.entry(1).unwrap();
    while_draining(&world, |server| {
        assert!(!server.carry_on_rest(&listed(1, "working"), &before).unwrap(), "the run was not carried on");
    });
    assert_eq!(world.entry(1), Some(before), "its answer is still kept for the next start");
}

#[test]
fn a_run_at_rest_does_not_hold_the_drain_and_is_left_as_it_is() {
    let world = World::new(1);
    world.set_task_state(1, "working");
    world
        .state()
        .update("task_1", |entry| {
            entry.run = Some("run_p".into());
            entry.pause = Some(Pause { run: "run_p".into(), paused: true, seq: 2, changes: 1, reported: true, said: true, ..Pause::default() });
        })
        .unwrap();
    world.hold(true, 3);
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    let config = world.holding();
    let (_log, was_cancelled) = drain_when(&world, &config, &planner, &shared, |_| true, |_| {});
    assert!(!was_cancelled);
    let entry = world.entry(1).unwrap();
    assert_eq!(entry.run.as_deref(), Some("run_p"), "the run is left for the next start");
    assert!(entry.pause.as_ref().is_some_and(|pause| pause.paused), "still at rest");
    assert!(shared.trail().is_empty(), "nothing was started");
}

#[test]
fn a_stale_drain_file_at_start_is_removed_and_said_and_the_loop_serves_as_usual() {
    let world = World::new(1);
    let config = world.carrying();
    std::fs::write(drain_path(&config.state_file), "1\n").unwrap();
    let (planner, shared) = (Planner::default(), Arc::new(Shared::default()));
    // The request is asked about: a loop that drained would have planned nothing.
    let log = live_beside(&world, &config, &planner, &shared, |w| w.asks().len() == 1);
    assert!(log.iter().any(|line| line.contains("removed a request to drain")), "{log:#?}");
    assert!(!drain_path(&config.state_file).exists());
    assert_eq!(planner.goals(), ["Do 1"], "it served as usual and planned the request");
}

#[test]
fn asking_a_state_no_loop_serves_writes_nothing_and_says_so_and_one_state_has_one_drain_file() {
    let world = World::new(0);
    let config = world.carrying();
    assert_eq!(ask_drain(&config.state_file), Ok(DrainAsked::NoLoop));
    assert!(!drain_path(&config.state_file).exists(), "a file left for a loop that starts later would drain it");
    // The same state file spelled two ways is one file.
    let dir = config.state_file.parent().unwrap();
    let other = dir.join("..").join(dir.file_name().unwrap()).join(config.state_file.file_name().unwrap());
    assert_eq!(drain_path(&other), drain_path(&config.state_file));
}
