//! Reading a run: refusals, facts, the target, the message, and the runner.

use super::*;
use nk_core::FaultKind;

#[test]
fn plan_reads_repo_branch_commits_and_stat_from_an_accepted_run() {
    let fx = Fx::with_run();
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.repo, fx.repo);
    assert_eq!(d.branch, fx.branch());
    assert_eq!(d.base_commit, fx.base);
    assert_eq!(d.outcome, Some(RunOutcome::Accepted));
    assert_eq!(d.commits.len(), 2);
    assert_eq!(d.commits[0].subject, "build step 1");
    assert_eq!(d.commits[1].subject, "build step 2");
    assert_eq!(d.commits[0].stat, Stat { files: 2, insertions: 2, deletions: 1 });
    assert_eq!(d.commits[1].stat, Stat { files: 1, insertions: 1, deletions: 0 });
    assert_eq!(d.totals, Stat { files: 3, insertions: 3, deletions: 1 });
    assert_eq!(d.branch_tip, git(&fx.repo, &["rev-parse", &fx.branch()]));
    let target = d.target.unwrap();
    assert_eq!(target.branch, "main");
    assert_eq!(target.moved, Moved::No);
    assert_eq!(target.commits_since_base, 0);
    assert!(matches!(target.merge, MergeCheck::Clean { .. }));
    assert_eq!(target.checkout, Checkout::Clean { path: fx.repo.clone() });
    assert!(d.warnings.is_empty(), "{:?}", d.warnings);
}

#[test]
fn plan_takes_a_run_folder_as_well_as_its_events_file() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    let d = plan(events.parent().unwrap(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(d.run, fx.run);
}

#[test]
fn plan_refuses_a_failed_a_cancelled_and_an_unfinished_run_unless_told_to_insist() {
    let fx = Fx::with_run();
    let failed = fx.log("failed", Some(RunOutcome::Failed { phase: Some("build".into()), why: FailReason::CheckFailed { check: "tests".into() } }));
    let cancelled = fx.log("cancelled", Some(RunOutcome::Cancelled));
    let unfinished = fx.log("unfinished", None);
    for (path, words) in [(&failed, "failed in phase build: check tests failed"), (&cancelled, "cancelled"), (&unfinished, "never finished")] {
        let err = plan(path, fx.patch_mode("x.patch"), &fx.settings()).unwrap_err();
        assert_eq!(err.kind, FaultKind::Invalid);
        assert!(err.message.contains("not accepted") && err.message.contains(words), "{}", err.message);
        let insist = Settings { allow_unaccepted: true, ..fx.settings() };
        let d = plan(path, fx.patch_mode("x.patch"), &insist).unwrap();
        assert!(d.warnings.iter().any(|w| w.contains("delivering it anyway")), "{:?}", d.warnings);
    }
}

#[test]
fn plan_refuses_when_the_run_branch_is_gone() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    git(&fx.repo, &["branch", "-q", "-D", &fx.branch()]);
    let err = plan(&events, fx.patch_mode("x.patch"), &fx.settings()).unwrap_err();
    assert!(err.message.contains("is gone"), "{}", err.message);
}

#[test]
fn plan_refuses_a_branch_with_no_commits_of_its_own() {
    let mut fx = Fx::new();
    fx.make_run(&[]);
    let err = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap_err();
    assert!(err.message.contains("holds nothing"), "{}", err.message);
}

#[test]
fn plan_warns_when_the_branch_lacks_a_commit_the_log_recorded() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    git(&fx.repo, &["checkout", "-q", &fx.branch()]);
    git(&fx.repo, &["commit", "-q", "--amend", "-m", "rewritten"]);
    git(&fx.repo, &["checkout", "-q", "main"]);
    let d = plan(&events, fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert!(d.warnings.iter().any(|w| w.contains("may have been rewritten")), "{:?}", d.warnings);
}

#[test]
fn plan_reports_a_moved_base_and_still_finds_a_clean_merge_when_changes_do_not_overlap() {
    let fx = Fx::with_run();
    commit(&fx.repo, &[("d.txt", "unrelated\n")], "someone else's work");
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    let t = d.target.unwrap();
    assert_eq!(t.moved, Moved::Yes);
    assert_eq!(t.commits_since_base, 1);
    assert!(matches!(t.merge, MergeCheck::Clean { .. }));
    assert!(d.warnings.iter().any(|w| w.contains("has moved")), "{:?}", d.warnings);
}

