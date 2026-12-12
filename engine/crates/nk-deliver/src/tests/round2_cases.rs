//! `nk-context` round 2, item 6: "the target branch has moved since the run started" is said
//! only about a branch the run wrote something down for. Round 3 (items 5, 6 and 7): a place with
//! no target is not guessed at, a remote whose name has a slash gives the right branch, and a
//! pull request fetches the remote's branch and makes no claim the run cannot back. Round 4
//! (items 7 and 8): a run with no place at all is not guessed at either, and "moved" is yes, no or
//! cannot tell.

use super::*;
use nk_core::RunOutcome;

/// Opens a run log again after `Fx::log` closed it (see `plan_cases::reopen`).
fn reopen(path: &Path) -> RunLog {
    for _ in 0..80 {
        if let Ok(log) = RunLog::open(path) {
            return log;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    RunLog::open(path).unwrap()
}

/// The fixture's run log, then the place the run wrote down (`target` may be none), then its end.
fn log_with_optional_place(fx: &Fx, tag: &str, target: Option<&str>, target_commit: Option<&str>) -> PathBuf {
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

/// The fixture's run log, then the place the run wrote down, then its end.
fn log_with_place(fx: &Fx, tag: &str, target: &str, target_commit: Option<&str>) -> PathBuf {
    log_with_optional_place(fx, tag, Some(target), target_commit)
}

fn has_moved_warning(warnings: &[String]) -> bool {
    warnings.iter().any(|w| w.contains("the target branch has moved since the run started"))
}

fn cannot_tell_lines(warnings: &[String]) -> Vec<&String> {
    warnings.iter().filter(|w| w.contains("cannot be told")).collect()
}

/// A repository with a `release` branch one commit behind `main`, and a run that branched off
/// `main`. Returns the fixture and the commit `release` is at (which is not the run's base).
fn release_behind_main() -> (Fx, String) {
    let mut fx = Fx::new();
    git(&fx.repo, &["branch", "release"]);
    let release = git(&fx.repo, &["rev-parse", "release"]);
    commit(&fx.repo, &[("later.txt", "main moved on\n")], "main moves on");
    fx.make_run(&[&[("a.txt", "hello\n")]]);
    assert_ne!(release, fx.base);
    (fx, release)
}

#[test]
fn into_another_branch_than_the_one_written_down_makes_no_moved_claim() {
    let (fx, release) = release_behind_main();
    // The run wrote down that its work lands in `main`, at the base commit.
    let events = log_with_place(&fx, "placed", "main", Some(&fx.base));
    let mode = Mode::Merge { style: MergeStyle::Squash, target: Some("release".into()) };
    let d = plan(&events, mode, &fx.settings()).unwrap();
    let target = d.target.as_ref().unwrap();
    assert_eq!((target.branch.as_str(), target.tip.as_str()), ("release", release.as_str()));
    assert_eq!(target.moved, Moved::No, "nothing was written down for `release`, so nothing can have moved");
    assert!(!has_moved_warning(&d.warnings), "{:?}", d.warnings);
}

#[test]
fn the_branch_that_was_written_down_still_says_moved_when_it_did() {
    let (fx, _release) = release_behind_main();
    let events = log_with_place(&fx, "placed", "main", Some(&fx.base));
    commit(&fx.repo, &[("d.txt", "after the run started\n")], "someone else's work");
    let d = plan(&events, fx.merge_mode_unnamed(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().moved, Moved::Yes);
    assert!(has_moved_warning(&d.warnings), "{:?}", d.warnings);
}

#[test]
fn a_run_that_wrote_nothing_down_is_still_measured_against_its_base_commit() {
    let (fx, _release) = release_behind_main();
    let mode = Mode::Merge { style: MergeStyle::Squash, target: Some("release".into()) };
    let d = plan(&fx.accepted(), mode, &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().moved, Moved::Yes, "named by the person, measured from the base commit, for a log with no place");
}

#[test]
fn a_pull_request_makes_no_moved_claim_for_a_run_that_wrote_a_place_down() {
    // Round 2 warned here, comparing the remote's branch with the commit the run wrote down from
    // the branch here. The two are different things (the remote's copy can be behind the one here
    // with nothing having moved), and the run wrote down nothing for the remote's copy, so a pull
    // request says nothing about "moved" for such a run.
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    let events = log_with_place(&fx, "placed", "main", Some(&fx.base));
    commit(&fx.repo, &[("d.txt", "after the run started\n")], "someone else's work");
    git(&fx.repo, &["push", "-q", "origin", "main"]);
    assert_ne!(branch_on_remote(&bare, "main").unwrap(), fx.base);
    let d = plan(&events, fx.pr_mode_unnamed(), &fx.settings_with_gh()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().moved, Moved::CannotTell);
    assert!(!has_moved_warning(&d.warnings), "{:?}", d.warnings);
}

#[test]
fn a_pull_request_of_a_run_that_wrote_a_place_down_cannot_tell_even_when_the_remote_is_behind_the_base_commit() {
    // The run started from the remote's fresher copy of `main`; `main` here (and on the remote)
    // is where it was written down, behind the run's base commit. Nothing is claimed.
    let mut fx = Fx::new();
    let behind = git(&fx.repo, &["rev-parse", "HEAD"]);
    commit(&fx.repo, &[("fresh.txt", "from the remote\n")], "the remote's newer commit");
    fx.make_run(&[&[("a.txt", "hello\n")]]);
    git(&fx.repo, &["reset", "-q", "--hard", &behind]);
    fx.add_remote();
    assert_ne!(behind, fx.base);
    let events = log_with_place(&fx, "placed", "main", Some(&behind));
    let d = plan(&events, fx.pr_mode_unnamed(), &fx.settings_with_gh()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().moved, Moved::CannotTell, "no remote commit was written down to compare with");
    assert!(!has_moved_warning(&d.warnings), "{:?}", d.warnings);
    // Without anything written down, the old comparison with the base commit says moved (main is
    // not at the base commit), for a branch the person named.
    let old = plan(&fx.accepted(), fx.pr_mode(), &fx.settings_with_gh()).unwrap();
    assert_eq!(old.target.as_ref().unwrap().moved, Moved::Yes);
}

#[test]
fn a_pull_request_into_another_branch_than_the_written_down_one_makes_no_moved_claim() {
    let (fx, _release) = release_behind_main();
    fx.add_remote();
    git(&fx.repo, &["push", "-q", "origin", "release"]);
    let events = log_with_place(&fx, "placed", "main", Some(&fx.base));
    let mode = Mode::PullRequest { target: Some("release".into()), remote: None };
    let d = plan(&events, mode, &fx.settings_with_gh()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().moved, Moved::CannotTell);
    assert!(!has_moved_warning(&d.warnings), "{:?}", d.warnings);
}

// ------------------------------------------------------------ round 3, item 5: no guessing

#[test]
fn a_place_with_no_target_is_refused_for_a_merge_and_a_pull_request_and_asks_for_into() {
    let fx = Fx::with_run();
    fx.add_remote();
    let events = log_with_optional_place(&fx, "recovered", None, None);
    // The branch checked out in the repository is `main`, which the old rule would pick: it must not.
    for mode in [fx.merge_mode_unnamed(MergeStyle::Squash), fx.pr_mode_unnamed()] {
        let Err(fault) = plan(&events, mode, &fx.settings_with_gh()) else {
            panic!("a run with no landing target must be refused");
        };
        assert!(fault.message.contains("--into") && fault.message.contains("will not guess"), "{}", fault.message);
    }
}

#[test]
fn into_names_the_branch_for_a_run_whose_place_has_no_target() {
    let fx = Fx::with_run();
    let events = log_with_optional_place(&fx, "recovered", None, None);
    let mode = Mode::Merge { style: MergeStyle::Squash, target: Some("main".into()) };
    let d = plan(&events, mode, &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().branch, "main");
}

#[test]
fn a_patch_for_a_run_whose_place_has_no_target_is_made_without_one() {
    let fx = Fx::with_run();
    let events = log_with_optional_place(&fx, "recovered", None, None);
    let d = plan(&events, fx.patch_mode("out.patch"), &fx.settings()).unwrap();
    assert!(d.target.is_none(), "a patch does not choose a branch either");
}

// ------------------------------------------------- round 4, item 7: a run with no place at all

#[test]
fn a_run_with_no_place_at_all_is_refused_for_a_merge_and_a_pull_request_until_into_names_a_branch() {
    let fx = Fx::with_run();
    fx.add_remote();
    let events = fx.accepted();
    // The review's scenario: the run started on `main`; the person has since checked out another
    // branch. The old rule would deliver into `release` without being asked.
    git(&fx.repo, &["checkout", "-q", "-b", "release"]);
    for mode in [fx.merge_mode_unnamed(MergeStyle::Squash), fx.merge_mode_unnamed(MergeStyle::MergeCommit), fx.pr_mode_unnamed()] {
        let Err(fault) = plan(&events, mode, &fx.settings_with_gh()) else {
            panic!("a run with no place at all must be refused without --into");
        };
        assert!(fault.message.contains("--into") && fault.message.contains("will not guess"), "{}", fault.message);
        assert!(fault.message.contains("did not write down"), "{}", fault.message);
    }
}

#[test]
fn into_lets_a_run_with_no_place_at_all_land_on_the_branch_that_was_named_and_on_no_other() {
    let fx = Fx::with_run();
    git(&fx.repo, &["branch", "release", "main"]);
    git(&fx.repo, &["checkout", "-q", "-b", "side"]);
    let mode = Mode::Merge { style: MergeStyle::Squash, target: Some("release".into()) };
    let d = plan(&fx.accepted(), mode, &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().branch, "release", "neither the branch checked out now nor the mission's base");
}

#[test]
fn a_patch_for_a_run_with_no_place_at_all_is_still_made_and_shows_the_old_rules_guess() {
    let fx = Fx::with_run();
    let d = plan(&fx.accepted(), fx.patch_mode("out.patch"), &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().branch, "main", "a patch lands on no branch, so the guess only informs");
}

// ------------------------------------------------- round 4, item 8: yes, no or cannot tell

#[test]
fn a_pull_request_of_a_run_that_wrote_a_place_down_says_in_one_line_that_it_cannot_tell() {
    let fx = Fx::with_run();
    fx.add_remote();
    let events = log_with_place(&fx, "placed", "main", Some(&fx.base));
    let d = plan(&events, fx.pr_mode_unnamed(), &fx.settings_with_gh()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().moved, Moved::CannotTell);
    assert_eq!(
        cannot_tell_lines(&d.warnings),
        ["whether main on origin moved since the run started cannot be told: the run did not write down the remote's commit"],
        "{:?}",
        d.warnings
    );
}

#[test]
fn a_merge_never_says_it_cannot_tell_and_a_pull_request_of_a_run_with_no_place_compares_with_the_base_commit() {
    let fx = Fx::with_run();
    fx.add_remote();
    let events = log_with_place(&fx, "placed", "main", Some(&fx.base));
    let merge = plan(&events, fx.merge_mode_unnamed(MergeStyle::Squash), &fx.settings_with_gh()).unwrap();
    assert_eq!(merge.target.as_ref().unwrap().moved, Moved::No);
    assert!(cannot_tell_lines(&merge.warnings).is_empty(), "{:?}", merge.warnings);
    let old = plan(&fx.accepted(), fx.pr_mode(), &fx.settings_with_gh()).unwrap();
    assert_eq!(old.target.as_ref().unwrap().moved, Moved::No, "the remote's copy is at the base commit");
    assert!(cannot_tell_lines(&old.warnings).is_empty(), "{:?}", old.warnings);
}

#[test]
fn moved_is_written_as_yes_no_or_cannot_tell_in_json() {
    for (moved, word) in [(Moved::Yes, "yes"), (Moved::No, "no"), (Moved::CannotTell, "cannot_tell")] {
        assert_eq!(serde_json::to_value(moved).unwrap(), word);
    }
    assert!(Moved::Yes.is_yes() && !Moved::No.is_yes() && !Moved::CannotTell.is_yes());
}

// ------------------------------------------------- round 3, item 6: a remote with a slash

#[test]
fn a_remote_whose_name_has_a_slash_gives_the_branch_after_the_whole_name() {
    let fx = Fx::with_run();
    git(&fx.repo, &["remote", "add", "corp/upstream", "/nowhere/at/all"]);
    git(&fx.repo, &["update-ref", "refs/remotes/corp/upstream/feature", "HEAD"]);
    // A copy under the other reading of the name must not win.
    git(&fx.repo, &["update-ref", "refs/remotes/upstream/feature", "HEAD"]);
    let settings = fx.settings();
    let git_runner = crate::plan::runner(&settings);
    let repo = crate::plan::Repo { git: &git_runner, dir: &fx.repo };
    let name = crate::plan::target_name(&repo, None, Some("corp/upstream/feature"), Some("corp/upstream")).unwrap();
    assert_eq!(name.as_deref(), Some("feature"), "not `upstream/feature`");
}

// ----------------------------------------- round 3, item 7: a pull request fetches the branch

#[test]
fn a_pull_request_fetches_the_remote_branch_when_it_plans() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    let events = log_with_place(&fx, "placed", "main", Some(&fx.base));
    // Someone else pushes to the remote; this repository has not fetched since.
    let other = tempfile::tempdir().unwrap();
    git(other.path(), &["clone", "-q", bare.to_str().unwrap(), "other"]);
    let clone = other.path().join("other");
    commit(&clone, &[("theirs.txt", "someone else\n")], "someone else pushes");
    git(&clone, &["push", "-q", "origin", "main"]);
    let remote_now = branch_on_remote(&bare, "main").unwrap();
    assert_ne!(git(&fx.repo, &["rev-parse", "origin/main"]), remote_now, "not fetched yet");

    let d = plan(&events, fx.pr_mode(), &fx.settings_with_gh()).unwrap();

    assert_eq!(git(&fx.repo, &["rev-parse", "origin/main"]), remote_now, "planning fetched the remote's branch");
    assert_eq!(d.target.as_ref().unwrap().tip, remote_now);
}
