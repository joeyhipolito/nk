//! A run that asks a person rests and gives up its place, with the real engine. Same scene as the parent (the
//! loop, the real wiring, a real git repository, a scripted `claude`, a `nika` that keeps questions as files), in one
//! process. The budget is tiny (one cent; the scripted agent costs one cent an attempt), so the first request's run
//! reaches it before its second phase and asks "Phase two has reached the budget".
//!
//! Two requests. The first is answered `run`; its run rests on the budget question (the loop's own gate puts it to Nanika
//! without waiting and the real engine leaves the run at rest). The second is answered `run` and runs to its end meanwhile.
//! Then `keep going` is answered, and the first run is carried on, is given the answer and is accepted, with one raise of
//! the budget in its log.

use super::*;

mod rests2;

impl Scene {
    /// Every question the loop put, as the titles in the order of their numbers.
    fn question_titles(&self) -> Vec<String> {
        let mut found = Vec::new();
        for n in 1..=20u32 {
            let Ok(text) = std::fs::read_to_string(self.nika_dir().join(format!("q-{n}.json"))) else { break };
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            found.push(value["title"].as_str().unwrap_or_default().to_string());
        }
        found
    }

    /// The text of the log of the run whose log has `needle` in it (the first one), if any.
    fn log_with(&self, needle: &str) -> Option<String> {
        std::fs::read_dir(&self.places.runs_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|run| std::fs::read_to_string(run.path().join("events.jsonl")).ok())
            .find(|text| text.contains(needle))
    }
}

#[test]
fn a_run_whose_budget_is_reached_rests_a_second_task_runs_meanwhile_and_keep_going_carries_the_first_on_to_be_accepted_with_one_raise() {
    let mut scene = Scene::new();
    scene.options.budget_cents = Some(1);
    // The first request has two phases (the budget is reached between them); the second has one.
    let phases = |goal: &str| {
        if goal.starts_with("Do 1") {
            let mut two = Scene::phase("two");
            two.depends = vec![PhaseId::from("one")];
            vec![Scene::phase("one"), two]
        } else {
            vec![Scene::phase("one")]
        }
    };
    // 0: nothing answered; 1: the first plan answered `run`; 2: the first run rests (its budget question is open) and the
    // second plan is answered `run`; 3: the second has been closed, `keep going` is answered.
    let step = Mutex::new(0u8);
    let log = live_with(&scene, phases, |scene| {
        let mut step = step.lock().unwrap();
        let budget_question = scene.question_titles().iter().position(|title| title.ends_with("has reached the budget")).map(|at| u32::try_from(at + 1).unwrap());
        match *step {
            0 if scene.question_titles().len() == 2 => {
                scene.answer(1, "run");
                *step = 1;
            }
            1 if budget_question.is_some() => {
                scene.answer(2, "run");
                *step = 2;
            }
            2 if scene.closed(2).is_some() => {
                // The second task ran to its end while the first rests: the first is not closed and its question is open.
                assert!(scene.closed(1).is_none(), "the first run waits for its answer");
                let n = budget_question.unwrap();
                assert_eq!(scene.status_of(n), "pending", "the budget question is still open");
                scene.answer(n, "keep going");
                *step = 3;
            }
            _ => {}
        }
        scene.closed(1).is_some() && scene.closed(2).is_some()
    });

    assert_eq!(scene.closed(1).as_deref(), Some("done"), "{log:#?}");
    assert_eq!(scene.closed(2).as_deref(), Some("done"), "{log:#?}");
    assert_eq!(scene.runs_accepted(), [true, true], "both runs were accepted by the real engine");
    // The second task's run ended before the first's: the first gave up its place while it waited.
    assert!(scene.closed_at(2) < scene.closed_at(1), "the second task was closed first");
    // One question about the budget, put once and not waited for; it was never asked again in Nanika.
    let titles = scene.question_titles();
    assert_eq!(titles.iter().filter(|title| title.ends_with("has reached the budget")).count(), 1, "{titles:?}");
    let budget_asks: Vec<Vec<String>> = scene.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some("ask") && c.get(1).is_some_and(|t| t.ends_with("has reached the budget"))).collect();
    assert_eq!(budget_asks.len(), 1);
    assert!(!budget_asks[0].iter().any(|arg| arg == "--wait"), "put without waiting: {:?}", budget_asks[0]);
    // The first run's log: it was asked once, answered once (the answer was handed over, not asked of Nanika), and the budget
    // was raised once: one `keep going` in the log.
    let log_one = scene.log_with("has reached the budget").expect("a log holds the budget question");
    assert_eq!(log_one.matches("\"type\":\"human_answered\"").count(), 1, "one answer in the log");

    assert_eq!(log_one.matches("\"answer\":\"keep going\"").count(), 1, "one `keep going`: the budget was raised once");
    assert_eq!(log_one.matches("\"type\":\"human_asked\"").count(), 2, "the engine asked it twice (a new number after the rest)");
    assert_eq!(log_one.matches("\"type\":\"run_finished\"").count(), 1);
}
