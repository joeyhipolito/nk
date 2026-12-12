//! Tests for a reviewer that may run things (`ReviewAccess::MayRun`), and for `ReadOnly`, which
//! must go on giving exactly what it gave before.
//!
//! The scripted workspace answers `tracked_changed` and `discard_changes` from queues, in the
//! order the engine calls them. A work attempt calls `discard_changes` once after its checks (no
//! baseline in these tests); a reviewer run under `MayRun` calls `tracked_changed` and then
//! `discard_changes`; under `ReadOnly` it calls only `discard_changes`.

use super::*;

/// A harness whose reviewers may run things.
fn may_run() -> Harness {
    let mut h = Harness::new();
    h.policy.review_access = ReviewAccess::MayRun;
    h
}

/// Scripts what each call to `tracked_changed` answers, in order of calling.
fn script_tracked(h: &Harness, answers: Vec<Outcome<bool>>) {
    *h.workspaces.tracked.lock().unwrap() = answers.into();
}

/// How many scripted `tracked_changed` answers have not been asked for yet.
fn tracked_left(h: &Harness) -> usize {
    h.workspaces.tracked.lock().unwrap().len()
}

/// Every note of this level as (attempt, message), in order.
fn notes(h: &Harness, level: Level) -> Vec<(Option<u32>, String)> {
    h.events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Note { level: l, message } if l == level => Some((e.attempt, message)),
            _ => None,
        })
        .collect()
}

const REVIEW_TAIL: [&str; 7] = [
    "phase_started:review",
    "attempt_started:review",
    "attempt_finished:review",
    "note:review",
    "review_finished:review",
    "phase_finished:review",
    "run_finished",
];

// ---------------------------------------------------------------- the setting

#[test]
fn the_default_policy_keeps_reviewers_read_only() {
    assert_eq!(Policy::default().review_access, ReviewAccess::ReadOnly);
    assert_eq!(ReviewAccess::default(), ReviewAccess::ReadOnly);
}

#[test]
fn may_run_starts_the_reviewer_as_a_writer_and_read_only_starts_it_as_a_reader() {
    let h = may_run();
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
    assert!(h.worker.requests_for("review")[0].may_write, "a reviewer that may run things is started as a writer");
    assert!(h.worker.requests_for("build")[0].may_write);

    let h = Harness::new();
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
    assert!(!h.worker.requests_for("review")[0].may_write, "the default is read-only");
}

// ---------------------------------------------------------------- what the reviewer leaves behind

#[test]
fn leftovers_without_a_tracked_change_are_thrown_away_with_a_note_and_the_verdict_counts() {
    let h = may_run();
    // Calls: build's checks (nothing), then the reviewer's run (new files from a test run).
    h.script_discards(vec![Ok(false), Ok(true)]);
    script_tracked(&h, vec![Ok(false)]);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(&h.seq()[8..], REVIEW_TAIL);
    assert_eq!(h.worker.requests_for("review").len(), 1, "no second run was needed");
    assert_eq!(h.discard_calls(), 2);
    assert_eq!(tracked_left(&h), 0, "the workspace was asked");
    let info = notes(&h, Level::Info);
    assert_eq!(info.len(), 1, "{info:?}");
    assert_eq!(info[0].0, Some(1), "the note belongs to the reviewer's attempt");
    assert!(info[0].1.contains("left behind") && info[0].1.contains("thrown away"), "{}", info[0].1);
    assert!(notes(&h, Level::Warn).is_empty(), "nothing was wrong with the verdict");
    assert_eq!(h.verdicts(), [(vec![], vec![])]);
}

#[test]
fn nothing_left_behind_means_no_note() {
    let h = may_run();
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
    assert_eq!(
        &h.seq()[8..],
        [
            "phase_started:review",
            "attempt_started:review",
            "attempt_finished:review",
            "review_finished:review",
            "phase_finished:review",
            "run_finished",
        ]
    );
    assert_eq!(h.discard_calls(), 2, "the workspace is swept after the reviewer even when it is already clean");
}

#[test]
fn blockers_from_a_reviewer_that_left_files_behind_still_count() {
    let mut h = may_run();
    h.policy.review_rounds = 0;
    h.script_discards(vec![Ok(false), Ok(true)]);
    h.worker.script("review", vec![Step::says(BLOCKED)]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["missing tests"]) }
    );
    assert_eq!(h.verdicts(), [(vec!["missing tests".to_string()], vec!["style".to_string()])]);
}

