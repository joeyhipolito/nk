//! Round 6 of `nk-context` (the fifth outside review):
//!
//! - item 1: a run that is carried on after a restart is given the means to teach its task's Nanika link
//!   what the run's log already holds, and the place then reaches Nanika whole;
//! - item 3: when feedback or a new plan replaces a saved plan, the plan and the start it named are
//!   cleared in one write of the state file, and a start that cannot be written down stops the
//!   planning with the fault said in the thread.
//!
//! Round 7's tests (a write of the new plan or of the feedback that fails is said in the thread)
//! are in `round7.rs`, read from here.

use super::*;
use crate::state::{Carry, SavedPlan, StateFile};
use nk_core::Fault;

#[path = "round7.rs"]
mod round7;

type Planner = dyn Fn(&PlanAsk, &CancelToken) -> Outcome<Plan> + Send + Sync;

/// Runs the loop like [`drive`], with the planner and the result left to the test: the loop's own
/// result is returned (a state file that cannot be written ends it with an `Err`).
fn drive_with(world: &World, mut config: ServeConfig, seen: &Seen, plan: &Planner, done: impl Fn(&World) -> bool) -> Outcome<()> {
    let cancel = CancelToken::new();
    let log_dir = world.dir.path().to_path_buf();
    let starts = world.head.clone();
    let builder = {
        let (seen, log_dir, starts) = (seen.clone(), log_dir.clone(), starts.clone());
        Arc::new(move |reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, place: &RunPlace| -> Outcome<Arc<dyn MissionRunner>> {
            seen.places.lock().unwrap().push(place.clone());
            let runner: Arc<dyn MissionRunner> = Arc::new(FakeRunner { seen: seen.clone(), place: place.clone(), reporter, log_dir: log_dir.clone(), starts_at: starts.clone() });
            Ok(runner)
        })
    };
    config.placed_runner = Some(builder);
    std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            serve(
                &config,
                plan,
                &|reporter, _gate| {
                    let runner: Arc<dyn MissionRunner> =
                        Arc::new(FakeRunner { seen: seen.clone(), place: RunPlace::default(), reporter, log_dir: log_dir.clone(), starts_at: starts.clone() });
                    Ok(runner)
                },
                &|_line| {},
                &cancel,
            )
        });
        let started = Instant::now();
        while !done(world) {
            if started.elapsed() > Duration::from_secs(30) {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point within 30 seconds. calls: {:#?}", world.calls());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap()
    })
}

fn carried_on() -> Arc<crate::ResumeFn> {
    Arc::new(|_run, _reporter, _gate, _history, _cancel| Err(Fault::invalid("not used")))
}

// ------------------------------------------------------------ item 3: one write, and a failure stops

#[test]
fn feedback_clears_the_plan_and_the_start_it_named_in_the_same_write_so_the_revised_plan_starts_with_neither() {
    let world = World::new();
    // The first plan is shown (its start is written down), a person answers with feedback, and the
    // revised plan is made. At the moment the planner is asked for it the state file is read: the
    // spent plan and its start must both be gone, never the start alone left behind.
    world.set("answers", "make it smaller\nrun\n");
    let mut config = world.config();
    config.resume = Some(carried_on());
    let state_path = world.dir.path().join("serve-state.json");
    let seen_by_the_planner: Arc<Mutex<Vec<(bool, Option<String>)>>> = Arc::default();
    let observed = Arc::clone(&seen_by_the_planner);
    let asked = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&asked);
    let plan: Box<Planner> = Box::new(move |_ask, _cancel| {
        counted.fetch_add(1, Ordering::SeqCst);
        let carry = StateFile::open(&state_path).unwrap().get("task_1").unwrap().and_then(|entry| entry.carry);
        observed.lock().unwrap().push((carry.as_ref().is_some_and(|c| c.plan.is_some()), carry.and_then(|c| c.plan_start)));
        planned()
    });
    let seen = Seen::default();
    let result = drive_with(&world, config, &seen, plan.as_ref(), closed_and_idle);
    assert_eq!(result, Ok(()));
    assert_eq!(asked.load(Ordering::SeqCst), 2, "the first plan, and the revised one");
    let observed = seen_by_the_planner.lock().unwrap().clone();
    assert_eq!(observed[0], (false, None), "before the first plan there is nothing");
    assert_eq!(observed[1], (false, None), "when the revised plan is asked for, the spent plan and its start are both gone: {observed:?}");
    assert!(world.sends().iter().any(|s| s.starts_with("The revised plan for ")), "{:?}", world.sends());
}