#[test]
fn plan_names_conflicting_files_and_changes_nothing() {
    let fx = Fx::with_run();
    commit(&fx.repo, &[("a.txt", "goodbye\n")], "main edits the same line");
    let events = fx.accepted();
    let before = snapshot(&fx.repo);
    let d = plan(&events, fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().merge, MergeCheck::Conflicts { files: vec!["a.txt".into()] });
    assert!(d.refusal().unwrap().contains("would conflict in: a.txt"));
    assert_eq!(snapshot(&fx.repo), before);
}

#[test]
fn plan_notices_that_the_target_already_has_the_work() {
    let fx = Fx::with_run();
    git(&fx.repo, &["merge", "-q", "--ff-only", &fx.branch()]);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().merge, MergeCheck::AlreadyIn);
    assert!(d.refusal().unwrap().contains("already has this work"));
}

/// The old rule (the mission's base, the remote's default branch, the current branch) is only
/// ever a guess, so since round 4 it is used for a patch of a run that wrote no place down and
/// for nothing that lands on a branch: a patch shows what it would have been.
#[test]
fn plan_finds_the_target_from_the_remotes_default_branch_when_the_mission_named_no_base() {
    let mut fx = Fx::with_run();
    fx.spec_base = None;
    fx.add_remote();
    git(&fx.repo, &["checkout", "-q", "-b", "side"]);
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(d.target.unwrap().branch, "main");
    assert_eq!(d.remote.as_deref(), Some("origin"));
}

#[test]
fn plan_falls_back_to_the_current_branch_with_no_remote_and_no_base() {
    let mut fx = Fx::with_run();
    fx.spec_base = None;
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(d.target.unwrap().branch, "main");
    assert_eq!(d.remote, None);
}

