//! The tests the review's findings asked for. Same stand-in runner and fake `nika` as the
//! parent; every wait is limited and the loop is stopped on every way out.

use super::*;

/// What the agent was told, in order: the state and the note of every `nika state` call.
fn agent_states(world: &World) -> Vec<(String, String)> {
    world
        .calls_of("state")
        .iter()
        .map(|call| (call.get(1).cloned().unwrap_or_default(), call.iter().position(|arg| arg == "--note").and_then(|at| call.get(at + 1)).cloned().unwrap_or_default()))
        .collect()
}

/// A run at rest on a question that a person answered: it waits for a place.
fn rest_answered(world: &World, n: usize, answered_at: u64) {
    world.set_task_state(n, "working");
    let repo = world.repo.clone();
    world
        .state()
        .update(&format!("task_{n}"), |entry| {
            entry.run = Some("run_r".into());
            entry.carry = Some(Carry { goal: format!("Do {n}"), repo: Some(repo), plan: Some(World::saved_plan(n, true)), approved: true, plan_no: 1, ..Carry::default() });
            let said = crate::state::RestAnswer { answer: "try again".into(), by: "joan".into(), at: answered_at };
            let asked = RunAsk {
                put: true,
                approval: "apr_9".into(),
                title: "Out of attempts".into(),
                thread: format!("msg_t{n}"),
                channel: "chan_1".into(),
                answer: Some(said),
                said_answer: true,
                ..RunAsk::default()
            };
            entry.pause = Some(Pause { run: "run_r".into(), paused: true, reported: true, said: true, asked: Some(asked), ..Pause::default() });
        })
        .unwrap();
}

#[test]
fn runs_in_motion_when_the_last_run_ends_the_screen_stops_saying_it_is_in_motion() {
    let world = World::new(1);
    approved(&world, 1);
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let mut config = places(&world, 2);
    config.screen = Some(Duration::from_millis(40));
    let released = std::sync::atomic::AtomicBool::new(false);
    live_wv(&world, &config, &planner, &shared, |w| {
        let screen = std::fs::read_to_string(w.dir.path().join("screen.txt")).unwrap_or_default();
        if !released.load(Ordering::SeqCst) && screen.contains("In motion, 1 of 2: mission for Do 1") {
            shared.release(&title(1));
            released.store(true, Ordering::SeqCst);
        }
        // Nothing else begins after the end: only the queue's own rewrite can take the line away.
        released.load(Ordering::SeqCst) && w.closed(1).is_some() && !screen.contains("In motion")
    });
}

#[test]
fn runs_in_motion_with_two_runs_the_agent_has_one_state_the_loop_works_out_and_a_run_that_asks_makes_it_blocked_until_it_is_answered() {
    let world = World::new(2);
    approved(&world, 1);
    approved(&world, 2);
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let config = places(&world, 2);
    let (stage, from) = (Mutex::new(0_u32), Mutex::new(0_usize));
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                if shared.started().len() == 2 && agent_states(w).iter().any(|(state, note)| state == "working" && note == "2 runs in motion") {
                    shared.blocks.lock().unwrap().insert(title(1));
                    *stage = 1;
                }
            }
            // One run asks a person: the agent is blocked, with that question and the count.
            1 => {
                if agent_states(w).iter().any(|(state, note)| state == "blocked" && note == "waiting for an answer: Out of attempts; 2 runs in motion") {
                    // The other run says something new about itself (an attempt starts): it must not turn the agent back to working.
                    shared.pokes.lock().unwrap().insert(title(2));
                    *from.lock().unwrap() = tasks_asked(w);
                    *stage = 2;
                }
            }
            2 => {
                if tasks_asked(w) >= *from.lock().unwrap() + 15 {
                    let states = agent_states(w);
                    let last = states.last().cloned().unwrap();
                    assert_eq!(last.0, "blocked", "the other run's words did not take the state over: {states:?}");
                    // No run's own link set the agent's state: none of the link's own words (a run's "starting <title>", an attempt's
                    // "working on build, attempt 1 on m") reached the agent while two runs were in motion.
                    assert!(
                        !states.iter().any(|(_, note)| note == "starting mission for Do 1" || note == "starting mission for Do 2" || note.contains("attempt 1 on")),
                        "a link set the agent's state: {states:?}"
                    );
                    shared.release(&title(1));
                    shared.release(&title(2));
                    *stage = 3;
                }
            }
            _ => return w.closed(1).is_some() && w.closed(2).is_some(),
        }
        false
    });
}