#[test]
fn a_start_that_cannot_be_written_down_stops_the_planning_and_the_fault_is_said_in_the_thread() {
    let world = World::new();
    // A restarted loop with a plan that was made and not yet shown. The state file cannot be written
    // (its temporary file's place is a folder), so the commit the plan names cannot be written down.
    world.set("tasks.json", &tasks(&[task_json("task_1", "msg_root", 1, "working", "Add the parser")]));
    let state_path = world.dir.path().join("serve-state.json");
    let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    StateFile::open(&state_path)
        .unwrap()
        .update("task_1", |entry| {
            entry.carry = Some(Carry {
                goal: "Add the parser".into(),
                repo: Some(world.repo.clone()),
                plan: Some(SavedPlan { spec, text: "PHASE: saved | OBJECTIVE: the saved plan".into(), concerns: vec![], free_text: true, said: false }),
                plan_start: Some("e".repeat(40)),
                ..Carry::default()
            });
        })
        .unwrap();
    std::fs::create_dir(world.dir.path().join("serve-state.json.tmp")).unwrap();
    let mut config = world.config();
    config.resume = Some(carried_on());
    let seen = Seen::default();
    let result = drive_with(&world, config, &seen, &|_ask, _cancel| planned(), |world| world.sends().iter().any(|s| s.contains("I could not write down where this plan starts")));
    let sends = world.sends();
    assert!(sends.iter().all(|s| !s.starts_with("The plan for ") && !s.starts_with("The revised plan for ")), "the plan is not shown: {sends:?}");
    let said = sends.iter().find(|s| s.contains("I could not write down where this plan starts")).cloned().unwrap_or_default();
    assert!(said.contains("Nothing was run.") && said.contains("serve-state.json"), "the fault is in the words: {said}");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0, "and nothing ran");
    // The state file cannot be trusted any more, so the loop itself ends, as it always did.
    assert!(result.is_err(), "{result:?}");
}

// ------------------------------------------------------------ item 1: the history reaches the link

#[test]
fn a_run_carried_on_after_a_restart_is_given_the_means_to_teach_its_link_the_place_and_nika_hears_it_once_whole() {
    let world = World::new();
    // The old loop died with the run's workspace and place in its log and Nanika not told. The
    // restarted loop's link has seen none of those events; the resume calls what it was given.
    world.set("tasks.json", &tasks(&[task_json("task_1", "msg_root", 1, "working", "Add the parser")]));
    StateFile::open(&world.dir.path().join("serve-state.json"))
        .unwrap()
        .update("task_1", |entry| {
            entry.run = Some("run_p1".to_string());
            entry.carry = Some(Carry { goal: "Add the parser".into(), repo: Some(world.repo.clone()), phase: Some("build".to_string()), ..Carry::default() });
        })
        .unwrap();
    let log_dir = world.dir.path().to_path_buf();
    let mut config = world.config();
    config.upload = true;
    config.resume = Some(Arc::new(move |run, _reporter, _gate, history, _cancel| {
        let at = |seq: u64, kind: EventKind| Event { seq, at_ms: 1_000 * seq, run: RunId::from(run), phase: None, attempt: None, kind };
        let ready = at(2, EventKind::WorkspaceReady { path: "/wt/run_p1".into(), branch: "nk/run_p1".into(), base_commit: "abc1234".into() });
        let place = at(
            3,
            EventKind::PlaceRecorded {
                repository: Some(Named { id: Some("repo_01".into()), name: "crew".into() }),
                machine: None,
                base_ref: Some("origin/lead/trunk".into()),
                target: Some("lead/trunk".into()),
                target_commit: Some("a1b2c3d".into()),
            },
        );
        std::fs::write(log_dir.join("events.jsonl"), format!("{}\n", serde_json::to_string(&ready).unwrap())).unwrap();
        history(&[at(1, EventKind::Note { level: nk_core::Level::Info, message: "x".into() }), ready, place]);
        Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Accepted, duration_ms: 1, cost_usd: Some(0.1), attempts: 1, log_path: log_dir.join("events.jsonl") })
    }));
    let seen = Seen::default();
    let result = drive_with(&world, config, &seen, &|_ask, _cancel| planned(), closed_and_idle);
    assert_eq!(result, Ok(()));
    let placed: Vec<Vec<String>> = world.with_verb("run", "place").into_iter().map(|c| c.args).collect();
    assert_eq!(
        placed,
        [["run", "place", "run_p1", "--repository", "repo_01", "--base-commit", "abc1234", "--base-ref", "origin/lead/trunk", "--target", "lead/trunk", "--target-commit", "a1b2c3d"]],
        "sent once, with the base commit the log holds and the rest of the place"
    );
}
