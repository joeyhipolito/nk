//! The agent's note while a run is in motion is the run's words, then how many plans wait
//! for an answer, then how many approved plans wait their turn; `blocked` goes with `--reason question` as the
//! link sends it; and for a run that is carried on the run's words are taught the history the link is taught.

use super::beside::{ONE, Shared, live_beside, say_run};
use super::*;
use nk_core::{PhaseKind, Tier};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

/// Every `state` call, as its arguments after the verb.
fn states(world: &World) -> Vec<Vec<String>> {
    world.calls_of("state").into_iter().map(|call| call[1..].to_vec()).collect()
}

fn note_of(call: &[String]) -> Option<&str> {
    call.iter().position(|a| a == "--note").and_then(|i| call.get(i + 1)).map(String::as_str)
}

#[test]
fn the_note_counts_the_approved_plans_that_wait_their_turn_after_the_plans_that_wait_for_an_answer() {
    let world = World::new(3);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        if shared.has(&format!("start {ONE}")) && open_question(w, 2).is_some() {
            say_run(w, 2, &done, 200);
        }
        states(w).iter().any(|call| note_of(call) == Some(&format!("starting {ONE}; 1 plan waits for an answer; 1 plan is next")))
    });
}

#[test]
fn two_approved_plans_waiting_are_two_plans_are_next() {
    let world = World::new(3);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        if shared.has(&format!("start {ONE}")) {
            for task in [2, 3] {
                if open_question(w, task).is_some() {
                    say_run(w, task, &done, 200 + task as u64);
                }
            }
        }
        states(w).iter().any(|call| note_of(call) == Some(&format!("starting {ONE}; 2 plans are next")))
    });
}

#[test]
fn a_run_that_asks_a_question_of_its_own_keeps_the_state_blocked_with_the_reason_question_as_the_link_sends_it() {
    let world = World::new(2);
    let (planner, shared, done) = (Planner::default(), Arc::new(Shared::default()), Mutex::new(HashSet::new()));
    shared.asks_a_question.store(true, Ordering::SeqCst);
    live_beside(&world, &world.carrying(), &planner, &shared, |w| {
        say_run(w, 1, &done, 100);
        states(w).iter().any(|call| note_of(call) == Some("waiting for an answer: Out of attempts; 1 plan waits for an answer"))
    });
    let composed: Vec<Vec<String>> = states(&world).into_iter().filter(|call| note_of(call) == Some("waiting for an answer: Out of attempts; 1 plan waits for an answer")).collect();
    assert_eq!(composed[0][..4], ["blocked", "--reason", "question", "--note"], "{composed:?}");
}

#[test]
fn a_run_carried_on_has_its_words_taught_the_history_the_link_is_taught() {
    let world = World::new(2);
    // Task 1 was left with a run (a review phase, one attempt made); the loop carries it on.
    world.seed(1, Carry::default());
    world.state().update("task_1", |entry| entry.run = Some("run_1".into())).unwrap();
    let event = |seq: u64, phase: Option<&str>, attempt: Option<u32>, kind: EventKind| Event { seq, at_ms: seq, run: RunId::from("run_1"), phase: phase.map(Into::into), attempt, kind };
    let spec = MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    let history = vec![
        event(1, None, None, EventKind::RunStarted { title: "T".into(), repo: None, phases: vec!["audit".into()], spec, effort_recorded: false }),
        event(2, Some("audit"), None, EventKind::PhaseStarted { kind: PhaseKind::Review }),
        event(3, Some("audit"), Some(1), EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None }),
    ];
    let released = Arc::new(AtomicBool::new(false));
    let mut config = world.carrying();
    {
        let (released, dir) = (Arc::clone(&released), world.dir.path().to_path_buf());
        config.resume = Some(Arc::new(move |run: &str, reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, learn: Arc<HistoryFn>, cancel: &CancelToken| {
            learn(&history);
            // The run goes on: its second attempt of the review phase begins.
            reporter.on_event(&Event {
                seq: 4,
                at_ms: 4,
                run: RunId::from(run),
                phase: Some("audit".into()),
                attempt: None,
                kind: EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None },
            });
            while !released.load(Ordering::SeqCst) && !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Cancelled, duration_ms: 1, cost_usd: None, attempts: 2, log_path: dir.join("log.jsonl") })
        }));
    }
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &config, &planner, &ran, |w| states(w).iter().any(|call| note_of(call) == Some("reviewing audit, attempt 2 on m; 1 plan waits for an answer")));
    released.store(true, Ordering::SeqCst);
}
