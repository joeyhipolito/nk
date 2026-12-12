//! The answer records: a record for every question the loop asks, with its answer and, once it is known, what came of it.
//! The fake `nika` (`fakenika.rs`) gives the plan question the id `apr_plan` and each delivery question `apr_d1`, `apr_d2`, ...

use super::scene::{PR_URL, RUN, Scene, closed, git};
use crate::state::AnswerRecord;
use nk_core::{FailReason, RunOutcome};
use std::time::Duration;

fn records(scene: &Scene) -> Vec<AnswerRecord> {
    scene.state().answers().unwrap()
}

/// Drives the loop until the task is closed, answering the first delivery question with `answer` (by `by`).
fn deliver_with(scene: &Scene, answer: &'static str, by: &'static str) {
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", answer, by)]);
        }
    });
}

#[test]
fn a_plan_answered_run_gets_its_run_and_then_its_end_and_a_delivery_answered_merge_gets_the_commit() {
    let scene = Scene::new();
    deliver_with(&scene, "merge", "mem_joan");
    let all = records(&scene);
    assert_eq!(all.len(), 2, "one record for each question: {all:#?}");

    let plan = &all[0];
    assert_eq!((plan.question.as_str(), plan.task.as_str(), plan.kind.as_str()), ("apr_plan", "task_1", "plan"));
    assert_eq!(plan.run.as_deref(), Some(RUN), "the run the plan started");
    assert_eq!((plan.answer.as_deref(), plan.by.as_deref()), (Some("run"), Some("joan")));
    assert!(plan.answered_at.is_some() && plan.asked_at > 0);
    let outcome = plan.outcome.as_ref().unwrap();
    assert_eq!((outcome.what.as_str(), outcome.run.as_deref()), ("run", Some(RUN)));
    assert_eq!(outcome.ended.as_ref().map(|ended| ended.how.as_str()), Some("accepted"), "and how that run ended");

    let delivery = &all[1];
    assert_eq!((delivery.question.as_str(), delivery.task.as_str(), delivery.kind.as_str()), ("apr_d1", "task_1", "delivery"));
    assert_eq!(delivery.run.as_deref(), Some(RUN));
    assert_eq!((delivery.answer.as_deref(), delivery.by.as_deref()), (Some("merge"), Some("joan")));
    assert!(delivery.asked_at >= plan.asked_at);
    let merged = delivery.outcome.as_ref().unwrap();
    assert_eq!(merged.what, "merged");
    assert_eq!(merged.commit.as_deref(), Some(git(&scene.repo, &["rev-parse", "main"]).as_str()), "the commit the merge made on the target");
}

#[test]
fn a_delivery_answered_pull_request_gets_the_address_and_patch_gets_the_path() {
    let scene = Scene::new();
    scene.add_remote();
    scene.add_gh();
    deliver_with(&scene, "pull request", "mem_joan");
    let outcome = records(&scene)[1].outcome.clone().unwrap();
    assert_eq!((outcome.what.as_str(), outcome.address.as_deref()), ("pull_request", Some(PR_URL)));

    let scene = Scene::new();
    deliver_with(&scene, "patch", "mem_joan");
    let outcome = records(&scene)[1].outcome.clone().unwrap();
    assert_eq!(outcome.what, "patch");
    assert_eq!(outcome.path.as_deref(), Some(scene.patches()[0].display().to_string().as_str()));

    let scene = Scene::new();
    deliver_with(&scene, "leave it", "mem_joan");
    assert_eq!(records(&scene)[1].outcome.clone().unwrap().what, "left", "left on its branch");
}

#[test]
fn a_delivery_that_is_refused_or_fails_is_recorded_as_failed_with_one_line() {
    let scene = Scene::new();
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            std::fs::write(s.repo.join("b.txt"), "edited after the question\n").unwrap();
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_joan")]);
        }
    });
    let outcome = records(&scene)[1].outcome.clone().unwrap();
    assert_eq!(outcome.what, "failed");
    let why = outcome.why.unwrap();
    assert!(why.contains("uncommitted changes") && !why.contains('\n'), "{why}");
}

#[test]
fn a_delivery_left_to_its_deadline_is_recorded_as_expired() {
    let scene = Scene::new();
    let mut config = scene.config();
    config.deliver_wait = Duration::from_millis(1);
    scene.drive(&config, |_, calls| closed(calls));
    let all = records(&scene);
    assert_eq!(all[1].kind, "delivery");
    assert_eq!(all[1].answer, None, "nobody answered");
    assert_eq!(all[1].outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("expired"));
}

#[test]
fn a_question_withdrawn_without_an_answer_is_recorded_as_withdrawn() {
    let scene = Scene::new();
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "withdrawn", "", "")]);
        }
    });
    let delivery = &records(&scene)[1];
    assert_eq!(delivery.answer, None);
    assert_eq!(delivery.outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("withdrawn"));
}

#[test]
fn a_delivery_answer_from_someone_who_may_not_answer_is_kept_and_refused_and_the_question_asked_again_has_its_own_record() {
    let scene = Scene::new();
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_ana")]);
        }
        if asks >= 2 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_ana"), ("apr_d2", "answered", "patch", "mem_joan")]);
        }
    });
    let all = records(&scene);
    assert_eq!(all.len(), 3, "{all:#?}");
    assert_eq!((all[1].question.as_str(), all[1].by.as_deref(), all[1].answer.as_deref()), ("apr_d1", Some("ana"), Some("merge")));
    assert_eq!(all[1].outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("refused"));
    assert_eq!((all[2].question.as_str(), all[2].by.as_deref()), ("apr_d2", Some("joan")));
    assert_eq!(all[2].outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("patch"));
}

