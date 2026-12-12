//! Round 3 of `nk-context` (items 4, 8 and 9; findings 3, 7 and 9 of the second outside review):
//! a plan saved before a restart is carried on only for the place it was made for, a `nika`
//! found to have no `mac` command is asked again after ten minutes (shortened here), a task that
//! waits for Nanika is told once and does not hold back the tasks created after it, and the closing
//! message repeats the correction that the start moved. Round 4 (item 6): the saved plan keeps the
//! commit it named, so the correction survives a restart. Round 5 (item 6): a plan that is built
//! again never inherits the start an earlier plan of the task named.

use super::*;
use crate::state::{Carry, SavedPlan, StateFile};
use nk_core::Fault;
use std::sync::atomic::AtomicBool;

/// Round 6's tests (the plan and the start it named go in one write, and a failed write stops the
/// planning; the history a carried-on run teaches its Nanika link) are in their own file.
#[path = "round6.rs"]
mod round6;

/// A task as `nika tasks` lists it.
fn task_json(id: &str, root: &str, created_at: u64, state: &str, request: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "channel_id": "chan_1", "thread_root": root, "source_message_id": root,
        "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Add the parser", "request": request,
        "state": state, "created_at": created_at, "updated_at": created_at, "result": null
    })
}

fn tasks(list: &[serde_json::Value]) -> String {
    serde_json::Value::Array(list.to_vec()).to_string()
}

// ------------------------------------------------- item 4: a plan saved before a restart

/// A restarted loop with a plan saved for `saved_folder`, while Nanika now says the channel's code
/// is in the world's repository. The task is listed as `working`, as Nanika shows a task the old
/// loop left. `start` is the commit the saved plan named as its start, when it named one. The loop
/// is driven until `until` is true.
fn restart_with_a_saved_plan_until(world: &World, saved_folder: &std::path::Path, start: Option<&str>, until: impl Fn(&World) -> bool) -> Seen {
    world.set("tasks.json", &tasks(&[task_json("task_1", "msg_root", 1, "working", "Add the parser")]));
    let state = StateFile::open(&world.dir.path().join("serve-state.json")).unwrap();
    let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    state
        .update("task_1", |entry| {
            entry.carry = Some(Carry {
                goal: "Add the parser".into(),
                repo: Some(saved_folder.to_path_buf()),
                plan: Some(SavedPlan { spec, text: "PHASE: saved | OBJECTIVE: the old plan".into(), concerns: vec![], free_text: true, said: true }),
                plan_start: start.map(str::to_string),
                ..Carry::default()
            });
        })
        .unwrap();
    let mut config = world.config();
    config.resume = Some(Arc::new(|_run, _reporter, _gate, _history, _cancel| Err(Fault::invalid("no run to resume in this test"))));
    let seen = Seen::default();
    drive(world, config, &seen, &world.head, until);
    seen
}

/// [`restart_with_a_saved_plan_until`] for a plan that named no start, driven until the task is
/// closed.
fn restart_with_a_saved_plan(world: &World, saved_folder: &std::path::Path) -> Seen {
    restart_with_a_saved_plan_until(world, saved_folder, None, closed_and_idle)
}

#[test]
fn a_plan_saved_for_another_folder_than_nika_gives_now_is_dropped_the_thread_says_so_and_the_task_is_planned_again() {
    let world = World::new();
    let old = world.dir.path().join("the-old-folder");
    let seen = restart_with_a_saved_plan(&world, &old);

    let sends = world.sends();
    let changed = sends.first().cloned().unwrap_or_default();
    assert!(
        changed.contains("The place changed") && changed.contains(&old.display().to_string()) && changed.contains(&world.repo.display().to_string()),
        "the thread is told first: {sends:?}"
    );
    // The old plan is not used: a new one is made and posted for the folder Nanika gives.
    let plan = world.plan_message();
    assert!(plan.contains(&format!("It works in crew ({})", world.repo.display())), "{plan}");
    assert!(!plan.contains("the old plan") && !plan.contains("saved"), "{plan}");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 1, "and it ran once, in the new place");
    // The entry is removed after the closing calls have returned: it is waited for, not assumed.
    let state = StateFile::open(&world.dir.path().join("serve-state.json")).unwrap();
    let began = Instant::now();
    while state.get("task_1").unwrap().is_some() && began.elapsed() < crate::fakenika::LONG {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(state.get("task_1").unwrap().is_none(), "the task was closed and forgotten");
}

