//! The words of the delivery question, found in real repositories, and where the loop says
//! them. The card says everything once; the thread gets one short line.

use super::scene::{Scene, closed, delivery_asks, git};
use crate::deliver::{assess_at, offer_text};
use crate::state::PendingDelivery;
use nk_core::RunOutcome;

fn joan() -> Vec<String> {
    vec!["joan".to_string()]
}

/// The card for the scene's run as the loop would build it, with the scene's own folder as home.
fn card(scene: &Scene) -> String {
    let offer = assess_at(&scene.log_path(), &scene.config().delivery, Some(&scene.root()));
    offer_text(&offer, &joan()).to_string()
}

// ------------------------------------------------------------------ the words, in real repositories

#[test]
fn the_small_change_of_the_brief_is_the_card_to_the_letter_with_the_home_folder_written_from_the_tilde() {
    let mut scene = Scene::new();
    // One commit that adds one line to one file.
    scene.rebuild_branch(&[&[("a.txt", "one\ntwo\n")]]);
    assert_eq!(
        card(&scene),
        "The run added 1 line to a.txt and was accepted.\n\
merge: one commit on main, in ~/real. Nothing is pushed.\n\
patch: a patch file in the run's folder. The repository stays as it is.\n\
leave it: nothing is merged; the work stays on its branch.\n\
No pull request: this repository has no remote.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_fake1"
    );
}

#[test]
fn a_merge_of_three_commits_says_they_become_one() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("a.txt", "one\ntwo\n")], &[("b.txt", "base\nmore\n")], &[("c.txt", "new\n")]]);
    let offer = assess_at(&scene.log_path(), &scene.config().delivery, Some(&scene.root()));
    let merge = offer.available.iter().find(|(c, _)| c.label() == "merge").map(|(_, w)| w.clone());
    assert_eq!(merge.as_deref(), Some("its 3 commits become one commit on main, in ~/real. Nothing is pushed."));
    assert!(card(&scene).starts_with("The run changed a.txt, b.txt and c.txt: 3 lines added, 0 removed. It was accepted.\n"), "{}", card(&scene));
}

#[test]
fn a_merge_into_a_branch_no_folder_has_checked_out_says_so_and_still_says_nothing_is_pushed() {
    let scene = Scene::new();
    // `main` is checked out nowhere once the repository stands on a loose commit.
    git(&scene.repo, &["checkout", "-q", "--detach"]);
    let offer = assess_at(&scene.log_path(), &scene.config().delivery, Some(&scene.root()));
    let merge = offer.available.iter().find(|(c, _)| c.label() == "merge").map(|(_, w)| w.clone());
    assert_eq!(merge.as_deref(), Some("its 2 commits become one commit on main (no folder has it checked out). Nothing is pushed."), "{offer:?}");
    let one = {
        let mut scene = Scene::new();
        scene.rebuild_branch(&[&[("a.txt", "one\ntwo\n")]]);
        git(&scene.repo, &["checkout", "-q", "--detach"]);
        let offer = assess_at(&scene.log_path(), &scene.config().delivery, Some(&scene.root()));
        offer.available.iter().find(|(c, _)| c.label() == "merge").map(|(_, w)| w.clone())
    };
    assert_eq!(one.as_deref(), Some("one commit on main (no folder has it checked out). Nothing is pushed."));
}

#[test]
fn a_pull_request_that_can_be_opened_says_what_is_pushed_where_and_against_what() {
    let scene = Scene::new();
    scene.add_remote();
    scene.add_gh();
    let card = card(&scene);
    let line = card.lines().find(|l| l.starts_with("pull request: ")).unwrap_or_default();
    assert!(line.starts_with("pull request: pushes nk/") && line.ends_with(" to origin and opens a pull request against main."), "{card}");
    assert!(!card.contains("No pull request"), "{card}");
    // It sits between the merge and the patch, as the buttons do.
    let order: Vec<&str> = card.lines().filter_map(|l| l.split_once(": ").map(|(w, _)| w)).filter(|w| ["merge", "pull request", "patch", "leave it"].contains(w)).collect();
    assert_eq!(order, ["merge", "pull request", "patch", "leave it"]);
}

#[test]
fn a_pull_request_with_no_remote_and_one_with_no_gh_are_left_out_in_a_line_of_their_own() {
    let scene = Scene::new();
    assert!(card(&scene).contains("\nNo pull request: this repository has no remote.\n"), "{}", card(&scene));
    scene.add_remote();
    // A remote, and a `gh` that is not there.
    let card = card(&scene);
    assert!(card.contains("\nNo pull request: gh was not found.\n"), "{card}");
    assert!(!card.contains("\npull request: "), "{card}");
}