#[test]
fn a_tracked_change_throws_everything_away_drops_the_verdict_and_reruns_with_a_hint() {
    let h = may_run();
    // Run 1 would block, but it edited a tracked file, so its verdict must not send work back.
    script_tracked(&h, vec![Ok(true), Ok(false)]);
    h.script_discards(vec![Ok(false), Ok(true), Ok(false)]);
    h.worker.script("review", vec![Step::says(BLOCKED), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("build").len(), 1, "the dropped verdict did not send the work back");
    assert_eq!(h.verdicts(), [(vec![], vec![])], "only the second run's verdict was read");
    assert_eq!(h.discard_calls(), 3, "everything was thrown away after the tracked change, and after the rerun");
    let seq = h.seq();
    let at = seq.iter().position(|s| s == "note:review").expect("a note");
    assert_eq!(
        &seq[at - 1..at + 2],
        ["attempt_finished:review", "note:review", "attempt_started:review"],
        "the note comes between the two reviewer runs: {seq:?}"
    );
    let warn = notes(&h, Level::Warn);
    assert_eq!(warn.len(), 1, "{warn:?}");
    assert!(warn[0].1.contains("tracked files changed"), "{}", warn[0].1);
    assert!(warn[0].1.contains("verdict is not used"), "{}", warn[0].1);
    assert!(notes(&h, Level::Info).is_empty(), "the tracked-change case is not the leftovers case");

    let requests = h.worker.requests_for("review");
    assert_eq!(requests.len(), 2);
    let retry = &requests[1].prompt;
    assert!(retry.contains("left tracked files changed"), "the hint says what happened: {retry}");
    assert!(retry.contains("put back anything you edit"), "the hint says what to do: {retry}");
    // ...and, since git cannot write in the workspace, how to put a file back.
    // (The standing rules say it as well, so look at the hint's own section.)
    let (_, failed) = retry.split_once("## What failed last time\n\n").expect("the hint's section");
    let failed = failed.split("\n## ").next().unwrap();
    assert!(failed.contains("git cannot write here") && failed.contains("`git show HEAD:<file> > <file>`"), "{failed}");
    // The executable bit comes back with the other way too.
    assert!(failed.contains("`git diff HEAD -- <file> | git apply -R`"), "{failed}");
    assert!(retry.contains("What failed last time"));
    assert!(requests[1].may_write, "the rerun is a writer too");
}

#[test]
fn a_second_tracked_change_ends_as_an_unreadable_review() {
    let h = may_run();
    script_tracked(&h, vec![Ok(true), Ok(true)]);
    h.script_discards(vec![Ok(false), Ok(true), Ok(true)]);
    h.worker.script("review", vec![Step::says(CLEAN), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable });
    assert_eq!(h.worker.requests_for("review").len(), 2, "one more try, then stop");
    assert!(h.verdicts().is_empty(), "no verdict from a run that changed tracked files was used");
    assert_eq!(notes(&h, Level::Warn).len(), 2);
}

#[test]
fn a_verdict_file_left_by_a_run_that_changed_tracked_files_is_not_read_either() {
    let mut h = may_run();
    h.policy.review_rounds = 0;
    // Run 1 writes a clean verdict file and edits a tracked file. Run 2 blocks. Only run 2 counts.
    script_tracked(&h, vec![Ok(true), Ok(false)]);
    h.worker.script("review", vec![Step::verdict(CLEAN), Step::says(BLOCKED)]);
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["missing tests"]) }
    );
    assert_eq!(h.verdicts(), [(vec!["missing tests".to_string()], vec!["style".to_string()])]);
    assert!(!h.dir.path().join(".nk/review.json").exists(), "the dropped verdict file is gone");
}

// ---------------------------------------------------------------- faults and cancel