#[test]
fn runs_in_motion_the_mac_is_read_only_when_something_wants_to_start_beside_a_run() {
    let world = World::new(2);
    approved(&world, 1);
    let mac = Mac::calm();
    let dir = world.dir.path().join("room");
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = places(&world, 2);
    config.room = Some(Room::at(&dir).with_signals(mac.clone()));
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let (stage, from) = (Mutex::new(0_u32), Mutex::new(0_usize));
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                if shared.started().len() == 1 {
                    *from.lock().unwrap() = tasks_asked(w);
                    *stage = 1;
                }
            }
            // One run in motion, a free place, nothing that wants to start: many turns, and the Mac is not read at all.
            1 => {
                if tasks_asked(w) >= *from.lock().unwrap() + 20 {
                    assert_eq!(mac.reads.load(Ordering::SeqCst), 0, "the Mac was read with nothing that wanted to start");
                    // A second plan is approved: now the start beside the run reads the Mac.
                    w.seed(2, Carry { plan: Some(World::saved_plan(2, true)), approved: true, approved_at: 9, plan_no: 1, ..Carry::default() });
                    *stage = 2;
                }
            }
            2 => {
                if shared.started().len() == 2 {
                    assert!(mac.reads.load(Ordering::SeqCst) > 0, "a start beside a run reads the Mac");
                    shared.release(&title(1));
                    shared.release(&title(2));
                    *stage = 3;
                }
            }
            _ => return w.closed(1).is_some() && w.closed(2).is_some(),
        }
        false
    });
}

#[test]
fn runs_in_motion_two_runs_that_ask_at_the_same_moment_cannot_both_rest_past_the_limit() {
    use crate::server::drain::DrainFlags;
    let flags = Arc::new(DrainFlags::default());
    // The limit is one and nobody rests yet. Eight gates count and reserve at the same moment: exactly one may rest.
    let rested = AtomicU32::new(0);
    let gate = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for n in 0..8 {
            let (flags, rested, gate) = (&flags, &rested, &gate);
            scope.spawn(move || {
                gate.wait();
                if !flags.reserve_rest(&format!("task_{n}"), Some(Vec::new()), 1) {
                    rested.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(rested.load(Ordering::SeqCst), 1, "one rested, the other seven wait in place");
    // A reservation counts for the others until it is given back, and a run in the file counts once, reserved or not.
    let fresh = DrainFlags::default();
    assert!(!fresh.reserve_rest("a", Some(vec!["b".into()]), 2), "one other at rest, limit two: a may rest");
    assert!(fresh.reserve_rest("c", Some(vec!["b".into()]), 2), "b at rest and a reserved: c waits");
    fresh.rested("a");
    assert!(!fresh.reserve_rest("c", Some(vec!["b".into(), "a".into()]), 3), "a's reservation is given back and a is in the file: counted once");
    assert!(fresh.reserve_rest("d", None, 2), "a state file that cannot be read counts as over the limit");
}

#[test]
fn runs_in_motion_an_answered_run_at_rest_is_told_in_its_thread_when_it_waits_for_a_place_and_when_it_waits_for_room() {
    // Both places taken: the thread is told what is going.
    let world = World::new(5);
    for n in [3, 4] {
        world.set_task_state(n, "done");
    }
    approved(&world, 1);
    approved(&world, 2);
    rest_answered(&world, 5, 100);
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let config = places(&world, 2);
    live_wv(&world, &config, &planner, &shared, |w| told_in(w, "msg_t5", "This run carries on when a place is free: 2 runs are going."));

    // A place is free but the Mac has no room beside the run that goes: the thread is told why, once.
    let world = World::new(3);
    world.set_task_state(2, "done");
    approved(&world, 1);
    rest_answered(&world, 3, 100);
    let mac = Mac::calm();
    mac.level.store(2, Ordering::SeqCst);
    let dir = world.dir.path().join("room");
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = places(&world, 2);
    config.room = Some(Room::at(&dir).with_signals(mac));
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let (stage, from) = (Mutex::new(0_u32), Mutex::new(0_usize));
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        if *stage == 0 && told_in(w, "msg_t3", "This run carries on when this Mac has room: memory pressure is warning.") {
            *from.lock().unwrap() = tasks_asked(w);
            *stage = 1;
        }
        *stage == 1 && tasks_asked(w) >= *from.lock().unwrap() + 15
    });
    assert_eq!(world.said_in("msg_t3").iter().filter(|said| said.starts_with("This run carries on when this Mac has room")).count(), 1, "said once");
}

#[test]
fn runs_in_motion_what_waits_for_a_place_goes_in_the_order_it_became_ready_and_the_queue_lists_each_of_them() {
    // Two runs in motion. Waiting: a plan approved at 50 and a run at rest, answered at 100. The old order (a rest before any plan)
    // would carry the rest on first; the order they became ready in takes the plan first.
    let world = World::new(5);
    world.set_task_state(4, "done");
    approved(&world, 1);
    approved(&world, 2);
    world.seed(3, Carry { plan: Some(World::saved_plan(3, true)), approved: true, approved_at: 50, plan_no: 1, ..Carry::default() });
    rest_answered(&world, 5, 100);
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let mut config = places(&world, 2);
    config.screen = Some(Duration::from_millis(40));
    let (stage, seen_at_start) = (Mutex::new(0_u32), Mutex::new(None::<bool>));
    live_wv(&world, &config, &planner, &shared, |w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                let screen = std::fs::read_to_string(w.dir.path().join("screen.txt")).unwrap_or_default();
                let wanted = [
                    "Approved, waits for a free place (2 runs are going, none before it): mission for Do 3",
                    "At rest, answered, waits for a free place (2 runs are going, 1 before it): mission for Do 5",
                ];
                if shared.started().len() == 2 && wanted.iter().all(|line| screen.contains(line)) {
                    let at: Vec<usize> = wanted.iter().map(|line| screen.find(line).unwrap()).collect();
                    assert!(at[0] < at[1], "in the order they became ready:\n{screen}");
                    shared.release(&title(1));
                    *stage = 1;
                }
            }
            1 => {
                if shared.has(&format!("start {}", title(3))) {
                    *seen_at_start.lock().unwrap() = Some(w.entry(5).and_then(|entry| entry.pause).is_some_and(|pause| pause.paused));
                    shared.release(&title(2));
                    shared.release(&title(3));
                    *stage = 2;
                }
            }
            _ => return w.closed(2).is_some() && w.closed(3).is_some(),
        }
        false
    });
    assert_eq!(*seen_at_start.lock().unwrap(), Some(true), "the plan approved first took the free place: the run at rest was still at rest");
}