#[test]
fn a_plan_saved_for_the_folder_nika_still_gives_is_carried_on_without_being_posted_again() {
    let world = World::new();
    let seen = restart_with_a_saved_plan(&world, &world.repo.clone());

    let sends = world.sends();
    assert!(sends.iter().all(|s| !s.contains("The place changed")), "{sends:?}");
    assert!(world.plan_message().is_empty(), "the saved plan was already said, and is not said again: {sends:?}");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 1);
}

// ---------------------------------- round 4, item 6: the saved plan keeps the commit it named

/// The line that says the run started from `head` and not from the commit the plan named.
fn moved_to(world: &World) -> String {
    format!("The start moved since the plan: now {} (origin/lead/trunk).", world.short_head())
}

#[test]
fn a_plan_approved_after_a_restart_still_gets_the_correction_when_the_start_moved() {
    let world = World::new();
    // The old loop showed a plan that said the run would start from `eeee…`; the restarted loop's
    // run starts from the repository's head (the fetch brought something, say).
    let named = "e".repeat(40);
    let line = moved_to(&world);
    restart_with_a_saved_plan_until(&world, &world.repo.clone(), Some(&named), |world| closed_and_idle(world) && world.raw_log().contains(&line));

    let sends = world.sends();
    assert!(world.plan_message().is_empty(), "the plan is carried on, not said again: {sends:?}");
    assert_eq!(sends.iter().filter(|s| **s == line).count(), 1, "said once, in a message of its own: {sends:?}");
    let closing = sends.iter().find(|s| s.starts_with("Run accepted.")).or_else(|| sends.iter().find(|s| s.contains("run_p1")));
    // The runner of these tests ends the run with a closing message that carries the correction too.
    assert!(closing.is_some_and(|c| c.contains(&line)), "the closing message repeats it: {sends:?}");
}

#[test]
fn a_plan_saved_with_the_commit_the_run_then_starts_from_says_nothing_about_a_move() {
    let world = World::new();
    restart_with_a_saved_plan_until(&world, &world.repo.clone(), Some(&world.head.clone()), closed_and_idle);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!world.raw_log().contains("The start moved"), "{}", world.raw_log());
}

#[test]
fn a_plan_saved_before_the_loop_wrote_down_a_start_says_nothing_either_as_before() {
    let world = World::new();
    restart_with_a_saved_plan_until(&world, &world.repo.clone(), None, closed_and_idle);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!world.raw_log().contains("The start moved"), "{}", world.raw_log());
}

#[test]
fn the_commit_a_plan_names_is_written_into_the_carried_state_when_the_plan_is_shown() {
    let world = World::new();
    // Nobody answers the plan, so the loop waits with it open and the state file is what is left.
    world.set("answers", "");
    let mut config = world.config();
    config.resume = Some(Arc::new(|_run, _reporter, _gate, _history, _cancel| Err(Fault::invalid("not used"))));
    let seen = Seen::default();
    let state_path = world.dir.path().join("serve-state.json");
    drive(&world, config, &seen, &world.head, |world| {
        let named = StateFile::open(&state_path)
            .ok()
            .and_then(|state| state.get("task_1").ok().flatten())
            .and_then(|entry| entry.carry)
            .and_then(|carry| carry.plan_start);
        // The plan is saved as said after its post went through: the wait includes what the assertions after it need.
        let said = StateFile::open(&state_path).ok().and_then(|state| state.get("task_1").ok().flatten()).and_then(|entry| entry.carry).and_then(|carry| carry.plan).is_some_and(|plan| plan.said);
        !world.plan_message().is_empty() && named.as_deref() == Some(world.head.as_str()) && said
    });
    let carry = StateFile::open(&state_path).unwrap().get("task_1").unwrap().unwrap().carry.unwrap();
    assert!(carry.plan.is_some_and(|plan| plan.said), "the plan was shown");
    assert_eq!(carry.plan_start.as_deref(), Some(world.head.as_str()), "and the commit it named was written down with it");
}

