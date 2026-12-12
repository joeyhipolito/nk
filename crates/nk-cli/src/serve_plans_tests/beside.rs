//! The run goes on beside the loop, with the real engine. Same scene as the parent (the loop, the real
//! wiring, a real git repository, a scripted `claude`, a `nika` that keeps questions as files), in one process.
//! The scripted agent is slow while the file `hold-claude` is there.
//!
//! Two requests: the first is answered `run` and its run is made slow; during it the second is planned, asked
//! about and answered. The second must not start until the first has ended, and then runs right after it, once.

use super::*;

impl Scene {
    /// How many runs the real engine has begun an attempt in (the log has an attempt in it).
    fn runs_begun(&self) -> usize {
        std::fs::read_dir(&self.places.runs_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|run| std::fs::read_to_string(run.path().join("events.jsonl")).is_ok_and(|text| text.contains("attempt_started")))
            .count()
    }

    fn asked(&self) -> usize {
        // Counted by the question files: a question is there once it can be answered.
        std::fs::read_dir(self.nika_dir()).unwrap().filter_map(Result::ok).filter(|f| f.file_name().to_string_lossy().starts_with("q-")).count()
    }

    /// The position of the call that closed `task` among all calls, for the order two tasks were closed in.
    pub(super) fn closed_at(&self, task: usize) -> Option<usize> {
        self.calls().iter().position(|c| c.first().map(String::as_str) == Some("task") && c.get(1).map(String::as_str) == Some(&format!("task_{task}")) && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled")))
    }
}

#[test]
fn while_the_first_run_is_slow_the_second_request_is_planned_asked_and_answered_and_runs_right_after_it_once() {
    let scene = Scene::new();
    let hold = scene.dir.path().join("hold-claude");
    std::fs::write(&hold, "").unwrap();
    // 0: nothing answered; 1: the first answered; 2: the second answered; 3: the agent let go.
    let step = Mutex::new((0u8, None::<Instant>));
    // What was seen while the first run was in motion.
    let during: Mutex<Option<(usize, usize, bool, bool)>> = Mutex::new(None);
    let log = live(&scene, |scene| {
        let mut step = step.lock().unwrap();
        match step.0 {
            0 if scene.asked() >= 1 => {
                scene.answer(1, "run");
                step.0 = 1;
            }
            // The first run has begun and the second plan has been asked about: answer the second now.
            1 if scene.runs_begun() == 1 && scene.asked() == 2 => {
                scene.answer(2, "run");
                step.0 = 2;
                step.1 = Some(Instant::now());
            }
            // Give the loop time to take the answer: it must still start nothing, with the first run in motion.
            2 if step.1.is_some_and(|at| at.elapsed() > Duration::from_millis(1500)) => {
                *during.lock().unwrap() = Some((scene.runs_begun(), scene.asked(), scene.closed(1).is_some(), scene.closed(2).is_some()));
                std::fs::remove_file(&hold).unwrap();
                step.0 = 3;
            }
            _ => {}
        }
        scene.closed(1).is_some() && scene.closed(2).is_some()
    });
    assert_eq!(*during.lock().unwrap(), Some((1, 2, false, false)), "while the first run was in motion the second was asked about and answered, and nothing else began or closed\n{log:#?}");
    assert_eq!(scene.closed(1).as_deref(), Some("done"), "{log:#?}");
    assert_eq!(scene.closed(2).as_deref(), Some("done"), "{log:#?}");
    assert!(scene.closed_at(1) < scene.closed_at(2), "the second ran after the first");
    assert_eq!(scene.runs_accepted(), [true, true], "two runs, each accepted by the real engine, none twice");
    assert_eq!(scene.asked(), 2, "nobody was asked about a plan again");
}

#[test]
fn the_phase_line_of_a_run_carried_on_after_a_restart_goes_in_its_thread_not_the_channel() {
    let scene = Scene::new();
    let hold = scene.dir.path().join("hold-claude");
    std::fs::write(&hold, "").unwrap();
    // The first loop: the first request is answered `run` and its run begins; the agent is slow, and the loop is
    // stopped there. The run is left as it is.
    let answered = Mutex::new(false);
    live(&scene, |scene| {
        let mut answered = answered.lock().unwrap();
        if !*answered && scene.asked() >= 1 {
            scene.answer(1, "run");
            *answered = true;
        }
        scene.runs_begun() == 1
    });
    assert!(scene.closed(1).is_none());
    // A second loop over the same state carries the run on, with the real wiring, and sees it to its end.
    std::fs::remove_file(&hold).unwrap();
    let log = live(&scene, |scene| scene.closed(1).is_some());
    assert_eq!(scene.closed(1).as_deref(), Some("done"), "{log:#?}");
    let sends: Vec<Vec<String>> = scene.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some("send")).collect();
    assert!(!sends.is_empty());
    let loose: Vec<&Vec<String>> = sends.iter().filter(|c| !c.iter().any(|a| a == "--thread")).collect();
    assert!(loose.is_empty(), "every line of the run, carried on or not, is in its task's thread: {loose:#?}");
}

#[test]
fn an_entry_that_names_a_run_whose_folder_holds_an_empty_log_is_started_under_that_id_and_accepted_once() {
    let scene = Scene::new();
    // What a loop that died between making the run's log file and writing its first event leaves: the task
    // working, its plan approved, its run named, and the run's folder there with an empty events file.
    let repo = scene.dir.path().join("repo");
    let spec = MissionSpec { title: "mission for Do 1".into(), repo: Some(repo.clone()), base: Some("main".into()), allow_unchecked: false, phases: vec![Scene::phase("one")] };
    let state = serde_json::json!({ "tasks": { "task_1": {
        "run": "run_named1",
        "carry": {
            "goal": "Do 1", "repo": repo, "size": null, "feedback": [],
            "plan": { "spec": spec, "text": "PHASE: one | OBJECTIVE: Do 1", "concerns": [], "free_text": true, "said": true },
            "answering": false, "phase": null, "approved": true, "approved_at": 5, "plan_no": 1
        }
    } } });
    std::fs::write(scene.dir.path().join("serve-state.json"), state.to_string()).unwrap();
    std::fs::write(scene.nika_dir().join("state-task_1"), "working").unwrap();
    let folder = scene.places.runs_dir.join("run_named1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("events.jsonl"), "").unwrap();

    let log = live(&scene, |scene| scene.closed(1).is_some());
    assert_eq!(scene.closed(1).as_deref(), Some("done"), "the task is not closed as an error: {log:#?}");
    assert_eq!(scene.runs_accepted(), [true], "one run, accepted by the real engine");
    assert!(std::fs::read_to_string(folder.join("events.jsonl")).unwrap().contains("\"outcome\":\"accepted\""), "under the id it was given");
    assert_eq!(std::fs::read_dir(&scene.places.runs_dir).unwrap().count(), 1, "and no other run was made");
}