#[test]
fn runs_in_motion_a_report_thread_that_finds_the_number_moved_on_rests_its_own_run_and_asks_its_own_watcher_to_read() {
    use std::sync::atomic::AtomicBool;
    let world = World::new(0);
    world.hold(false, 3);
    super::super::hold_seen::with_server(&world, |server| {
        server.read_hold_for_turn();
        server.pretend_the_number_moved_on();
        let done = AtomicBool::new(false);
        let (cancel_a, cancel_b) = (CancelToken::new(), CancelToken::new());
        let (read_a, read_b) = (AtomicBool::new(false), AtomicBool::new(false));
        std::thread::scope(|scope| {
            // Two runs, two report threads, one report that is due: whichever thread takes it, the run it rests is the one whose watcher it
            // asks to read. A request that were shared could be taken by the other run's watcher, and this run would rest with nobody reading.
            let a = scope.spawn(|| server.report_loop(&cancel_a, &done, &read_a));
            let b = scope.spawn(|| server.report_loop(&cancel_b, &done, &read_b));
            server.hold.report_due.store(true, Ordering::SeqCst);
            let began = Instant::now();
            while !(read_a.load(Ordering::SeqCst) || read_b.load(Ordering::SeqCst)) && began.elapsed() < LIMIT {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(100));
            done.store(true, Ordering::SeqCst);
            a.join().unwrap();
            b.join().unwrap();
        });
        let (a, b) = (read_a.load(Ordering::SeqCst), read_b.load(Ordering::SeqCst));
        assert!(a ^ b, "exactly one report thread took the report: a {a}, b {b}");
        assert_eq!((cancel_a.is_rest_asked(), cancel_b.is_rest_asked()), (a, b), "the run that was rested is the one whose watcher is asked to read");
    });
}

