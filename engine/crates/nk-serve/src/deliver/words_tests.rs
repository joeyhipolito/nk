//! The words of the delivery question, to the letter. The card says what the run did, then
//! warnings, then one line for each way that works (beginning with the button's word), one line for
//! each way that cannot be done, who may answer, and the branch.

use super::*;
use std::path::Path;

fn file(path: &str, insertions: u32, deletions: u32) -> FileStat {
    FileStat { path: path.into(), insertions, deletions, not_text: false }
}

fn blob(path: &str) -> FileStat {
    FileStat { path: path.into(), insertions: 0, deletions: 0, not_text: true }
}

/// An accepted run's offer for `files` on `branch`, with the ways given as `(choice, what)`.
fn offer_for(files: Vec<FileStat>, ways: &[(Choice, &str)]) -> Offer {
    Offer {
        facts: Some(Facts { branch: "nk/run_1".into(), commits: 1, files }),
        available: ways.iter().map(|(c, w)| (*c, (*w).to_string())).collect(),
        left_out: Vec::new(),
        notes: Vec::new(),
        not_accepted: None,
        target: None,
        lines: None,
    }
}

const MERGE: (Choice, &str) = (Choice::Merge, "one commit on main, in ~/code/scratch. Nothing is pushed.");
const PATCH: (Choice, &str) = (Choice::Patch, "a patch file in the run's folder. The repository stays as it is.");
const LEAVE_LINE: &str = "leave it: nothing is merged; the work stays on its branch.";

fn joan() -> Vec<String> {
    vec!["joan".to_string()]
}

fn lines(offer: &Offer, answerers: &[String]) -> Vec<String> {
    offer_text(offer, answerers).lines().map(str::to_string).collect()
}

// ------------------------------------------------------------------ the first line