#[test]
fn a_run_that_was_not_accepted_but_is_delivered_anyway_says_so_first_and_not_again_among_the_warnings() {
    let scene = Scene::new();
    scene.write_log(true, &RunOutcome::Cancelled);
    let mut settings = scene.config().delivery;
    settings.allow_unaccepted = true;
    let offer = assess_at(&scene.log_path(), &settings, Some(&scene.root()));
    let text = offer_text(&offer, &joan()).to_string();
    assert!(text.starts_with("The run was not accepted (it was cancelled). The run changed a.txt, b.txt and c.txt: 3 lines added, 1 removed.\n"), "{text}");
    assert!(!text.contains("delivering it anyway"), "the warning is not said again: {text}");
    assert!(!text.contains("It was accepted"), "{text}");
}

#[test]
fn a_file_that_is_not_text_is_said_so() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("a.txt", "bin\0ary\0")]]);
    assert!(card(&scene).starts_with("The run changed a.txt (not text) and was accepted.\n"), "{}", card(&scene));
}

// ------------------------------------------------------------------ where the words are said

#[test]
fn the_offer_is_not_posted_as_a_message_and_the_short_line_is_said_once_with_the_card_holding_the_words() {
    let scene = Scene::new();
    let driven = scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 && !s.waiting_posts().is_empty() {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    assert_eq!(driven.result, Ok(()));
    let sends = scene.sends();
    assert!(
        !sends.iter().any(|s| s.starts_with("The change is on branch") || s.contains("Do you want it delivered") || s.contains("Nothing is merged until")),
        "the offer is not a message of the thread: {sends:#?}"
    );
    assert_eq!(scene.waiting_posts(), ["Waiting for @joan to say how this change is delivered."], "{sends:#?}");
    let details = scene.card_details();
    assert_eq!(details.len(), 1);
    assert!(details[0].starts_with("The run changed a.txt, b.txt and c.txt:"), "the question's detail is the new text: {}", details[0]);
    assert!(details[0].ends_with("Nothing is merged until @joan answers.\nBranch nk/run_fake1"), "{}", details[0]);
}

#[test]
fn after_a_merge_the_thread_says_nothing_was_pushed() {
    let scene = Scene::new();
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_joan")]);
        }
    });
    let merged = scene.sends().into_iter().find(|s| s.starts_with("Merged into main")).unwrap();
    assert!(merged.contains(" Nothing is pushed. Branch nk/run_fake1 is kept."), "{merged}");
    assert!(scene.result().contains("Nothing is pushed."), "{}", scene.result());
}

#[test]
fn a_restart_after_the_question_was_asked_does_not_say_the_short_line_twice() {
    let scene = Scene::new();
    let config = scene.config();
    // First life: the question is asked and the short line said.
    scene.until_asked(&config);
    assert_eq!(scene.waiting_posts().len(), 1);
    // Second life: the loop finds the question open and says nothing more about it.
    scene.drive(&config, |s, calls| s.calls().len() > calls.len() || calls.iter().filter(|c| c.verb() == "approvals").count() >= 3);
    assert_eq!(scene.waiting_posts().len(), 1, "{:?}", scene.sends());
    assert_eq!(delivery_asks(&scene.calls()).len(), 1, "the question is not asked again");
    // The answer, given while the loop is down, is used in a third life, still with no second line.
    scene.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
    scene.drive(&config, |_, calls| closed(calls));
    assert_eq!(scene.waiting_posts().len(), 1, "{:?}", scene.sends());
}

#[test]
fn a_restart_between_the_question_being_written_down_and_the_short_line_does_not_say_it_late_or_twice() {
    // The loop stopped after the question's id was written in the state file and before the short line
    // was said: the same stage the offer had. The line is not said afterwards by a second life.
    let scene = Scene::new();
    let pending = PendingDelivery {
        approval: "apr_old".into(),
        run: super::scene::RUN.into(),
        log: scene.log_path(),
        branch: format!("nk/{}", super::scene::RUN),
        summary: "Run accepted.".into(),
        offer: "The run left a change.".into(),
        offered: vec![crate::deliver::Choice::Patch, crate::deliver::Choice::Leave],
        asked_at_ms: 0,
        auto: false,
    };
    scene.state().update("task_1", |e| e.delivery = Some(pending)).unwrap();
    scene.set("state-task_1", "blocked\n");
    scene.set_approvals(&[("apr_old", "answered", "patch", "mem_joan")]);
    scene.until_closed(&scene.config(), |_, _| {});
    assert!(scene.waiting_posts().is_empty(), "{:?}", scene.sends());
    assert!(delivery_asks(&scene.calls()).is_empty(), "the question that exists is used, not asked again");
    assert_eq!(scene.patches().len(), 1, "and its answer was used");
}
