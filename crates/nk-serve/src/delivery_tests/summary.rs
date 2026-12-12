//! What the delivery question says beyond its words: the summary, found in real repositories, and the choices the loop hands to a
//! `nika` that takes them.

use super::scene::{Scene, delivery_asks};
use crate::deliver::{assess_at, summary_text, words_of};
use crate::fakenika::{Said, carried};

const TAKES_CHOICES: &str = "Agents: state, tasks, task, ask (--options and/or --text, --run, --choices, --summary, --about), run create\n";
const NO_CHOICES: &str = "Agents: state, tasks, task, ask (--options and/or --text, --run), run create\n";

fn joan() -> Vec<String> {
    vec!["joan".to_string()]
}

fn summary(scene: &Scene) -> String {
    let offer = assess_at(&scene.log_path(), &scene.config().delivery, Some(&scene.root()));
    summary_text(&offer, &joan()).to_string()
}

#[test]
fn one_file_with_one_line_is_a_list_of_one_and_its_line_in_a_diff_fence() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("a.txt", "one\ntwo\n")]]);
    assert_eq!(
        summary(&scene),
        "The run added 1 line to a.txt and was accepted.\n\
No pull request: this repository has no remote.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_fake1\n\
\n\
- `a.txt` +1 -0\n\
\n\
```diff\n\
a.txt\n\
+two\n\
```"
    );
}

#[test]
fn the_summary_has_none_of_the_lines_of_the_ways_that_work() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("a.txt", "one\ntwo\n")]]);
    let text = summary(&scene);
    for way in ["merge: ", "patch: ", "pull request: ", "leave it: "] {
        assert!(!text.lines().any(|line| line.starts_with(way)), "{way}: {text}");
    }
}

#[test]
fn three_files_with_nine_lines_in_all_are_a_list_of_three_and_all_nine_lines_in_a_fence() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("a.txt", "n1\nn2\nn3\n"), ("b.txt", "base\nb1\nb2\n"), ("c.txt", "c1\nc2\nc3\n")]]);
    assert_eq!(
        summary(&scene),
        "The run changed a.txt, b.txt and c.txt: 8 lines added, 1 removed. It was accepted.\n\
No pull request: this repository has no remote.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_fake1\n\
\n\
- `a.txt` +3 -1\n\
- `b.txt` +2 -0\n\
- `c.txt` +3 -0\n\
\n\
```diff\n\
a.txt\n\
-one\n\
+n1\n\
+n2\n\
+n3\n\
b.txt\n\
+b1\n\
+b2\n\
c.txt\n\
+c1\n\
+c2\n\
+c3\n\
```"
    );
}

#[test]
fn six_files_are_five_lines_and_one_more_file_and_a_change_of_more_than_ten_lines_has_no_fence() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("f1.txt", "x\ny\n"), ("f2.txt", "x\ny\n"), ("f3.txt", "x\ny\n"), ("f4.txt", "x\ny\n"), ("f5.txt", "x\ny\n"), ("f6.txt", "x\ny\n")]]);
    assert_eq!(
        summary(&scene),
        "The run changed 6 files: 12 lines added, 0 removed. It was accepted.\n\
No pull request: this repository has no remote.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_fake1\n\
\n\
- `f1.txt` +2 -0\n\
- `f2.txt` +2 -0\n\
- `f3.txt` +2 -0\n\
- `f4.txt` +2 -0\n\
- `f5.txt` +2 -0\n\
- 1 more file"
    );
    scene.rebuild_branch(&[&[("f1.txt", "x\ny\n"), ("f2.txt", "x\ny\n"), ("f3.txt", "x\ny\n"), ("f4.txt", "x\ny\n"), ("f5.txt", "x\ny\n"), ("f6.txt", "x\ny\n"), ("f7.txt", "x\ny\n")]]);
    assert!(summary(&scene).ends_with("- 2 more files"), "{}", summary(&scene));
}

#[test]
fn a_file_that_is_not_text_is_listed_as_not_text_and_has_no_fence() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("blob.bin", "a\0b\0")]]);
    assert_eq!(
        summary(&scene),
        "The run changed blob.bin (not text) and was accepted.\n\
No pull request: this repository has no remote.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_fake1\n\
\n\
- `blob.bin` not text"
    );
}