#[test]
fn one_file_with_lines_added_is_said_as_an_addition_and_the_run_was_accepted() {
    let offer = offer_for(vec![file("README.md", 1, 0)], &[MERGE, PATCH]);
    assert_eq!(lines(&offer, &joan())[0], "The run added 1 line to README.md and was accepted.");
    let offer = offer_for(vec![file("src/lib.rs", 14, 0)], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run added 14 lines to src/lib.rs and was accepted.");
}

#[test]
fn one_file_with_lines_removed_is_said_as_a_removal() {
    let offer = offer_for(vec![file("old.txt", 0, 1)], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run removed 1 line from old.txt and was accepted.");
    let offer = offer_for(vec![file("old.txt", 0, 4)], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run removed 4 lines from old.txt and was accepted.");
}

#[test]
fn one_file_with_lines_added_and_removed_has_a_colon_so_the_acceptance_is_its_own_sentence() {
    let offer = offer_for(vec![file("src/main.rs", 12, 3)], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run changed src/main.rs: 12 lines added, 3 removed. It was accepted.");
    let offer = offer_for(vec![file("src/main.rs", 1, 1)], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run changed src/main.rs: 1 line added, 1 removed. It was accepted.");
}

#[test]
fn one_file_that_is_not_text_has_no_counts() {
    let offer = offer_for(vec![blob("logo.png")], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run changed logo.png (not text) and was accepted.");
}

#[test]
fn one_file_with_no_lines_changed_is_just_changed() {
    let offer = offer_for(vec![file("run.sh", 0, 0)], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run changed run.sh and was accepted.");
}

#[test]
fn two_and_three_files_are_named_and_counted_together() {
    let two = offer_for(vec![file("a.rs", 5, 1), file("b.rs", 2, 0)], &[MERGE]);
    assert_eq!(lines(&two, &joan())[0], "The run changed a.rs and b.rs: 7 lines added, 1 removed. It was accepted.");
    let three = offer_for(vec![file("a.rs", 5, 1), file("b.rs", 2, 0), file("c.rs", 0, 1)], &[MERGE]);
    assert_eq!(lines(&three, &joan())[0], "The run changed a.rs, b.rs and c.rs: 7 lines added, 2 removed. It was accepted.");
}

#[test]
fn a_file_that_is_not_text_among_several_adds_no_lines() {
    let offer = offer_for(vec![file("a.rs", 5, 1), blob("logo.png")], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run changed a.rs and logo.png: 5 lines added, 1 removed. It was accepted.");
}

#[test]
fn a_path_with_a_space_is_said_as_it_is() {
    let offer = offer_for(vec![file("my notes.txt", 2, 0)], &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run added 2 lines to my notes.txt and was accepted.");
}

#[test]
fn more_than_three_files_are_counted_not_named() {
    let files: Vec<FileStat> = (0..12).map(|n| file(&format!("f{n}.rs"), if n == 0 { 380 } else { 0 }, if n == 1 { 41 } else { 0 })).collect();
    let offer = offer_for(files, &[MERGE]);
    assert_eq!(lines(&offer, &joan())[0], "The run changed 12 files: 380 lines added, 41 removed. It was accepted.");
    let four = offer_for(vec![file("a", 1, 0), file("b", 1, 0), file("c", 1, 0), file("d", 1, 0)], &[MERGE]);
    assert_eq!(lines(&four, &joan())[0], "The run changed 4 files: 4 lines added, 0 removed. It was accepted.");
}

#[test]
fn a_run_that_was_not_accepted_says_so_first_in_the_warnings_words_and_not_again_after() {
    let mut offer = offer_for(vec![file("README.md", 1, 0)], &[MERGE]);
    offer.not_accepted = Some("it was cancelled".into());
    assert_eq!(lines(&offer, &joan())[0], "The run was not accepted (it was cancelled). The run added 1 line to README.md.");
    // With a colon in the sentence it still ends with a full stop and says nothing about acceptance.
    let mut offer = offer_for(vec![file("a.rs", 2, 1)], &[MERGE]);
    offer.not_accepted = Some("it failed in phase build: check tests failed".into());
    assert_eq!(
        lines(&offer, &joan())[0],
        "The run was not accepted (it failed in phase build: check tests failed). The run changed a.rs: 2 lines added, 1 removed."
    );
    assert!(!offer_text(&offer, &joan()).contains("accepted.\n"), "no second warning among the notes");
}

#[test]
fn with_no_facts_the_run_left_a_change() {
    let offer = Offer { available: vec![(Choice::Patch, PATCH.1.into())], ..Offer::default() };
    assert_eq!(
        lines(&offer, &joan()),
        [
            "The run left a change.",
            "patch: a patch file in the run's folder. The repository stays as it is.",
            LEAVE_LINE,
            "Nothing is merged until @joan answers."
        ],
        "and no line for a branch nobody knows"
    );
    // Facts with no file in them say no more than that.
    let empty = offer_for(Vec::new(), &[MERGE]);
    assert_eq!(lines(&empty, &joan())[0], "The run left a change.");
}

// ------------------------------------------------------------------ the rest of the card

#[test]
fn warnings_come_before_the_ways_each_its_own_sentence_up_to_three() {
    let mut offer = offer_for(vec![file("README.md", 1, 0)], &[MERGE, PATCH]);
    offer.notes = vec![
        "the target branch has moved since the run started".into(),
        "Could not tell whether the work merges: git said no.".into(),
        "whether main on origin moved since the run started cannot be told".into(),
        "a fourth note is left out".into(),
    ];
    assert_eq!(
        lines(&offer, &joan()),
        [
            "The run added 1 line to README.md and was accepted.",
            "The target branch has moved since the run started.",
            "Could not tell whether the work merges: git said no.",
            "Whether main on origin moved since the run started cannot be told.",
            "merge: one commit on main, in ~/code/scratch. Nothing is pushed.",
            "patch: a patch file in the run's folder. The repository stays as it is.",
            LEAVE_LINE,
            "Nothing is merged until @joan answers.",
            "Branch nk/run_1",
        ]
    );
}

#[test]
fn a_warning_is_cut_to_one_line_and_cleaned() {
    let mut offer = offer_for(vec![file("README.md", 1, 0)], &[MERGE]);
    offer.notes = vec!["could not fetch main from https://u:hunter2@host.example/x.git\nsecond line".into()];
    let text = offer_text(&offer, &joan());
    assert!(!text.contains("hunte") && !text.contains("second line"), "{text}");
    assert_eq!(text.lines().nth(1), Some("Could not fetch main from https://u:[redacted]@host.example/x.git."), "{text}");
}

#[test]
fn what_cannot_be_done_is_one_line_for_each_way_with_no_heading() {
    let mut offer = offer_for(vec![file("README.md", 1, 0)], &[PATCH]);
    offer.left_out = vec![
        (Choice::Merge, "branch main is checked out in /x and it has uncommitted changes".into()),
        (Choice::PullRequest, "this repository has no remote".into()),
    ];
    let text = offer_text(&offer, &joan());
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "The run added 1 line to README.md and was accepted.",
            "patch: a patch file in the run's folder. The repository stays as it is.",
            LEAVE_LINE,
            "No merge: branch main is checked out in /x and it has uncommitted changes.",
            "No pull request: this repository has no remote.",
            "Nothing is merged until @joan answers.",
            "Branch nk/run_1",
        ]
    );
    assert!(!text.contains("Not offered"));
}

#[test]
fn a_reason_that_already_ends_with_a_full_stop_is_not_given_a_second() {
    let mut offer = offer_for(vec![file("README.md", 1, 0)], &[PATCH]);
    offer.left_out = vec![(Choice::Merge, "run run_1 was already delivered (x); deliver again only on purpose.".into())];
    assert!(offer_text(&offer, &joan()).contains("\nNo merge: run run_1 was already delivered (x); deliver again only on purpose.\n"));
}

#[test]
fn the_names_who_can_answer_come_in_every_form() {
    let offer = offer_for(vec![file("README.md", 1, 0)], &[MERGE]);
    let said = |names: &[String]| lines(&offer, names)[lines(&offer, names).len() - 2].clone();
    assert_eq!(said(&["joan".into()]), "Nothing is merged until @joan answers.");
    assert_eq!(said(&["@joan".into()]), "Nothing is merged until @joan answers.", "an @ that came with the name is not doubled");
    assert_eq!(said(&["joan".into(), "ana".into()]), "Nothing is merged until @joan, @ana answers.");
    assert_eq!(said(&[]), "Nothing is merged until my owner answers.");
}

#[test]
fn the_card_is_cut_at_nine_thousand_characters() {
    let long = "x".repeat(20_000);
    let offer = offer_for(vec![file("README.md", 1, 0)], &[(Choice::Merge, long.as_str())]);
    assert!(offer_text(&offer, &joan()).chars().count() <= 9_000);
}

// ------------------------------------------------------------------ the two examples of the brief

#[test]
fn the_small_example_of_the_brief_is_the_card_to_the_letter() {
    let mut offer = Offer {
        facts: Some(Facts { branch: "nk/run_01a1dfd71401-0179cf00".into(), commits: 1, files: vec![file("README.md", 1, 0)] }),
        available: vec![
            (Choice::Merge, "one commit on main, in ~/code/scratch. Nothing is pushed.".into()),
            (Choice::Patch, "a patch file in the run's folder. The repository stays as it is.".into()),
        ],
        left_out: vec![(Choice::PullRequest, "this repository has no remote".into())],
        notes: Vec::new(),
        not_accepted: None,
        target: None,
        lines: None,
    };
    let expected = "The run added 1 line to README.md and was accepted.\n\
merge: one commit on main, in ~/code/scratch. Nothing is pushed.\n\
patch: a patch file in the run's folder. The repository stays as it is.\n\
leave it: nothing is merged; the work stays on its branch.\n\
No pull request: this repository has no remote.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_01a1dfd71401-0179cf00";
    assert_eq!(offer_text(&offer, &joan()), expected);
    // A card has a title above it and no heading of its own: the first word is what the run did.
    offer.notes.clear();
}

#[test]
fn the_bigger_example_of_the_brief_is_the_card_to_the_letter() {
    let mut files: Vec<FileStat> = (0..12).map(|n| file(&format!("src/f{n}.rs"), 0, 0)).collect();
    files[0].insertions = 380;
    files[1].deletions = 41;
    let offer = Offer {
        facts: Some(Facts { branch: "nk/run_01a1e12e5384-00c6c500".into(), commits: 3, files }),
        available: vec![
            (Choice::Merge, "its 3 commits become one commit on main, in ~/code/crew. Nothing is pushed.".into()),
            (Choice::PullRequest, "pushes nk/run_01a1e12e5384-00c6c500 to origin and opens a pull request against main.".into()),
            (Choice::Patch, "a patch file in the run's folder. The repository stays as it is.".into()),
        ],
        left_out: Vec::new(),
        notes: vec!["the target branch has moved since the run started".into()],
        not_accepted: None,
        target: None,
        lines: None,
    };
    let expected = "The run changed 12 files: 380 lines added, 41 removed. It was accepted.\n\
The target branch has moved since the run started.\n\
merge: its 3 commits become one commit on main, in ~/code/crew. Nothing is pushed.\n\
pull request: pushes nk/run_01a1e12e5384-00c6c500 to origin and opens a pull request against main.\n\
patch: a patch file in the run's folder. The repository stays as it is.\n\
leave it: nothing is merged; the work stays on its branch.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_01a1e12e5384-00c6c500";
    assert_eq!(offer_text(&offer, &joan()), expected);
}

// ------------------------------------------------------------------ the short line, the home folder, the merge line

#[test]
fn the_thread_gets_one_short_line_that_says_who_the_task_waits_for() {
    assert_eq!(waiting_text(&joan()), "Waiting for @joan to say how this change is delivered.");
    assert_eq!(waiting_text(&["joan".into(), "ana".into()]), "Waiting for @joan, @ana to say how this change is delivered.");
    assert_eq!(waiting_text(&[]), "Waiting for my owner to say how this change is delivered.");
}

#[test]
fn a_folder_under_the_home_folder_is_written_from_the_tilde() {
    let home = Path::new("/Users/example");
    assert_eq!(from_home(Path::new("/Users/example/code/scratch"), Some(home)), "~/code/scratch");
    assert_eq!(from_home(Path::new("/Users/example"), Some(home)), "~");
    assert_eq!(from_home(Path::new("/Users/example/"), Some(home)), "~");
    assert_eq!(from_home(Path::new("/srv/repos/crew"), Some(home)), "/srv/repos/crew", "a folder elsewhere is as it is");
    let near = format!("{}ana/x", home.display());
    assert_eq!(from_home(Path::new(&near), Some(home)), near, "a folder that only starts with the same letters is not under it");
    assert_eq!(from_home(Path::new("/Users/example/x"), None), "/Users/example/x", "no home folder known");
    assert_eq!(from_home(Path::new("/x"), Some(Path::new(""))), "/x", "an empty home folder is no home folder");
    assert_eq!(from_home(Path::new("/x"), Some(Path::new("/"))), "/x", "the root is not a home folder");
}

#[test]
fn a_merge_says_that_nothing_was_pushed() {
    let mut done = Delivered {
        run: "run_1".into(),
        mode: "squash".into(),
        at_ms: 1,
        branch: "nk/run_1".into(),
        target: Some("main".into()),
        commit: Some("0123456789abcdef".into()),
        pull_request: None,
        pushed_as: None,
        remote: None,
        patch: None,
    };
    assert_eq!(delivered_text(&done), "Merged into main as one commit 0123456789. Nothing is pushed. Branch nk/run_1 is kept.");
    done.mode = "merge_commit".into();
    assert_eq!(delivered_text(&done), "Merged into main as a merge commit 0123456789. Nothing is pushed. Branch nk/run_1 is kept.");
    done.commit = None;
    assert_eq!(delivered_text(&done), "Merged into main as a merge commit. Nothing is pushed. Branch nk/run_1 is kept.");
    // The other lines stay as they were.
    done.mode = "patch".into();
    done.patch = Some("/runs/run_1/x.patch".into());
    assert_eq!(delivered_text(&done), "Wrote the patch: /runs/run_1/x.patch");
    done.mode = "pull_request".into();
    done.pull_request = Some("https://example.test/pull/7".into());
    assert_eq!(delivered_text(&done), "Opened a pull request against main: https://example.test/pull/7");
}
