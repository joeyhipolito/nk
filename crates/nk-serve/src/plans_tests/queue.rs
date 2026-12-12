//! The runs that wait their turn. A run carried on at a start while another is in
//! motion waits on a list kept in memory; these tests seed tasks that were left with a run (as a loop that went
//! down leaves them) and give the loop a `resume` that holds each run in motion until a test lets it go.

use super::*;
use std::collections::{HashMap, HashSet};
use super::open_question;

/// What the fake `resume` does: it keeps a trail, holds each run until it is released (or asked to stop), and
/// counts how many times each run was carried on.
#[derive(Default)]
pub(super) struct Carried {
    /// "start <run>", "end <run>", "stopped <run>" (finished as stopped at once, with no worker), in order.
    trail: Mutex<Vec<String>>,
    released: Mutex<HashSet<String>>,
    calls: Mutex<HashMap<String, u32>>,
}

impl Carried {
    pub(super) fn release(&self, run: &str) {
        self.released.lock().unwrap().insert(run.to_string());
    }
    pub(super) fn trail(&self) -> Vec<String> {
        self.trail.lock().unwrap().clone()
    }
    pub(super) fn has(&self, line: &str) -> bool {
        self.trail().iter().any(|seen| seen == line)
    }
    fn calls_of(&self, run: &str) -> u32 {
        self.calls.lock().unwrap().get(run).copied().unwrap_or(0)
    }
}

/// A config that carries tasks on (and reads the hold, when `holding`), with the fake `resume` above.
pub(super) fn config_with(world: &World, carried: &Arc<Carried>, holding: bool) -> ServeConfig {
    let mut config = if holding { world.holding() } else { world.carrying() };
    let (carried, dir) = (Arc::clone(carried), world.dir.path().to_path_buf());
    config.resume = Some(Arc::new(move |run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, history: Arc<HistoryFn>, cancel: &CancelToken| {
        *carried.calls.lock().unwrap().entry(run.to_string()).or_insert(0) += 1;
        // The engine gives the loop the run's log once it has read it; a stopped run is cancelled then.
        history(&[]);
        let log_path = dir.join(format!("{run}-log.jsonl"));
        if cancel.is_cancelled() {
            carried.trail.lock().unwrap().push(format!("stopped {run}"));
            return Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Cancelled, duration_ms: 1, cost_usd: None, attempts: 0, log_path });
        }
        carried.trail.lock().unwrap().push(format!("start {run}"));
        loop {
            if carried.released.lock().unwrap().contains(run) {
                carried.trail.lock().unwrap().push(format!("end {run}"));
                return Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Accepted, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path });
            }
            if cancel.is_cancelled() {
                carried.trail.lock().unwrap().push(format!("cancelled {run}"));
                return Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Cancelled, duration_ms: 1, cost_usd: None, attempts: 1, log_path });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }));
    config
}

/// What a loop that went down leaves for `task_n`: it was working, and its run was named `run`.
pub(super) fn left_with_run(world: &World, n: usize, run: &str) {
    world.seed(n, Carry::default());
    world.state().update(&format!("task_{n}"), |entry| entry.run = Some(run.into())).unwrap();
}

/// A loop over `config`, with a runner that is never used (every run here is carried on). Ends when `until` is true.
pub(super) fn live_carried(world: &World, config: &ServeConfig, until: impl Fn(&World) -> bool) -> Vec<String> {
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(world, config, &planner, &ran, until)
}

/// True once the loop has listed its tasks `n` more times than when this was first asked (a count of turns, not of
/// time).
pub(super) fn after_turns(world: &World, since: &Mutex<Option<usize>>, n: usize) -> bool {
    let now = world.calls_of("tasks").len();
    now >= *since.lock().unwrap().get_or_insert(now) + n
}

#[test]
fn runs_that_wait_their_turn_are_carried_on_one_at_a_time_in_the_order_their_tasks_were_asked_for() {
    let world = World::new(3);
    for n in 1..=3 {
        left_with_run(&world, n, &format!("run_{n}"));
    }
    let carried = Arc::new(Carried::default());
    live_carried(&world, &config_with(&world, &carried, false), |w| {
        // Each run is let go only when it is the one in motion, so the trail shows the order they were taken in.
        for n in 1..=3 {
            if carried.has(&format!("start run_{n}")) {
                carried.release(&format!("run_{n}"));
            }
        }
        (1..=3).all(|n| w.closed(n).is_some())
    });
    assert_eq!(carried.trail(), ["start run_1", "end run_1", "start run_2", "end run_2", "start run_3", "end run_3"], "one at a time, by when the task was asked for");
}