// ------------------------------------ round 5, item 6: the start does not outlive its plan

#[test]
fn a_plan_that_is_built_again_never_inherits_the_start_an_earlier_plan_named_even_when_git_cannot_say_where_it_starts() {
    let world = World::new();
    // The task was planned before and the loop wrote that plan's start down; feedback then spent the
    // plan (its text is gone, its start was not). The revised plan is built while git cannot say where
    // a run would start (the repository's HEAD is unreadable), so it has no start to write down.
    world.set("tasks.json", &tasks(&[task_json("task_1", "msg_root", 1, "working", "Add the parser")]));
    let state_path = world.dir.path().join("serve-state.json");
    StateFile::open(&state_path)
        .unwrap()
        .update("task_1", |entry| {
            entry.carry = Some(Carry {
                goal: "Add the parser".into(),
                repo: Some(world.repo.clone()),
                plan: None,
                plan_start: Some("e".repeat(40)),
                feedback: vec!["make it smaller".to_string()],
                ..Carry::default()
            });
        })
        .unwrap();
    std::fs::write(world.repo.join(".git/HEAD"), "not a ref\n").unwrap();
    // Nobody answers the revised plan, so the loop waits with it open and the state file is what is left.
    world.set("answers", "");
    let mut config = world.config();
    config.resume = Some(Arc::new(|_run, _reporter, _gate, _history, _cancel| Err(Fault::invalid("not used"))));
    let seen = Seen::default();
    drive(&world, config, &seen, &world.head, |world| {
        let shown = world.sends().iter().any(|s| s.starts_with("The revised plan for "));
        let saved = StateFile::open(&state_path).ok().and_then(|state| state.get("task_1").ok().flatten()).and_then(|entry| entry.carry);
        // `said` is written after the post went through: the wait includes what the assertions after it need.
        shown && saved.is_some_and(|carry| carry.plan.is_some_and(|plan| plan.said))
    });
    let carry = StateFile::open(&state_path).unwrap().get("task_1").unwrap().unwrap().carry.unwrap();
    assert!(carry.plan.is_some_and(|plan| plan.said), "the revised plan was shown and saved");
    assert_eq!(carry.plan_start, None, "it has no start of its own, and must not keep the old plan's: a restart would announce a correction that is not one");
}

// ----------------------------------------------- item 4: the memory of an old nika lasts a while

#[test]
fn a_nika_found_to_have_no_mac_command_is_asked_again_when_the_memory_runs_out() {
    let world = World::new();
    world.flag("old");
    let mut config = world.config();
    config.channel_repos.insert("runs".into(), world.repo.clone());
    config.place_memory = Duration::from_millis(100);
    let seen = Seen::default();
    let switched = AtomicBool::new(false);
    drive(&world, config, &seen, &world.head, |world| {
        let closings = world.calls().iter().filter(|c| c.closes_task()).count();
        if closings >= 1 && !switched.swap(true, Ordering::SeqCst) {
            // The `nika` is upgraded while the loop stays up, and a second task arrives after the
            // memory of the old one has run out (and somebody answers its plan).
            std::thread::sleep(Duration::from_millis(250));
            std::fs::remove_file(world.dir.path().join("old")).unwrap();
            std::fs::remove_file(world.dir.path().join("closed")).unwrap();
            world.set("answers", "run\n");
            world.set("tasks.json", &tasks(&[task_json("task_2", "msg_root2", 2, "created", "Add the other thing")]));
            return false;
        }
        closings >= 2 && closed_and_idle(world)
    });

    let plans: Vec<String> = world.sends().into_iter().filter(|s| s.starts_with("The plan for ")).collect();
    assert_eq!(plans.len(), 2, "{plans:?}");
    assert!(plans[0].contains("(set in this Mac's nk settings"), "the first task, while the old nika was believed: {}", plans[0]);
    assert!(plans[1].contains(&format!("It works in crew ({})", world.repo.display())), "the second task asked Nanika again: {}", plans[1]);
    assert!(world.with_verb("mac", "where").len() >= 2, "the question was asked again: {:?}", world.with_verb("mac", "where"));
}