#[test]
fn runs_in_motion_stopping_the_loop_asks_every_run_first_and_waits_for_them_together() {
    let world = World::new(2);
    approved(&world, 1);
    approved(&world, 2);
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    *shared.wind_up.lock().unwrap() = Duration::from_millis(1500);
    let config = places(&world, 2);
    let build = make(&shared, world.dir.path().to_path_buf());
    let (cancel, state_file) = (CancelToken::new(), config.state_file.clone());
    let (result, took) = std::thread::scope(|scope| {
        let handle = scope.spawn(|| serve(&config, &|ask, _cancel| planner.plan(ask), &build, &|_line| {}, &cancel));
        let began = Instant::now();
        while shared.started().len() < 2 && began.elapsed() < LIMIT {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(shared.started().len(), 2, "both runs are in motion: {:?}", shared.trail());
        // The state file becomes unreadable: the loop leaves through a fault, which asks the runs to stop itself.
        let broke = Instant::now();
        std::fs::write(&state_file, "this is not json").unwrap();
        while !handle.is_finished() && broke.elapsed() < LIMIT {
            std::thread::sleep(Duration::from_millis(10));
        }
        let took = broke.elapsed();
        cancel.cancel();
        (handle.join().unwrap(), took)
    });

    assert!(result.is_err(), "the loop left through the fault");
    assert!(shared.has(&title_cancelled(1)) && shared.has(&title_cancelled(2)), "every run was asked to stop: {:?}", shared.trail());
    // Each run takes 1.5 s to wind down. Asked one after the other the loop needs 3 s or more; asked together, about 1.5.
    assert!(took < Duration::from_millis(2600), "the runs were asked and waited for one after the other: {took:?}");
}

#[test]
fn runs_in_motion_after_a_stop_with_two_runs_in_motion_the_next_start_carries_both_on_in_order_and_never_more_than_the_places() {
    let world = World::new(3);
    for n in 1..=3 {
        world.set_task_state(n, "working");
        let repo = world.repo.clone();
        world
            .state()
            .update(&format!("task_{n}"), |entry| {
                entry.run = Some(format!("run_{n}"));
                entry.carry = Some(Carry { goal: format!("Do {n}"), repo: Some(repo), plan: Some(World::saved_plan(n, true)), approved: true, plan_no: 1, ..Carry::default() });
            })
            .unwrap();
    }
    #[derive(Default)]
    struct Resumes {
        now: AtomicU32,
        most: AtomicU32,
        done: AtomicU32,
        order: Mutex<Vec<String>>,
        released: Mutex<HashSet<String>>,
    }
    let resumes = Arc::new(Resumes::default());
    let dir = world.dir.path().to_path_buf();
    let mut config = places(&world, 2);
    config.resume = Some({
        let resumes = Arc::clone(&resumes);
        Arc::new(move |run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, _history: Arc<HistoryFn>, cancel: &CancelToken| {
            let now = resumes.now.fetch_add(1, Ordering::SeqCst) + 1;
            resumes.most.fetch_max(now, Ordering::SeqCst);
            resumes.order.lock().unwrap().push(run.to_string());
            let began = Instant::now();
            while !resumes.released.lock().unwrap().contains(run) && !cancel.is_cancelled() && began.elapsed() < LIMIT {
                std::thread::sleep(Duration::from_millis(5));
            }
            resumes.now.fetch_sub(1, Ordering::SeqCst);
            resumes.done.fetch_add(1, Ordering::SeqCst);
            let log_path = dir.join(format!("{run}.jsonl"));
            std::fs::write(&log_path, "").unwrap();
            Ok(summary(&RunId::from(run), RunOutcome::Accepted, log_path))
        })
    });
    let (planner, shared) = (Planner::default(), Arc::new(Wv::default()));
    let stage = Mutex::new(0_u32);
    live_wv(&world, &config, &planner, &shared, |_w| {
        let mut stage = stage.lock().unwrap();
        match *stage {
            0 => {
                if resumes.order.lock().unwrap().len() == 2 {
                    // Both places are taken and the third waits, for as long as it takes: many turns.
                    std::thread::sleep(Duration::from_millis(300));
                    assert_eq!(resumes.order.lock().unwrap().len(), 2, "the third waits for a place");
                    resumes.released.lock().unwrap().insert("run_1".into());
                    *stage = 1;
                }
            }
            1 => {
                if resumes.order.lock().unwrap().len() == 3 {
                    for n in 1..=3 {
                        resumes.released.lock().unwrap().insert(format!("run_{n}"));
                    }
                    *stage = 2;
                }
            }
            _ => return resumes.done.load(Ordering::SeqCst) == 3,
        }
        false
    });
    assert_eq!(*resumes.order.lock().unwrap(), ["run_1", "run_2", "run_3"], "in order");
    assert_eq!(resumes.most.load(Ordering::SeqCst), 2, "never more than the places");
}