#[test]
fn a_queued_run_whose_carry_on_is_refused_because_the_hold_cannot_be_read_is_started_once_it_can() {
    let world = World::new(2);
    left_with_run(&world, 1, "run_1");
    left_with_run(&world, 2, "run_2");
    world.hold(false, 1);
    let carried = Arc::new(Carried::default());
    let step = Mutex::new(0u8);
    live_carried(&world, &config_with(&world, &carried, true), |w| {
        let mut step = step.lock().unwrap();
        match *step {
            // Run 1 is in motion and run 2 waits: the hold can no longer be read, and run 1 ends.
            0 if carried.has("start run_1") => {
                w.flag("control-down", true);
                carried.release("run_1");
                *step = 1;
            }
            // Run 2 was refused (nothing starts while the hold cannot be read); give the loop a few turns, then
            // let the hold be read again.
            1 if carried.has("end run_1") => {
                *step = 2;
                std::thread::sleep(Duration::from_millis(400));
                assert!(!carried.has("start run_2"), "nothing starts while the hold cannot be read");
                w.flag("control-down", false);
            }
            2 if carried.has("start run_2") => {
                carried.release("run_2");
                *step = 3;
            }
            _ => {}
        }
        w.closed(1).is_some() && w.closed(2).is_some()
    });
    assert_eq!(carried.calls_of("run_2"), 1, "started once, when the hold could be read");
}

#[test]
fn a_queued_run_that_was_started_another_way_is_not_carried_on_a_second_time_after_it_ended() {
    let world = World::new(2);
    left_with_run(&world, 1, "run_1");
    left_with_run(&world, 2, "run_2");
    // Task 2's next step waited for the hold once: `take_up_held` carries it on the turn run 1 ends, before the
    // list does.
    world.state().update("task_2", |entry| entry.held = true).unwrap();
    world.hold(false, 1);
    let carried = Arc::new(Carried::default());
    let step = Mutex::new(0u8);
    let quiet = Mutex::new(None);
    live_carried(&world, &config_with(&world, &carried, true), |w| {
        let mut step = step.lock().unwrap();
        match *step {
            0 if carried.has("start run_1") => {
                // Nanika cannot take the closing of a task: it stays listed as working after its run ended.
                w.flag("task-down", true);
                carried.release("run_1");
                *step = 1;
            }
            1 if carried.has("start run_2") => {
                carried.release("run_2");
                *step = 2;
            }
            _ => {}
        }
        // Many turns after run 2 ended, with Nanika still listing its task working.
        *step == 2 && carried.has("end run_2") && after_turns(w, &quiet, 30)
    });
    assert_eq!(carried.calls_of("run_2"), 1, "carried on once, however it was started: {:?}", carried.trail());
    assert_eq!(carried.calls_of("run_1"), 1);
}

#[test]
fn a_queued_run_whose_task_has_a_closing_or_no_run_in_its_entry_is_dropped_from_the_list_and_nothing_is_started() {
    let world = World::new(2);
    left_with_run(&world, 1, "run_1");
    left_with_run(&world, 2, "run_2");
    let carried = Arc::new(Carried::default());
    let step = Mutex::new(0u8);
    let quiet = Mutex::new(None);
    live_carried(&world, &config_with(&world, &carried, false), |w| {
        let mut step = step.lock().unwrap();
        if *step == 0 && carried.has("start run_1") {
            // While task 2 waits, its entry becomes a closing that Nanika could not take yet (its run is over).
            w.state().update("task_2", |entry| entry.closing = Some(crate::state::Closing { state: "done".into(), result: "Run accepted.".into() })).unwrap();
            w.flag("task-down", true);
            carried.release("run_1");
            *step = 1;
        }
        *step == 1 && carried.has("end run_1") && after_turns(w, &quiet, 30)
    });
    assert_eq!(carried.calls_of("run_2"), 0, "a task with a closing is not carried on: {:?}", carried.trail());
}

