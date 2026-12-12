//! For the delivery question: Nanika is given `Deliver "{name}"?`, where the name is the title of the
//! run's plan. Nothing else of the question changes, the thread's line does not quote the title, and a delivery
//! question that was asked before names were added (its id is in the entry) is answered as it always was: the loop finds a
//! delivery question by its id, never by its title.

use super::scene::{Scene, closed, delivery_asks};
use crate::state::PendingDelivery;

#[test]
fn the_delivery_question_is_titled_with_the_runs_name() {
    let scene = Scene::new();
    scene.until_asked(&scene.config());
    let calls = scene.calls();
    let asks = delivery_asks(&calls);
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].args[1], "Deliver \"Add the greeting\"?");
    assert_eq!(asks[0].after("--options"), Some("merge,patch,leave it"), "the buttons' words did not change");
    assert!(!asks[0].has("--wait"));
    assert!(asks[0].after("--detail").is_some_and(|detail| detail.starts_with("The run changed ")), "the card is as it was");
}

#[test]
fn the_threads_line_about_the_delivery_does_not_quote_the_title() {
    let scene = Scene::new();
    scene.until_asked(&scene.config());
    assert_eq!(scene.waiting_posts(), ["Waiting for @joan to say how this change is delivered."]);
    assert!(scene.sends().iter().all(|text| !text.contains("Deliver \"")), "{:?}", scene.sends());
}

#[test]
fn a_delivery_question_asked_before_names_is_answered_by_its_id_and_nothing_is_asked_again() {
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
    scene.state().update("task_1", |entry| entry.delivery = Some(pending)).unwrap();
    scene.set("state-task_1", "blocked\n");
    // Nanika holds it under the title it had before names were added.
    scene.set_approvals(&[("apr_old", "answered", "patch", "mem_joan")]);
    let driven = scene.drive(&scene.config(), |_, calls| closed(calls));
    assert_eq!(driven.result, Ok(()));
    assert!(delivery_asks(&scene.calls()).is_empty(), "the question that exists is used, not asked again");
    assert_eq!(scene.patches().len(), 1, "and its answer was used");
}