// ---------------------------------------------- item 9: waiting is said once, and nobody is held back

fn wait_for_polls(world: &World, at_least: usize) -> bool {
    world.with_verb("mac", "where").len() >= at_least
}

#[test]
fn a_task_that_has_waited_long_for_nika_is_told_once_with_the_reason_however_many_polls_pass() {
    let world = World::new();
    world.flag("where-fail");
    let mut config = world.config();
    config.place_wait_notice = Duration::ZERO;
    let seen = Seen::default();
    drive(&world, config, &seen, &world.head, |world| wait_for_polls(world, 6));

    let told: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "send" && c.args.get(2).is_some_and(|t| t.starts_with("Still waiting to start"))).collect();
    assert_eq!(told.len(), 1, "once: {:?}", world.sends());
    let text = told[0].args[2].clone();
    assert!(text.contains("`nika mac where` failed") && text.contains("cannot reach the server"), "the reason: {text}");
    assert_eq!(told[0].args[1], "chan_1");
    assert_eq!(told[0].args[3], "--thread");
    assert_eq!(told[0].args[4], "msg_root", "in the task's own thread");
    assert_eq!(seen.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn nothing_is_said_before_the_wait_has_been_long() {
    let world = World::new();
    world.flag("where-fail");
    let mut config = world.config();
    config.place_wait_notice = Duration::from_secs(3600);
    let seen = Seen::default();
    drive(&world, config, &seen, &world.head, |world| wait_for_polls(world, 4));
    assert!(world.sends().is_empty(), "{:?}", world.sends());
}

#[test]
fn a_task_waiting_for_nika_does_not_hold_back_the_tasks_created_after_it() {
    let world = World::new();
    world.flag("where-fail");
    // The first task needs Nanika to say where its code is; the second names its own folder.
    world.set(
        "tasks.json",
        &tasks(&[
            task_json("task_1", "msg_root", 1, "created", "Add the parser"),
            task_json("task_2", "msg_root2", 2, "created", &format!("Add the other thing repo:{}", world.repo.display())),
        ]),
    );
    let seen = Seen::default();
    drive(&world, world.config(), &seen, &world.head, closed_and_idle);

    assert_eq!(seen.runs.load(Ordering::SeqCst), 1, "the later task ran while the first waited");
    let calls = world.calls();
    assert!(calls.iter().all(|c| !(c.verb() == "task" && c.args.get(1).is_some_and(|id| id == "task_1"))), "the waiting task was left alone: {calls:#?}");
    let plan = calls.iter().find(|c| c.verb() == "send" && c.args.get(2).is_some_and(|t| t.starts_with("The plan for "))).unwrap();
    assert_eq!(plan.args[4], "msg_root2", "in the later task's thread");
}

// ------------------------------------------ item 8: the closing message says the start moved

#[test]
fn the_closing_message_says_the_start_moved_even_when_the_line_sent_meanwhile_is_refused() {
    let world = World::new();
    // Nanika refuses the line that says the start moved (the fake still records the call) and
    // accepts everything else, so that line is not in the thread.
    let refusing = SCRIPT.replace("  send) ", "  send) case \"$3\" in \"The start moved\"*) echo 'crew: boom' >&2; exit 1 ;; esac; ");
    assert_ne!(refusing, SCRIPT, "the fake nika was not changed");
    world.set("crew", &crate::fakenika::script(&refusing));
    let seen = Seen::default();
    let moved = "f".repeat(40);
    drive(&world, world.config(), &seen, &moved, closed_and_idle);

    let sends = world.sends();
    let closing = sends.iter().find(|s| s.starts_with("Run accepted.")).unwrap_or_else(|| panic!("no closing message: {sends:?}"));
    assert!(closing.contains("The start moved since the plan: now fffffff (origin/lead/trunk)."), "the closing message carries the correction: {closing}");
}

#[test]
fn the_closing_message_does_not_mention_the_start_when_it_did_not_move() {
    let world = World::new();
    let seen = Seen::default();
    drive(&world, world.config(), &seen, &world.head, closed_and_idle);
    assert!(world.sends().iter().all(|s| !s.contains("The start moved")), "{:?}", world.sends());
}

// -------- the place written before the workspace is announced (the engine's order since round 3)

/// A runner that writes its events in the engine's order since round 3: the place first, then the
/// workspace.
struct NewOrderRunner {
    reporter: Arc<dyn Reporter>,
    log_dir: PathBuf,
    starts_at: String,
}

impl MissionRunner for NewOrderRunner {
    fn run(&self, spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
        let run = RunId::from("run_p2");
        let seq = AtomicU32::new(0);
        let emit = |kind: EventKind| {
            let n = u64::from(seq.fetch_add(1, Ordering::SeqCst)) + 1;
            let event = Event { seq: n, at_ms: 1_000 * n, run: run.clone(), phase: None, attempt: None, kind };
            self.reporter.on_event(&event);
            event
        };
        emit(EventKind::RunStarted { title: spec.title.clone(), repo: spec.repo.clone(), phases: vec![], spec: spec.clone(), effort_recorded: false });
        emit(EventKind::PlaceRecorded {
            repository: None,
            machine: None,
            base_ref: Some("origin/lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        });
        let ready = emit(EventKind::WorkspaceReady { path: "/wt/run_p2".into(), branch: "nk/run_p2".into(), base_commit: self.starts_at.clone() });
        emit(EventKind::RunFinished { outcome: RunOutcome::Accepted });
        let log_path = self.log_dir.join("events.jsonl");
        std::fs::write(&log_path, format!("{}\n", serde_json::to_string(&ready).unwrap())).unwrap();
        Ok(RunSummary { run, outcome: RunOutcome::Accepted, duration_ms: 1_000, cost_usd: Some(0.1), attempts: 1, log_path })
    }
}

#[test]
fn the_correction_names_the_start_when_the_place_came_before_the_workspace() {
    let world = World::new();
    let config = world.config();
    let cancel = CancelToken::new();
    let log_dir = world.dir.path().to_path_buf();
    let moved = "f".repeat(40);
    std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            serve(
                &config,
                &|_ask, _cancel| planned(),
                &|reporter, _gate| {
                    let runner: Arc<dyn MissionRunner> = Arc::new(NewOrderRunner { reporter, log_dir: log_dir.clone(), starts_at: moved.clone() });
                    Ok(runner)
                },
                &|_line| {},
                &cancel,
            )
        });
        let started = Instant::now();
        while !(closed_and_idle(&world) && world.raw_log().contains(MOVED)) {
            if started.elapsed() > Duration::from_secs(30) {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not get there: {:#?}", world.calls());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap().unwrap();
    });
    let on_its_own = world.sends().iter().filter(|s| s.as_str() == MOVED).count();
    assert_eq!(on_its_own, 1, "said once, with the name the start was taken from: {:?}", world.sends());
}