#[test]
fn a_fault_from_tracked_changed_fails_the_review_as_internal_and_throws_nothing_away_blindly() {
    let h = may_run();
    script_tracked(&h, vec![Err(Fault::io("git status broke"))]);
    h.worker.script("review", vec![Step::says(CLEAN), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());

    let RunOutcome::Failed { phase, why: FailReason::Internal { detail } } = &summary.outcome else {
        panic!("not an internal failure: {:?}", summary.outcome)
    };
    assert_eq!(phase.as_ref().map(PhaseId::as_str), Some("review"));
    assert!(detail.contains("git status broke"), "{detail}");
    assert_eq!(h.worker.requests_for("review").len(), 1, "no second try after a fault");
    assert!(h.verdicts().is_empty(), "the verdict was not used");
    assert_eq!(h.discard_calls(), 1, "only build's own clean-up: nothing was thrown away without knowing");
    assert_eq!(notes(&h, Level::Error).len(), 1);
    assert!(notes(&h, Level::Error)[0].1.contains("git status broke"));
}

#[test]
fn a_fault_from_discard_changes_fails_the_review_as_internal() {
    let h = may_run();
    h.script_discards(vec![Ok(false), Err(Fault::io("git clean broke"))]);
    h.worker.script("review", vec![Step::says(CLEAN), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());

    let RunOutcome::Failed { phase, why: FailReason::Internal { detail } } = &summary.outcome else {
        panic!("not an internal failure: {:?}", summary.outcome)
    };
    assert_eq!(phase.as_ref().map(PhaseId::as_str), Some("review"));
    assert!(detail.contains("git clean broke"), "{detail}");
    assert_eq!(h.worker.requests_for("review").len(), 1);
    assert!(h.verdicts().is_empty());
}

#[test]
fn a_fault_from_discard_changes_after_a_tracked_change_also_fails_the_review() {
    let h = may_run();
    script_tracked(&h, vec![Ok(true)]);
    h.script_discards(vec![Ok(false), Err(Fault::io("git reset broke"))]);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert!(
        matches!(&summary.outcome, RunOutcome::Failed { why: FailReason::Internal { detail }, .. } if detail.contains("git reset broke")),
        "{:?}",
        summary.outcome
    );
}

#[test]
fn cancelling_a_reviewer_that_may_run_things_cancels_the_run_and_still_sweeps_the_workspace() {
    let h = may_run();
    script_tracked(&h, vec![Ok(true)]);
    h.script_discards(vec![Ok(false), Ok(true)]);
    h.worker.script("review", vec![Step::cancelling()]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert_eq!(h.worker.requests_for("review").len(), 1);
    assert_eq!(h.discard_calls(), 2, "what the cancelled reviewer left was thrown away");
    assert!(notes(&h, Level::Warn).is_empty(), "a cancel is not a reviewer that broke the rules");
    let seq = h.seq();
    assert_eq!(&seq[seq.len() - 2..], ["phase_finished:review", "run_finished"]);
}

// ---------------------------------------------------------------- the prompt

#[test]
fn only_a_reviewer_that_may_run_things_is_told_so() {
    let h = may_run();
    h.worker.script("review", vec![Step::says(BLOCKED), Step::says(CLEAN)]);
    h.run(&build_and_review());
    for request in h.worker.requests_for("review") {
        let text = &request.prompt;
        assert!(text.contains("## What you may run"), "{text}");
        assert!(text.contains("Leave every tracked file exactly as it is committed"), "{text}");
        assert!(!text.contains("run no command that changes anything"), "{text}");
        assert!(text.contains("END your final message with one JSON object"), "{text}");
    }
    for request in h.worker.requests_for("build") {
        assert!(!request.prompt.contains("What you may run"), "a work prompt is not changed: {}", request.prompt);
    }

    let h = Harness::new();
    h.worker.script("review", vec![Step::says(CLEAN)]);
    h.run(&build_and_review());
    for request in h.worker.requests.lock().unwrap().iter() {
        assert!(!request.prompt.contains("What you may run"), "{}: {}", request.phase, request.prompt);
    }
}

#[test]
fn the_work_prompts_are_the_same_under_either_setting() {
    // Each harness has its own temporary workspace folder, which the prompt names: compare with
    // that name taken out.
    let prompts = |h: &Harness| -> Vec<String> {
        h.worker.script("review", vec![Step::says(BLOCKED), Step::says(CLEAN)]);
        h.run(&build_and_review());
        let folder = h.dir.path().display().to_string();
        h.worker.requests_for("build").into_iter().map(|r| r.prompt.replace(&folder, "<workspace>")).collect()
    };
    let (read_only, may_run) = (prompts(&Harness::new()), prompts(&may_run()));
    assert_eq!(read_only.len(), 2, "the first run and the rework");
    assert_eq!(read_only, may_run);
}

// ---------------------------------------------------------------- read-only is unchanged

#[test]
fn read_only_never_asks_the_workspace_about_tracked_files_and_keeps_its_old_note_and_hint() {
    let h = Harness::new();
    // A scripted answer that would change everything if the engine looked at it.
    script_tracked(&h, vec![Ok(true), Ok(true), Ok(true)]);
    h.script_discards(vec![Ok(false), Ok(true), Ok(false)]);
    h.worker.script("review", vec![Step::says(BLOCKED), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(tracked_left(&h), 3, "tracked_changed was never called");
    assert_eq!(
        notes(&h, Level::Warn),
        [(
            None,
            "the reviewer changed files in the workspace; the changes were thrown away and its verdict is not used"
                .to_string()
        )]
    );
    let retry = &h.worker.requests_for("review")[1].prompt;
    assert!(
        retry.contains(
            "Your previous run changed files in the workspace. They were thrown away and your verdict was not used. \
             A review must change no file: give your verdict again without changing anything. End your final message \
             with the JSON verdict."
        ),
        "{retry}"
    );
    assert!(!h.worker.requests_for("review")[0].may_write);
}

#[test]
fn read_only_events_for_a_clean_review_are_exactly_what_they_were() {
    let h = Harness::new();
    h.worker.script("review", vec![Step::says(CLEAN)]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
    assert_eq!(
        h.seq(),
        [
            "run_started",
            "workspace_ready",
            "phase_started:build",
            "attempt_started:build",
            "attempt_finished:build",
            "check_started:build",
            "check_finished:build",
            "phase_finished:build",
            "phase_started:review",
            "attempt_started:review",
            "attempt_finished:review",
            "review_finished:review",
            "phase_finished:review",
            "run_finished",
        ]
    );
    assert_eq!(h.discard_calls(), 2);
}