#[test]
fn a_change_of_ten_lines_has_its_fence_and_one_of_eleven_has_none() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("c.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n")]]);
    assert!(summary(&scene).contains("```diff\nc.txt\n+1\n"), "{}", summary(&scene));
    scene.rebuild_branch(&[&[("c.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n")]]);
    let eleven = summary(&scene);
    assert!(eleven.starts_with("The run added 11 lines to c.txt and was accepted."), "{eleven}");
    assert!(!eleven.contains("```"), "{eleven}");
}

#[test]
fn a_line_with_backticks_in_it_cannot_end_the_fence() {
    let mut scene = Scene::new();
    scene.rebuild_branch(&[&[("c.txt", "```\nnot the end\n")]]);
    let text = summary(&scene);
    assert!(text.contains("````diff\nc.txt\n+```\n+not the end\n````"), "{text}");
}

#[test]
fn what_each_button_does_is_what_the_card_says_of_the_way_and_the_target_is_the_branch_a_merge_lands_in() {
    let scene = Scene::new();
    let offer = assess_at(&scene.log_path(), &scene.config().delivery, Some(&scene.root()));
    let words = words_of(&offer, &joan());
    assert_eq!(words.target, "main");
    assert_eq!(
        words.does,
        [
            "Its 2 commits become one commit on main, in ~/real. Nothing is pushed.",
            "A patch file in the run's folder. The repository stays as it is.",
            "Nothing is merged; the work stays on its branch."
        ]
    );
    assert_eq!(words.summary, summary_text(&offer, &joan()).to_string());
}

// -------------------------------------------------------------- the question the loop asks

#[test]
fn a_nika_that_takes_choices_is_asked_the_delivery_with_them_and_the_options_do_not_change() {
    let scene = Scene::new();
    scene.set("help.txt", TAKES_CHOICES);
    let driven = scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    let calls = scene.calls();
    let asks = delivery_asks(&calls);
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].after("--options"), Some("merge,patch,leave it"), "the options' words are the engine's, as before");
    let carried = carried(&asks[0].args);
    assert_eq!(carried.about.as_deref(), Some("delivery"));
    let choices = carried.choices.expect("the question carries its choices");
    assert_eq!(
        choices,
        [
            Said { label: "Merge into main".into(), does: "Its 2 commits become one commit on main, in the scene's folder. Nothing is pushed.".replace("the scene's folder", &format!("{}", scene.repo.display())), risky: false },
            Said { label: "Save a patch".into(), does: "A patch file in the run's folder. The repository stays as it is.".into(), risky: false },
            Said { label: "Leave it on its branch".into(), does: "Nothing is merged; the work stays on its branch.".into(), risky: false },
        ]
    );
    let summary = carried.summary.expect("and its summary");
    assert!(summary.starts_with("The run changed a.txt, b.txt and c.txt: 3 lines added, 1 removed. It was accepted.\n"), "{summary}");
    assert!(summary.contains("\n- `a.txt` +1 -1\n- `b.txt` +1 -0\n- `c.txt` +1 -0\n\n```diff\na.txt\n-one\n+hello\nb.txt\n+more\nc.txt\n+new\n```"), "{summary}");
    assert!(!summary.contains("merge: "), "{summary}");
    assert!(driven.log.iter().any(|line| line.contains("takes --choices on ask")), "{:#?}", driven.log);
    assert_eq!(driven.log.iter().filter(|line| line.contains("--choices")).count(), 1, "said once: {:#?}", driven.log);
}

#[test]
fn a_nika_whose_help_has_no_choices_is_asked_as_before_and_the_log_says_so_once() {
    let scene = Scene::new();
    scene.set("help.txt", NO_CHOICES);
    let driven = scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    let calls = scene.calls();
    let asks = delivery_asks(&calls);
    assert_eq!(asks.len(), 1);
    assert!(!asks[0].has("--choices") && !asks[0].has("--summary") && !asks[0].has("--about"), "{:?}", asks[0].args);
    assert_eq!(driven.log.iter().filter(|line| line.contains("does not take --choices")).count(), 1, "{:#?}", driven.log);
    // The plan's question is asked of the same nika and carries none of it either.
    assert!(calls.iter().filter(|c| c.verb() == "ask").all(|c| !c.has("--choices") && !c.has("--about")));
    assert_eq!(calls.iter().filter(|c| c.verb() == "help").count(), 1, "the help is asked once for both flags");
}