#[test]
fn a_patch_needs_no_target_but_a_merge_does() {
    let mut fx = Fx::with_run();
    fx.spec_base = Some("a-commit-that-is-not-a-branch".into());
    git(&fx.repo, &["checkout", "-q", "--detach"]);
    let events = fx.accepted();
    let patch = plan(&events, fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert!(patch.target.is_none());
    let err = plan(&events, fx.merge_mode_unnamed(MergeStyle::Squash), &fx.settings()).unwrap_err();
    assert!(err.message.contains("which branch"), "{}", err.message);
}

// ------------------------------------------------- a target the run wrote down

/// Opens a run log again after `Fx::log` closed it. The lock file can stay held for a moment
/// by a `git` another test thread started at that instant (a child briefly holds a copy of
/// every open file), so this tries for a couple of seconds before giving up.
fn reopen(path: &Path) -> RunLog {
    for _ in 0..80 {
        if let Ok(log) = RunLog::open(path) {
            return log;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    RunLog::open(path).unwrap()
}

/// The fixture's run log, then the place the run wrote down, then its end. A log in this order
/// is what the engine writes: the place comes after the workspace is ready.
fn log_with_place(fx: &Fx, tag: &str, target: Option<&str>, target_commit: Option<&str>) -> PathBuf {
    let path = fx.log(tag, None);
    let log = reopen(&path);
    log.emit(
        None,
        None,
        EventKind::PlaceRecorded {
            repository: None,
            machine: None,
            base_ref: Some("main".into()),
            target: target.map(str::to_string),
            target_commit: target_commit.map(str::to_string),
        },
    )
    .unwrap();
    log.emit(None, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }).unwrap();
    path
}

#[test]
fn plan_takes_the_target_the_run_wrote_down_before_the_old_rule() {
    let fx = Fx::with_run();
    // The mission says `main`; the run wrote down that its work lands in `release`.
    git(&fx.repo, &["branch", "release", "main"]);
    let without = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(without.target.unwrap().branch, "main", "the old rule, for a run that wrote nothing down (a patch lands nowhere)");

    let events = log_with_place(&fx, "placed", Some("release"), None);
    let d = plan(&events, fx.merge_mode_unnamed(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.unwrap().branch, "release");
}

#[test]
fn into_beats_the_target_the_run_wrote_down() {
    let fx = Fx::with_run();
    git(&fx.repo, &["branch", "release", "main"]);
    git(&fx.repo, &["branch", "other", "main"]);
    let events = log_with_place(&fx, "placed", Some("release"), None);
    let mode = Mode::Merge { style: MergeStyle::Squash, target: Some("other".into()) };
    let d = plan(&events, mode, &fx.settings()).unwrap();
    assert_eq!(d.target.unwrap().branch, "other");
}

#[test]
fn a_target_the_run_wrote_down_that_is_gone_is_an_error_not_a_quiet_change_of_branch() {
    let fx = Fx::with_run();
    let events = log_with_place(&fx, "placed", Some("deleted-since"), None);
    let err = plan(&events, fx.merge_mode_unnamed(MergeStyle::Squash), &fx.settings()).unwrap_err();
    assert!(err.message.contains("deleted-since"), "{}", err.message);
}

/// A repository whose `main` is one commit behind the run's base commit, as when the run started
/// from the remote's fresher copy of the branch. Returns the fixture and the commit `main` is at.
fn main_behind_the_base() -> (Fx, String) {
    let mut fx = Fx::new();
    let behind = git(&fx.repo, &["rev-parse", "HEAD"]);
    commit(&fx.repo, &[("fresh.txt", "from the remote\n")], "the remote's newer commit");
    fx.make_run(&[&[("a.txt", "hello\n")]]);
    git(&fx.repo, &["reset", "-q", "--hard", &behind]);
    (fx, behind)
}

#[test]
fn moved_is_measured_against_the_commit_the_run_wrote_down() {
    let (fx, behind) = main_behind_the_base();
    assert_ne!(behind, fx.base);

    // Old rule: main is not at the base commit, so it looks moved though nothing happened to it.
    let old = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(old.target.unwrap().moved, Moved::Yes);
    assert!(old.warnings.iter().any(|w| w.contains("has moved")), "{:?}", old.warnings);

    // Written down at the start: main was at `behind` then and is still there.
    let events = log_with_place(&fx, "placed", Some("main"), Some(&behind));
    let d = plan(&events, fx.merge_mode_unnamed(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.unwrap().moved, Moved::No);
    assert!(!d.warnings.iter().any(|w| w.contains("has moved")), "{:?}", d.warnings);
}

#[test]
fn moved_is_true_when_the_target_is_not_where_the_run_wrote_it_down() {
    let (fx, behind) = main_behind_the_base();
    let events = log_with_place(&fx, "placed", Some("main"), Some(&behind));
    commit(&fx.repo, &[("d.txt", "after the run started\n")], "someone else's work");
    let d = plan(&events, fx.merge_mode_unnamed(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.unwrap().moved, Moved::Yes);
    assert!(d.warnings.iter().any(|w| w.contains("has moved")), "{:?}", d.warnings);
}

#[test]
fn a_target_written_down_without_a_commit_is_measured_from_the_base_commit_as_before() {
    let fx = Fx::with_run();
    commit(&fx.repo, &[("d.txt", "unrelated\n")], "someone else's work");
    let events = log_with_place(&fx, "placed", Some("main"), None);
    let d = plan(&events, fx.merge_mode_unnamed(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.unwrap().moved, Moved::Yes);
}

/// Round 2 changed this one. Round 1 measured `--into other` from the run's base commit, which
/// called an unchanged `other` "moved" only because it is not at that commit. The commit the
/// run wrote down belongs to its own branch, and for any other branch nothing was written down,
/// so no claim is made (see `round2_cases`).
#[test]
fn the_commit_written_down_belongs_to_its_own_branch_so_into_another_branch_has_nothing_to_have_moved_from() {
    let (fx, behind) = main_behind_the_base();
    git(&fx.repo, &["branch", "other", "main"]);
    let events = log_with_place(&fx, "placed", Some("main"), Some(&behind));
    let mode = Mode::Merge { style: MergeStyle::Squash, target: Some("other".into()) };
    let d = plan(&events, mode, &fx.settings()).unwrap();
    // `other` is at `behind`, the run's base is the commit after it. That is not a move.
    assert_eq!(d.target.unwrap().moved, Moved::No);
    assert!(!d.warnings.iter().any(|w| w.contains("has moved")), "{:?}", d.warnings);
}

#[test]
fn a_pull_request_whose_remote_copy_is_still_at_the_base_commit_has_not_moved_whatever_was_written_down() {
    let fx = Fx::with_run();
    fx.add_remote();
    let tip = git(&fx.repo, &["rev-parse", "main"]);
    // What was written down is not what the remote's copy is at; the run may have started from
    // the remote's copy, which is still where the run's base commit is.
    let events = log_with_place(&fx, "placed", Some("main"), Some("0000000000000000000000000000000000000000"));
    let d = plan(&events, fx.pr_mode(), &fx.settings()).unwrap();
    let t = d.target.unwrap();
    assert_eq!(t.reference, "refs/remotes/origin/main");
    assert_eq!(t.tip, tip);
    assert_eq!(t.moved, Moved::CannotTell, "nothing was written down for the remote's copy, so nothing is claimed either way");
    assert!(!d.warnings.iter().any(|w| w.contains("has moved")), "{:?}", d.warnings);
}

// --------------------------------------------------------------------- message

#[test]
fn the_message_says_what_each_phase_was_for_the_checks_the_warnings_the_run_and_the_cost() {
    let fx = Fx::with_run();
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(d.message.subject, "Add greeting");
    let body = &d.message.body;
    assert!(body.contains("What was done:\n- build (work): Add a greeting to a.txt so that `grep hello a.txt` succeeds."), "{body}");
    assert!(!body.contains("Keep it short"), "only the first line of an objective is quoted: {body}");
    assert!(body.contains("- review (review): Review the greeting change for correctness"), "{body}");
    assert!(body.contains("Checks that passed:\n- build: tests"), "{body}");
    assert!(body.contains("Review warnings:\n- review: Name is hard-coded"), "{body}");
    assert!(body.contains(&format!("Run: {}\nCost: $0.50", fx.run)), "{body}");
    let message = d.message.commit_message();
    assert!(message.starts_with("Add greeting\n\nWhat was done:"), "{message}");
    assert!(message.ends_with("Cost: $0.50\n"), "{message}");
}

#[test]
fn the_message_says_unknown_when_an_attempt_reported_no_cost() {
    let mut fx = Fx::with_run();
    fx.cost = None;
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert!(d.message.body.ends_with("Cost: unknown"), "{}", d.message.body);
}

#[test]
fn the_message_of_a_delivery_that_insists_marks_phases_that_did_not_pass() {
    let fx = Fx::with_run();
    let failed = fx.log("failed", Some(RunOutcome::Failed { phase: Some("build".into()), why: FailReason::CheckFailed { check: "tests".into() } }));
    let insist = Settings { allow_unaccepted: true, ..fx.settings() };
    let d = plan(&failed, fx.patch_mode("x.patch"), &insist).unwrap();
    assert!(d.message.body.contains("- build (work, failed):"), "{}", d.message.body);
    assert!(d.message.body.contains("- review (review, pending):"), "{}", d.message.body);
    assert!(!d.message.body.contains("Checks that passed"), "{}", d.message.body);
}

#[test]
fn text_helpers_cut_collapse_and_name_things() {
    use crate::message::{one_line, short_run, slug};
    assert_eq!(one_line("  Add   a\tgreeting \nsecond line", 100), "Add a greeting");
    assert_eq!(one_line("abcdefghij", 5), "abcde…");
    assert_eq!(one_line("héllo wörld", 4), "héll…");
    assert_eq!(one_line("", 5), "");
    assert_eq!(slug("Add: the Greeting!! (v2)", 40), "add-the-greeting-v2");
    assert_eq!(slug("¡¡¡", 40), "");
    assert_eq!(slug("a very long title that goes on and on and on", 12), "a-very-long");
    assert_eq!(short_run(&RunId::new(1, 0xabcd_ef12)), SHORT);
    assert_eq!(short_run(&RunId::from("odd")), "odd");
}

#[test]
fn the_pull_request_branch_has_a_readable_name() {
    use crate::plan::pr_branch_name;
    let run = RunId::new(1_700_000_000_000, 0xabcd_ef12);
    assert_eq!(pr_branch_name("Add greeting", &run), pr_name());
    assert_eq!(pr_branch_name("???", &run), format!("nk/{SHORT}"));
}

#[test]
fn dry_run_text_quotes_what_a_shell_would_need_quoted() {
    let run = DryRun {
        steps: vec![Step {
            note: "say it".into(),
            argv: vec!["gh".into(), "--title=it's here".into(), "two words".into()],
            cwd: Some(PathBuf::from("/tmp/my repo")),
            stdout_to: Some(PathBuf::from("/tmp/out.patch")),
        }],
        refusal: None,
    };
    assert_eq!(run.render(), "# say it\n$ cd '/tmp/my repo' && gh '--title=it'\\''s here' 'two words' > /tmp/out.patch\n");
}

// ------------------------------------------------------------------ the runner

#[test]
fn a_call_that_runs_too_long_is_stopped_with_a_timeout_fault() {
    use crate::cmd::Runner;
    let dir = tempfile::tempdir().unwrap();
    let runner = Runner { program: PathBuf::from("sleep"), env: vec![], timeout: Duration::from_millis(200) };
    let started = std::time::Instant::now();
    let err = runner.cmd(dir.path(), &["30"]).run().err().unwrap();
    assert_eq!(err.kind, FaultKind::Timeout);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_failed_call_reports_what_the_program_said() {
    use crate::cmd::Runner;
    let dir = tempfile::tempdir().unwrap();
    let runner = Runner { program: PathBuf::from("git"), env: vec![], timeout: Duration::from_secs(30) };
    let err = runner.cmd(dir.path(), &["rev-parse", "--verify", "nope"]).must().unwrap_err();
    assert_eq!(err.kind, FaultKind::Io);
    assert!(err.message.contains("git rev-parse --verify nope") && err.message.contains("exit"), "{}", err.message);
}