#[test]
fn a_stop_pressed_for_a_run_that_waits_its_turn_is_finished_on_the_next_turn_while_another_run_is_in_motion() {
    let world = World::new(2);
    left_with_run(&world, 1, "run_1");
    left_with_run(&world, 2, "run_2");
    world.hold(false, 1);
    let carried = Arc::new(Carried::default());
    let stopped = Mutex::new(false);
    live_carried(&world, &config_with(&world, &carried, true), |w| {
        let mut stopped = stopped.lock().unwrap();
        if !*stopped && carried.has("start run_1") {
            *stopped = true;
            let hold = serde_json::json!({ "seq": 1, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
            let stop = serde_json::json!({ "run_id": "run_2", "task_id": "task_2", "by": "mem_joan", "by_username": "joan", "at": 7 });
            w.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
        }
        w.closed(2).is_some()
    });
    assert_eq!(world.closed(2).map(|closed| closed.0).as_deref(), Some("cancelled"), "the waiting run was ended as stopped");
    // Run 1 was still in motion when run 2 was finished as stopped (it is ended only when the loop is stopped, after);
    // run 2 was never started as a run.
    assert_eq!(carried.trail()[..2], ["start run_1", "stopped run_2"], "{:?}", carried.trail());
    assert!(!carried.has("start run_2"));
}

#[test]
fn the_watcher_does_not_say_a_loop_does_not_hold_a_run_it_holds_in_its_list() {
    let world = World::new(2);
    left_with_run(&world, 1, "run_1");
    left_with_run(&world, 2, "run_2");
    world.hold(false, 1);
    let carried = Arc::new(Carried::default());
    let told: Mutex<Option<Instant>> = Mutex::new(None);
    // The loop turns slowly while the watcher asks every 30 ms: the watcher sees the stop many times before the loop
    // has finished the run that waits.
    let mut config = config_with(&world, &carried, true);
    config.poll_interval = Duration::from_millis(400);
    let log = live_carried(&world, &config, |w| {
        let mut told = told.lock().unwrap();
        if told.is_none() && carried.has("start run_1") {
            *told = Some(Instant::now());
            let hold = serde_json::json!({ "seq": 1, "on": false, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
            // A stop for a run that is not this one's, with a task the loop does hold on its list.
            let stop = serde_json::json!({ "run_id": "run_2", "task_id": "task_2", "by": "mem_joan", "by_username": "joan", "at": 7 });
            w.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
        }
        // Long enough for the watcher (30 ms) to have read it many times; then the runs are let go.
        if told.is_some_and(|at| at.elapsed() > Duration::from_millis(600)) {
            carried.release("run_1");
            carried.release("run_2");
        }
        w.closed(1).is_some() && w.closed(2).is_some()
    });
    // Once the loop has finished the run and closed its task it does not hold it any more (and the fake keeps
    // listing the stop): what must not be said is that it does not hold a run it held.
    let closed_at = log.iter().position(|line| line.starts_with("closing task_2")).unwrap_or(log.len());
    assert!(!log[..closed_at].iter().any(|line| line.contains("does not hold it")), "{log:#?}");
}

#[test]
fn a_second_crash_with_two_runs_on_the_list_carries_both_on_at_the_next_start_one_at_a_time() {
    let world = World::new(3);
    for n in 1..=3 {
        left_with_run(&world, n, &format!("run_{n}"));
    }
    let carried = Arc::new(Carried::default());
    // The first loop: run 1 is in motion, runs 2 and 3 wait; the loop is stopped there.
    live_carried(&world, &config_with(&world, &carried, false), |_| carried.has("start run_1"));
    assert!(carried.has("cancelled run_1"), "{:?}", carried.trail());
    assert_eq!((carried.calls_of("run_2"), carried.calls_of("run_3")), (0, 0), "nothing else was started");
    // The next start carries all three on again, in order, one at a time.
    carried.trail.lock().unwrap().clear();
    live_carried(&world, &config_with(&world, &carried, false), |w| {
        for n in 1..=3 {
            if carried.has(&format!("start run_{n}")) {
                carried.release(&format!("run_{n}"));
            }
        }
        (1..=3).all(|n| w.closed(n).is_some())
    });
    assert_eq!(carried.trail(), ["start run_1", "end run_1", "start run_2", "end run_2", "start run_3", "end run_3"]);
}

#[test]
fn a_restart_does_not_say_a_second_time_that_a_yes_waits() {
    let world = World::new(2);
    left_with_run(&world, 1, "run_1");
    let carried = Arc::new(Carried::default());
    let done = Mutex::new(HashSet::new());
    let taken = |w: &World| w.said_in("msg_t2").iter().filter(|line| line.starts_with("Taken.")).count();
    // The first loop: run 1 is carried on and in motion; task 2 is planned and asked about, and its `run` is taken
    // while run 1 goes on: said once. Then the loop is stopped.
    live_carried(&world, &config_with(&world, &carried, false), |w| {
        if carried.has("start run_1") && open_question(w, 2).is_some() {
            super::beside::say_run(w, 2, &done, 100);
        }
        carried.has("start run_1") && taken(w) == 1
    });
    // The next start carries run 1 on again and finds the same approved plan waiting: nothing is said again.
    let quiet = Mutex::new(None);
    live_carried(&world, &config_with(&world, &carried, false), |w| carried.trail().iter().filter(|line| *line == "start run_1").count() == 2 && after_turns(w, &quiet, 20));
    assert_eq!(taken(&world), 1, "said once, not again after a restart: {:#?}", world.said_in("msg_t2"));
}

#[test]
fn the_count_before_a_yes_that_waits_includes_the_runs_on_the_waiting_list() {
    let world = World::new(3);
    // Run 1 is in motion and run 2 waits its turn (both were left by a loop that went down); plan 3 is asked about
    // and its `run` is taken meanwhile: both go before it.
    left_with_run(&world, 1, "run_1");
    left_with_run(&world, 2, "run_2");
    let carried = Arc::new(Carried::default());
    let done = Mutex::new(HashSet::new());
    live_carried(&world, &config_with(&world, &carried, false), |w| {
        if carried.has("start run_1") && open_question(w, 3).is_some() {
            super::beside::say_run(w, 3, &done, 100);
        }
        w.said_in("msg_t3").iter().any(|line| line.starts_with("Taken."))
    });
    let taken: Vec<String> = world.said_in("msg_t3").into_iter().filter(|line| line.starts_with("Taken.")).collect();
    assert_eq!(taken, ["Taken. This runs after the run that is going now and 1 approved plan before it."], "the run that waits its turn goes first, so this does not run next");
}

#[test]
fn a_plan_approved_before_a_restart_is_never_told_it_runs_next_because_a_run_happened_to_start() {
    let world = World::new(2);
    // Run 1 is carried on and in motion; plan 2 was approved by a loop that went down: nobody is told anything now.
    left_with_run(&world, 1, "run_1");
    world.seed(2, Carry { plan: Some(World::saved_plan(2, true)), approved: true, approved_at: 5, plan_no: 1, ..Carry::default() });
    let carried = Arc::new(Carried::default());
    let quiet = Mutex::new(None);
    live_carried(&world, &config_with(&world, &carried, false), |w| carried.has("start run_1") && after_turns(w, &quiet, 30));
    let said: Vec<String> = world.said_in("msg_t2");
    assert!(said.iter().all(|line| !line.starts_with("Taken.")), "{said:#?}");
}

#[test]
fn a_queued_run_started_another_way_whose_entry_after_its_run_names_it_with_no_closing_and_no_delivery_is_not_carried_on_again() {
    // The two ways the review names (a patch delivery under a hold; a failed `mark blocked` that leaves no closing)
    // both leave an entry that still names its run, and Nanika still lists the task working. Here the entry is made so
    // after the run: only the removal in `begin_run` keeps the task off the list.
    let world = World::new(2);
    left_with_run(&world, 1, "run_1");
    left_with_run(&world, 2, "run_2");
    // Task 2's next step waited for the hold once: `take_up_held` carries it on the turn run 1 ends, before the list does.
    world.state().update("task_2", |entry| entry.held = true).unwrap();
    world.hold(false, 1);
    let carried = Arc::new(Carried::default());
    let step = Mutex::new(0u8);
    let quiet = Mutex::new(None);
    live_carried(&world, &config_with(&world, &carried, true), |w| {
        let mut step = step.lock().unwrap();
        match *step {
            0 if carried.has("start run_1") => {
                // Nanika cannot take a closing: the task stays listed as working after its run ended.
                w.flag("task-down", true);
                carried.release("run_1");
                *step = 1;
            }
            1 if carried.has("start run_2") => {
                carried.release("run_2");
                *step = 2;
            }
            // Run 2 ended and the loop wrote its closing; the entry is made to name the run with no closing.
            2 if carried.has("end run_2") && w.entry(2).is_some_and(|entry| entry.closing.is_some()) => {
                w.state().update("task_2", |entry| entry.closing = None).unwrap();
                *step = 3;
            }
            _ => {}
        }
        *step == 3 && after_turns(w, &quiet, 30)
    });
    assert_eq!(carried.calls_of("run_2"), 1, "carried on once: {:?}", carried.trail());
}