#[test]
fn a_run_that_fails_records_the_phase_it_failed_in_and_no_delivery_question_is_asked() {
    let scene = Scene::new();
    scene.write_log(true, &RunOutcome::Failed { phase: Some("build".into()), why: FailReason::CheckFailed { check: "tests".into() } });
    scene.drive(&scene.config(), |_, calls| closed(calls));
    let all = records(&scene);
    assert_eq!(all.len(), 1, "only the plan was asked about: {all:#?}");
    let ended = all[0].outcome.as_ref().unwrap().ended.clone().unwrap();
    assert_eq!((ended.how.as_str(), ended.phase.as_deref()), ("failed", Some("build")));
    assert!(ended.why.unwrap().contains("check_failed"));
}

#[test]
fn a_plan_answered_stop_is_recorded_as_stopped_by_the_person_and_starts_no_run() {
    let scene = Scene::new();
    scene.set("answers", "stop\n");
    scene.drive(&scene.config(), |_, calls| closed(calls));
    let all = records(&scene);
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].answer.as_deref(), all[0].run.as_deref()), (Some("stop"), None));
    let outcome = all[0].outcome.as_ref().unwrap();
    assert_eq!((outcome.what.as_str(), outcome.by.as_deref()), ("stopped", Some("joan")));
}

#[test]
fn a_secret_in_an_answer_is_taken_out_of_the_record() {
    let scene = Scene::new();
    scene.set("answers", "stop https://u:hunter2@h/x\n");
    let mut config = scene.config();
    // No feedback is invited, so words that are not `run` stop the task.
    config.max_feedback_rounds = 0;
    scene.drive(&config, |_, calls| closed(calls));
    let text = std::fs::read_to_string(scene.root().join("serve-state.json")).unwrap();
    assert!(!text.contains("hunter2"), "{text}");
    assert!(text.contains("[redacted]"), "{text}");
}

#[test]
fn the_records_are_printed_as_json_lines_oldest_first_and_a_missing_file_has_none_and_is_not_made() {
    let scene = Scene::new();
    let path = scene.root().join("serve-state.json");
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    let lines = crate::answer_lines(&path).unwrap();
    assert_eq!(lines.len(), 2);
    let parsed: Vec<serde_json::Value> = lines.iter().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!((parsed[0]["kind"].as_str(), parsed[0]["question"].as_str()), (Some("plan"), Some("apr_plan")));
    assert_eq!((parsed[1]["kind"].as_str(), parsed[1]["question"].as_str()), (Some("delivery"), Some("apr_d1")));
    assert!(parsed[0]["asked_at"].as_u64() <= parsed[1]["asked_at"].as_u64(), "oldest first");
    assert!(lines.iter().all(|line| !line.contains('\n')), "one line each");

    let missing = scene.root().join("no-folder").join("state.json");
    assert_eq!(crate::answer_lines(&missing).unwrap(), Vec::<String>::new());
    assert!(!missing.parent().unwrap().exists(), "reading made nothing");
}

#[test]
fn a_plan_answered_run_whose_runner_cannot_be_made_is_recorded_as_not_started_with_the_reason() {
    let scene = Scene::new();
    scene.fail_runner("no program to run it with https://u:hunter2@h/x");
    scene.drive(&scene.config(), |_, calls| closed(calls));
    assert_eq!(scene.runs.load(std::sync::atomic::Ordering::SeqCst), 0, "no run was made");
    let all = records(&scene);
    assert_eq!(all.len(), 1, "{all:#?}");
    assert_eq!(all[0].answer.as_deref(), Some("run"));
    let outcome = all[0].outcome.as_ref().expect("the record has an outcome");
    assert_eq!(outcome.what, "not_started");
    let why = outcome.why.as_deref().unwrap();
    assert!(why.contains("no program to run it with") && !why.contains("hunter2") && !why.contains('\n'), "{why}");
}

#[test]
fn a_reader_that_calls_answer_lines_all_the_while_a_writer_saves_always_reads_whole_lines_and_never_fewer_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("serve-state.json");
    // The writer is the one the loop uses: each change is a save of the whole state file.
    let writer = crate::state::StateFile::open(&path).unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    const RECORDS: u64 = 300;
    let reads = std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let (mut reads, mut most) = (0u64, 0usize);
            loop {
                let finished = done.load(std::sync::atomic::Ordering::SeqCst);
                let lines = crate::answer_lines(&path).unwrap_or_else(|fault| panic!("a read failed while the writer saved: {fault}"));
                for line in &lines {
                    let value: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("a line that is not whole JSON ({e}): {line}"));
                    assert!(value["question"].is_string() && value["kind"].is_string(), "{line}");
                }
                assert!(lines.len() >= most, "the number of records went down from {most} to {}", lines.len());
                most = lines.len();
                reads += 1;
                if finished {
                    return (reads, most);
                }
            }
        });
        for n in 0..RECORDS {
            let question = format!("apr_{n}");
            writer
                .answer_asked(crate::state::AnswerRecord { question: question.clone(), task: "task_1".into(), run: None, kind: "delivery".into(), asked_at: n, answer: None, by: None, answered_at: None, outcome: None })
                .unwrap();
            writer.answer_given(&question, "merge", "joan", n + 1).unwrap();
            writer.answer_outcome(&question, crate::state::AnswerOutcome::of("merged", n + 2)).unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        reader.join().unwrap()
    });
    assert_eq!(reads.1 as u64, RECORDS, "the last read saw every record");
    assert!(reads.0 > 1, "the reader read while the writer wrote ({} reads)", reads.0);
}
