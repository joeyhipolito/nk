//! The delivery tests.

use super::scene::{Call, PR_URL, RUN, Scene, closed, delivery_asks, git, script};
use crate::deliver::Choice;
use crate::state::PendingDelivery;
use crate::{DeliverSetting, ServeConfig};
use nk_core::{FailReason, RunOutcome};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ a question names its run

const HELP_WITH_RUN: &str = "Agents: state, tasks, task, ask (--options and/or --text, --run), run create\n";
const HELP_WITHOUT_RUN: &str = "Agents: state, tasks, task, ask (--options and/or --text), run create\n";

#[test]
fn a_delivery_question_names_its_run_when_the_nika_takes_the_flag_and_nothing_else_in_it_changes() {
    let with = Scene::new();
    with.set("help.txt", HELP_WITH_RUN);
    with.until_closed(&with.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    let without = Scene::new();
    without.set("help.txt", HELP_WITHOUT_RUN);
    without.until_closed(&without.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    let (calls_with, calls_without) = (with.calls(), without.calls());
    let (asked_with, asked_without) = (delivery_asks(&calls_with), delivery_asks(&calls_without));
    assert_eq!((asked_with.len(), asked_without.len()), (1, 1));
    assert_eq!(asked_with[0].after("--run"), Some(RUN), "the run's id, as Nanika has it");
    assert!(!asked_without[0].has("--run"), "a nika whose help does not name the flag is not given it: {:?}", asked_without[0].args);
    // Nothing else in the question changes: with the flag taken off, it is the other question (its detail
    // names the scene's own folders, so it is left out of the comparison).
    let mut args = asked_with[0].args.clone();
    args.truncate(args.len() - 2);
    let bare = |args: &[String]| args.iter().enumerate().filter(|(i, _)| args.get(i.wrapping_sub(1)).is_none_or(|before| before != "--detail")).map(|(_, a)| a.clone()).collect::<Vec<_>>();
    assert_eq!(bare(&args), bare(&asked_without[0].args));
    assert_eq!(asked_with[0].args[args.len()], "--run", "the flag goes last");
}

#[test]
fn a_nika_whose_help_cannot_be_read_gets_no_run_in_its_questions() {
    let scene = Scene::new();
    // No `help.txt`: the fake prints nothing for `nika help`.
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    assert!(delivery_asks(&scene.calls()).iter().all(|c| !c.has("--run")));
    assert_eq!(scene.calls().iter().filter(|c| c.verb() == "help").count(), 1, "the program is asked once, when the first question about a run is put");
}

#[test]
fn a_run_that_nika_refuses_is_asked_again_without_it_once_and_the_log_says_so() {
    let scene = Scene::new();
    scene.set("help.txt", HELP_WITH_RUN);
    scene.set("refuse-run", "");
    let driven = scene.until_closed(&scene.config(), |s, asks| {
        if asks == 2 {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    let calls = scene.calls();
    let asks = delivery_asks(&calls);
    assert_eq!(asks.len(), 2, "asked with the run, refused, asked once more: {asks:#?}");
    assert!(asks[0].has("--run") && !asks[1].has("--run"));
    let mut first = asks[0].args.clone();
    first.truncate(first.len() - 2);
    assert_eq!(first, asks[1].args, "the same question, without the run");
    assert!(driven.log.iter().any(|line| line.contains("refused") && line.contains(RUN) && line.contains("without")), "{:#?}", driven.log);
    assert_eq!(calls.iter().filter(|c| c.closes_task()).count(), 1, "and the delivery went on");
}

// --------------------------------------------------------------------- the choices

#[test]
fn asking_how_to_deliver_is_the_default() {
    assert_eq!(ServeConfig::new("crew", "nk", "state.json").deliver, DeliverSetting::Ask);
}

#[test]
fn a_task_whose_change_is_merged_is_closed_with_a_result_whose_second_line_says_so() {
    let scene = Scene::new();
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_joan")]);
        }
    });
    let result = scene.result();
    let lines: Vec<&str> = result.lines().collect();
    assert!(lines[0].starts_with("Run accepted. Took 4.0s, $0.50."), "{result}");
    assert!(lines[1].starts_with("Merged into"), "what became of the change comes second: {result}");
    assert!(lines[2].starts_with("Run: "), "and the rest follows: {result}");
}

#[test]
fn merge_puts_one_commit_on_the_base_branch_and_the_thread_and_the_task_say_so() {
    let scene = Scene::new();
    let driven = scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_joan")]);
        }
    });
    assert_eq!(driven.result, Ok(()));

    // The change is on main as one commit, and the files are there.
    assert_eq!(scene.main_commits_since_base(), "1");
    assert_eq!(std::fs::read_to_string(scene.repo.join("a.txt")).unwrap(), "hello\n");
    assert_eq!(git(&scene.repo, &["status", "--porcelain"]), "");

    // The question went into the task's thread, without waiting, with the choices that work.
    let calls = scene.calls();
    let asks = delivery_asks(&calls);
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].args[1], "Deliver \"Add the greeting\"?");
    assert_eq!(asks[0].after("--options"), Some("merge,patch,leave it"), "no remote: no pull request");
    assert_eq!(asks[0].after("--channel"), Some("chan_1"));
    assert_eq!(asks[0].after("--thread"), Some("msg_root"));
    assert!(!asks[0].has("--wait") && !asks[0].has("--text"));

    // The card says what each choice does, to the letter; the thread is not given the text again, only
    // the one short line.
    let details = scene.card_details();
    assert_eq!(details.len(), 1, "{details:?}");
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let folder = crate::deliver::from_home(&scene.repo, home.as_deref());
    assert_eq!(
        details[0],
        format!(
            "The run changed a.txt, b.txt and c.txt: 3 lines added, 1 removed. It was accepted.\n\
merge: its 2 commits become one commit on main, in {folder}. Nothing is pushed.\n\
patch: a patch file in the run's folder. The repository stays as it is.\n\
leave it: nothing is merged; the work stays on its branch.\n\
No pull request: this repository has no remote.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_fake1"
        )
    );
    assert_eq!(scene.waiting_posts(), ["Waiting for @joan to say how this change is delivered."]);

    // The task waited as blocked, the thread says what happened, and the task is done with the
    // same line in its result.
    assert!(calls.iter().any(|c| c.verb() == "task" && c.after("--state") == Some("blocked")));
    let merged = scene.sends().into_iter().find(|s| s.starts_with("Merged into main as one commit ")).unwrap();
    assert!(merged.ends_with(". Nothing is pushed. Branch nk/run_fake1 is kept."), "{merged}");
    let result = scene.result();
    assert!(result.starts_with("Run accepted. Took 4.0s, $0.50."), "{result}");
    assert_eq!(result.lines().nth(1), Some(merged.as_str()), "the delivery line is the second line: {result}");
    assert_eq!(scene.task_state("task_1"), "done");
    assert_eq!(scene.state().get("task_1").unwrap(), None);
    assert_eq!(scene.plans.load(Ordering::SeqCst), 1);
    assert_eq!(scene.runs.load(Ordering::SeqCst), 1);
    // Uploading is off, so the server does not know the run and nothing is recorded there.
    assert!(!calls.iter().any(|c| c.verb() == "run" && c.has("delivered")));
}

#[test]
fn a_patch_is_kept_in_the_runs_folder_and_nothing_else_changes() {
    let scene = Scene::new();
    let main_before = git(&scene.repo, &["rev-parse", "main"]);
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "patch", "mem_joan")]);
        }
    });
    let patches = scene.patches();
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert!(std::fs::read_to_string(&patches[0]).unwrap().contains("build step 1"));
    assert!(scene.run_dir.join("delivery.json").is_file());
    assert_eq!(git(&scene.repo, &["rev-parse", "main"]), main_before, "a patch changes nothing in the repository");
    assert!(scene.sends().iter().any(|s| *s == format!("Wrote the patch: {}", patches[0].display())), "{:?}", scene.sends());
    assert_eq!(scene.result().lines().nth(1), Some(format!("Wrote the patch: {}", patches[0].display()).as_str()));
    assert_eq!(scene.task_state("task_1"), "done");
}

#[test]
fn a_pull_request_pushes_a_readable_branch_opens_it_with_gh_and_tells_nika() {
    let scene = Scene::new();
    let bare = scene.add_remote();
    scene.add_gh();
    let mut config = scene.config();
    config.upload = true;
    scene.until_closed(&config, |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "pull request", "mem_joan")]);
        }
    });

    let calls = scene.calls();
    let asks = delivery_asks(&calls);
    assert_eq!(asks[0].after("--options"), Some("merge,pull request,patch,leave it"));
    let cards = scene.card_details();
    let line = cards[0].lines().find(|l| l.starts_with("pull request: pushes ")).unwrap().to_string();
    assert!(line.ends_with(" to origin and opens a pull request against main."), "{line}");

    // The branch is on the remote under a readable name, never under the run's own name, and
    // the base branch there is untouched.
    let remote_branches = git(&bare, &["for-each-ref", "refs/heads", "--format=%(refname:short)"]);
    let pushed: Vec<&str> = remote_branches.lines().filter(|b| b.starts_with("nk/")).collect();
    assert_eq!(pushed.len(), 1, "{remote_branches}");
    assert_ne!(pushed[0], "nk/run_fake1");
    assert_eq!(line, format!("pull request: pushes {} to origin and opens a pull request against main.", pushed[0]), "the card named the branch that was pushed");
    assert_eq!(git(&bare, &["rev-parse", "main"]), scene.base);
    assert_eq!(scene.gh_calls().iter().filter(|c| c.starts_with("pr create ")).count(), 1);
    assert!(scene.sends().iter().any(|s| *s == format!("Opened a pull request against main: {PR_URL}")));
    assert_eq!(scene.result().lines().nth(1), Some(format!("Opened a pull request against main: {PR_URL}").as_str()));

    // Nanika's server is told how the run was delivered.
    let delivered: Vec<&Call> = calls.iter().filter(|c| c.verb() == "run" && c.has("delivered")).collect();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].args, ["run", "delivered", "run_fake1", "--how", "pull_request", "--target", "main", "--address", PR_URL]);
}

#[test]
fn leave_it_changes_nothing_and_says_how_to_deliver_by_hand() {
    let scene = Scene::new();
    let main_before = git(&scene.repo, &["rev-parse", "main"]);
    let mut config = scene.config();
    config.upload = true;
    scene.until_closed(&config, |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    assert_eq!(git(&scene.repo, &["rev-parse", "main"]), main_before);
    assert!(scene.patches().is_empty());
    assert!(!scene.run_dir.join("delivery.json").exists());
    let said = scene.sends().into_iter().find(|s| s.starts_with("Left the change on branch nk/run_fake1, as asked.")).unwrap();
    assert!(said.contains("nk deliver run_fake1 --merge (or --pr, or --patch)"), "{said}");
    assert_eq!(scene.task_state("task_1"), "done");
    assert!(!scene.calls().iter().any(|c| c.verb() == "run" && c.has("delivered")), "nothing was delivered, so nothing is recorded");
}

#[test]
fn a_nika_without_the_delivered_command_gives_one_warning_and_the_delivery_still_stands() {
    let scene = Scene::new();
    scene.set("old-crew", "");
    let mut config = scene.config();
    config.upload = true;
    let driven = scene.until_closed(&config, |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_joan")]);
        }
    });
    assert_eq!(scene.main_commits_since_base(), "1");
    assert_eq!(scene.task_state("task_1"), "done");
    let delivered_calls = scene.calls().iter().filter(|c| c.verb() == "run" && c.has("delivered")).count();
    assert_eq!(delivered_calls, 1, "an old nika is not retried");
    let warnings: Vec<&String> = driven.log.iter().filter(|l| l.contains("could not record the delivery")).collect();
    assert_eq!(warnings.len(), 1, "{:?}", driven.log);
    assert!(warnings[0].contains("too old"), "{}", warnings[0]);
}

// ------------------------------------------------------------ choices left out, and why

#[test]
fn a_remote_without_gh_leaves_out_the_pull_request_and_says_gh_was_not_found() {
    let scene = Scene::new();
    scene.add_remote();
    scene.until_asked(&scene.config());
    let calls = scene.calls();
    assert_eq!(delivery_asks(&calls)[0].after("--options"), Some("merge,patch,leave it"));
    let card = &scene.card_details()[0];
    assert!(card.contains("\nNo pull request: gh was not found.\n"), "{card}");
    assert!(!card.contains("Not offered"), "{card}");
}

#[test]
fn a_target_with_uncommitted_changes_leaves_out_the_merge_and_says_so() {
    let scene = Scene::new();
    std::fs::write(scene.repo.join("b.txt"), "someone is editing this\n").unwrap();
    scene.until_asked(&scene.config());
    assert_eq!(delivery_asks(&scene.calls())[0].after("--options"), Some("patch,leave it"));
    let offer = &scene.card_details()[0];
    assert!(offer.contains("\nNo merge: branch main is checked out in "), "{offer}");
    assert!(offer.contains("it has uncommitted changes"), "{offer}");
    assert_eq!(std::fs::read_to_string(scene.repo.join("b.txt")).unwrap(), "someone is editing this\n", "the person's file is untouched");
}

#[test]
fn a_target_that_would_conflict_leaves_out_the_merge_and_names_the_file() {
    let scene = Scene::new();
    std::fs::write(scene.repo.join("a.txt"), "main changed this line too\n").unwrap();
    git(&scene.repo, &["add", "-A"]);
    git(&scene.repo, &["commit", "-q", "-m", "someone else's work"]);
    scene.until_asked(&scene.config());
    assert_eq!(delivery_asks(&scene.calls())[0].after("--options"), Some("patch,leave it"));
    assert!(scene.card_details()[0].contains("\nNo merge: merging into main would conflict in: a.txt.\n"), "{}", scene.card_details()[0]);
}

#[test]
fn when_no_way_works_nobody_is_asked_and_the_task_is_done_with_the_reasons() {
    let scene = Scene::new();
    // A run that was already delivered cannot be delivered again by any of the three ways.
    std::fs::write(scene.run_dir.join("delivery.json"), "{}").unwrap();
    scene.until_closed(&scene.config(), |_, _| {});
    let calls = scene.calls();
    assert!(delivery_asks(&calls).is_empty(), "no question when there is nothing to choose: {calls:#?}");
    let said = scene.sends().into_iter().find(|s| s.starts_with("I could not offer to deliver the change")).unwrap();
    assert!(said.contains("- merge: run run_fake1 was already delivered"), "{said}");
    assert!(said.contains("nk deliver run_fake1 --merge"), "{said}");
    assert_eq!(scene.task_state("task_1"), "done");
    assert!(scene.result().contains("I could not offer to deliver the change"));
}

#[test]
fn a_log_that_names_a_branch_the_repository_no_longer_has_is_a_plain_failure_to_offer() {
    let scene = Scene::new();
    git(&scene.repo, &["branch", "-q", "-D", "nk/run_fake1"]);
    let driven = scene.until_closed(&scene.config(), |_, _| {});
    assert_eq!(driven.result, Ok(()));
    assert!(delivery_asks(&scene.calls()).is_empty());
    assert!(
        scene.sends().iter().any(|s| s.starts_with("I could not offer to deliver the change") && s.contains("is gone from")),
        "{:?}",
        scene.sends()
    );
    assert_eq!(scene.task_state("task_1"), "done");
}

// -------------------------------------------------------------- who may answer

#[test]
fn an_answer_from_someone_who_may_not_ask_is_not_used_and_the_question_is_asked_again() {
    let scene = Scene::new();
    let main_before = git(&scene.repo, &["rev-parse", "main"]);
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_ana")]);
        }
        if asks >= 2 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_ana"), ("apr_d2", "answered", "patch", "mem_joan")]);
        }
    });
    let sends = scene.sends();
    assert!(
        sends.iter().any(|s| s == "ana answered, but only @joan may answer, so I did not use that answer. I am asking again."),
        "{sends:?}"
    );
    assert_eq!(git(&scene.repo, &["rev-parse", "main"]), main_before, "ana's merge never happened");
    assert_eq!(delivery_asks(&scene.calls()).len(), 2);
    assert_eq!(scene.patches().len(), 1, "joan's answer, to the second question, was used");
    assert_eq!(scene.waiting_posts().len(), 2, "the short line is said again with the new question");
    assert_eq!(scene.card_details().len(), 2, "and the new question carries the card again");
}

#[test]
fn an_answer_that_is_not_one_of_the_choices_is_not_used_either() {
    let scene = Scene::new();
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "banana", "mem_joan")]);
        }
        if asks >= 2 {
            s.set_approvals(&[("apr_d1", "answered", "banana", "mem_joan"), ("apr_d2", "answered", "leave it", "mem_joan")]);
        }
    });
    assert!(
        scene.sends().iter().any(|s| s == "I did not understand \"banana\", so I did nothing with it. I am asking again."),
        "{:?}",
        scene.sends()
    );
    assert_eq!(scene.main_commits_since_base(), "0");
    assert_eq!(scene.task_state("task_1"), "done");
}

#[test]
fn an_allow_list_decides_who_may_answer_as_it_decides_who_may_ask() {
    let scene = Scene::new();
    let mut config = scene.config();
    config.allow = vec!["joan".into(), "ana".into()];
    scene.until_closed(&config, |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "patch", "mem_ana")]);
        }
    });
    assert_eq!(scene.patches().len(), 1, "ana is on the list, so her answer counts");
    assert!(scene.card_details()[0].contains("\nNothing is merged until @joan, @ana answers.\n"));
    assert_eq!(scene.waiting_posts(), ["Waiting for @joan, @ana to say how this change is delivered."]);
}

#[test]
fn the_owner_may_answer_the_delivery_question_when_an_allow_list_names_someone_else() {
    // Only ana may ask (and asked); the owner, joan, answers. Before, the allow list replaced the owner, so the
    // owner's answer was refused and the question was asked again until it ran out.
    let scene = Scene::new();
    scene.set("task_1.json", &scene.read("task_1.json").replace("mem_joan", "mem_ana"));
    scene.set(
        "members.json",
        r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"},{"id":"mem_ana","username":"ana","owner_id":null},{"id":"mem_bob","username":"bob","owner_id":null}]"#,
    );
    let mut config = scene.config();
    config.allow = vec!["ana".into()];
    scene.until_closed(&config, |s, asks| {
        if asks == 1 {
            // Bob is neither the owner nor on the list: his answer is not used and the question is asked again.
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_bob")]);
        }
        if asks >= 2 {
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_bob"), ("apr_d2", "answered", "patch", "mem_joan")]);
        }
    });
    assert_eq!(delivery_asks(&scene.calls()).len(), 2, "bob's answer was refused once, the owner's was taken");
    assert!(scene.sends().iter().any(|s| s == "bob answered, but only @joan, @ana may answer, so I did not use that answer. I am asking again."), "{:?}", scene.sends());
    assert_eq!(scene.main_commits_since_base(), "0", "bob's merge never happened");
    assert_eq!(scene.patches().len(), 1, "the owner's patch was written");
    assert!(scene.card_details()[0].contains("\nNothing is merged until @joan, @ana answers.\n"), "{:?}", scene.card_details());
}

// ------------------------------------------------------- refused and failed deliveries

#[test]
fn a_delivery_refused_at_answer_time_keeps_the_task_done_and_says_how_to_deliver_by_hand() {
    let scene = Scene::new();
    let main_before = git(&scene.repo, &["rev-parse", "main"]);
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            // After the question was asked, somebody starts editing the target branch.
            std::fs::write(s.repo.join("b.txt"), "edited after the question\n").unwrap();
            s.set_approvals(&[("apr_d1", "answered", "merge", "mem_joan")]);
        }
    });
    let said = scene.sends().into_iter().find(|s| s.starts_with("I did not deliver it:")).unwrap();
    assert!(said.contains("it has uncommitted changes"), "{said}");
    assert!(said.contains("The change is still on branch nk/run_fake1."), "{said}");
    assert!(said.contains("nk deliver run_fake1 --merge"), "{said}");
    assert_eq!(scene.task_state("task_1"), "done", "a refused delivery never turns an accepted run into a failed task");
    assert_eq!(scene.result().lines().nth(1), Some(said.as_str()));
    assert_eq!(git(&scene.repo, &["rev-parse", "main"]), main_before);
    assert_eq!(std::fs::read_to_string(scene.repo.join("b.txt")).unwrap(), "edited after the question\n");
    assert_eq!(git(&scene.repo, &["rev-parse", "nk/run_fake1"]), scene.tip, "the branch is kept");
}

#[test]
fn a_delivery_that_fails_says_what_went_wrong_and_the_task_is_still_done() {
    let scene = Scene::new();
    let bare = scene.add_remote();
    scene.add_gh();
    script(&bare.join("hooks/pre-receive"), "#!/bin/sh\necho 'no pushes today' >&2\nexit 1\n");
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "answered", "pull request", "mem_joan")]);
        }
    });
    let said = scene.sends().into_iter().find(|s| s.starts_with("Delivering failed:")).unwrap();
    assert!(said.contains("pushing") && said.contains("no pushes today"), "{said}");
    assert!(said.contains("The change is still on branch nk/run_fake1;"), "{said}");
    assert!(said.contains("nk deliver run_fake1 --merge"), "{said}");
    assert_eq!(scene.task_state("task_1"), "done");
    assert!(scene.gh_calls().iter().all(|c| !c.starts_with("pr create")), "no pull request was opened");
}

// ----------------------------------------------------------------- the settings

#[test]
fn never_ends_the_task_as_before_with_the_branch_and_the_diff_command() {
    let scene = Scene::new();
    let mut config = scene.config();
    config.deliver = DeliverSetting::Never;
    scene.until_closed(&config, |_, _| {});
    let calls = scene.calls();
    assert!(delivery_asks(&calls).is_empty());
    let result = scene.result();
    assert!(result.contains("Branch: nk/run_fake1"), "{result}");
    assert!(result.contains("See the work: git -C "), "{result}");
    assert!(!result.contains("Merged") && !result.contains("patch"), "{result}");
    assert_eq!(scene.task_state("task_1"), "done");
    assert_eq!(scene.main_commits_since_base(), "0");
    assert!(scene.patches().is_empty());
}

#[test]
fn the_patch_setting_always_writes_the_patch_and_never_asks() {
    let scene = Scene::new();
    let mut config = scene.config();
    config.deliver = DeliverSetting::Patch;
    scene.until_closed(&config, |_, _| {});
    assert!(delivery_asks(&scene.calls()).is_empty());
    let patches = scene.patches();
    assert_eq!(patches.len(), 1);
    assert_eq!(scene.result().lines().nth(1), Some(format!("Wrote the patch: {}", patches[0].display()).as_str()));
    assert_eq!(scene.main_commits_since_base(), "0", "nothing is merged");
    assert_eq!(scene.task_state("task_1"), "done");
}

#[test]
fn the_patch_setting_says_so_in_words_when_the_patch_cannot_be_written() {
    let scene = Scene::new();
    std::fs::write(scene.run_dir.join("delivery.json"), "{}").unwrap();
    let mut config = scene.config();
    config.deliver = DeliverSetting::Patch;
    scene.until_closed(&config, |_, _| {});
    assert!(
        scene.sends().iter().any(|s| s.starts_with("I did not deliver it: run run_fake1 was already delivered")),
        "{:?}",
        scene.sends()
    );
    assert_eq!(scene.task_state("task_1"), "done");
}

#[test]
fn a_failed_run_a_cancelled_run_and_a_run_with_no_change_are_not_asked_about() {
    let failed = Scene::new();
    failed.write_log(true, &RunOutcome::Failed { phase: Some("build".into()), why: FailReason::CheckFailed { check: "tests".into() } });
    failed.until_closed(&failed.config(), |_, _| {});
    assert!(delivery_asks(&failed.calls()).is_empty());
    assert_eq!(failed.task_state("task_1"), "error");
    assert!(failed.result().starts_with("Run failed at build: check tests failed."), "{}", failed.result());

    let cancelled = Scene::new();
    cancelled.write_log(true, &RunOutcome::Cancelled);
    cancelled.until_closed(&cancelled.config(), |_, _| {});
    assert!(delivery_asks(&cancelled.calls()).is_empty());
    assert_eq!(cancelled.task_state("task_1"), "cancelled");

    let unchanged = Scene::new();
    unchanged.write_log(false, &RunOutcome::Accepted);
    unchanged.until_closed(&unchanged.config(), |_, _| {});
    assert!(delivery_asks(&unchanged.calls()).is_empty());
    assert_eq!(unchanged.task_state("task_1"), "done");
    assert!(unchanged.result().starts_with("Run accepted."), "{}", unchanged.result());
}

// ------------------------------------------------- the loop is never held, and survives

#[test]
fn other_tasks_are_served_while_a_delivery_question_is_open() {
    let scene = Scene::new();
    // Task 1 already waits for an answer nobody has given.
    let pending = PendingDelivery {
        approval: "apr_old".into(),
        run: "run_old".into(),
        log: scene.log_path(),
        branch: "nk/run_old".into(),
        summary: "Run accepted.".into(),
        offer: "How?".into(),
        offered: vec![Choice::Patch, Choice::Leave],
        asked_at_ms: 0,
        auto: false,
    };
    scene.state().update("task_1", |e| e.delivery = Some(pending)).unwrap();
    scene.set("state-task_1", "blocked\n");
    scene.set_approvals(&[("apr_old", "pending", "", "")]);
    // Task 2 is new.
    scene.add_task("task_2", "msg_root2");

    scene.drive(&scene.config(), |_, calls| delivery_asks(calls).iter().any(|c| c.after("--thread") == Some("msg_root2")));

    assert_eq!(scene.plans.load(Ordering::SeqCst), 1, "task 2 was planned");
    assert_eq!(scene.runs.load(Ordering::SeqCst), 1, "task 2 was run");
    let state = scene.state();
    assert!(state.get("task_1").unwrap().and_then(|e| e.delivery).is_some_and(|d| d.approval == "apr_old"), "task 1 still waits, untouched");
    assert!(state.get("task_2").unwrap().and_then(|e| e.delivery).is_some(), "task 2 now waits too");
    assert_eq!(scene.task_state("task_1"), "blocked");
    assert!(!scene.calls().iter().any(|c| c.verb() == "approvals" && c.has("withdraw")));
}

#[test]
fn a_question_left_open_when_the_loop_stops_is_answered_after_a_restart() {
    let scene = Scene::new();
    let config = scene.config();
    // First start: plan, run, ask, and stop with the question open.
    scene.until_asked(&config);
    assert_eq!(scene.task_state("task_1"), "blocked");
    assert!(scene.state().get("task_1").unwrap().and_then(|e| e.delivery).is_some_and(|d| d.approval == "apr_d1"));
    assert_eq!(scene.main_commits_since_base(), "0");

    // The person answers while the loop is down. Second start: nothing is planned or run
    // again, the task is not called interrupted, and the answer is used.
    scene.set_approvals(&[("apr_d1", "answered", "merge", "mem_joan")]);
    let driven = scene.drive(&config, |_, calls| closed(calls));
    assert_eq!(driven.result, Ok(()));
    assert_eq!(scene.plans.load(Ordering::SeqCst), 1);
    assert_eq!(scene.runs.load(Ordering::SeqCst), 1);
    assert_eq!(delivery_asks(&scene.calls()).len(), 1, "the question was not asked again");
    assert_eq!(scene.main_commits_since_base(), "1");
    assert!(!scene.sends().iter().any(|s| s.contains("nk resume") || s.contains("I was stopped")), "{:?}", scene.sends());
    assert_eq!(scene.task_state("task_1"), "done");
    assert_eq!(scene.state().get("task_1").unwrap(), None);
}

#[test]
fn a_task_left_working_with_a_pending_question_is_not_called_interrupted() {
    // The loop stopped between writing the question down and marking the task blocked.
    let scene = Scene::new();
    let pending = PendingDelivery {
        approval: "apr_old".into(),
        run: RUN.into(),
        log: scene.log_path(),
        branch: format!("nk/{RUN}"),
        summary: "Run accepted.".into(),
        offer: "How?".into(),
        offered: vec![Choice::Patch, Choice::Leave],
        asked_at_ms: 0,
        auto: false,
    };
    scene
        .state()
        .update("task_1", |e| {
            e.run = Some(RUN.into());
            e.delivery = Some(pending);
        })
        .unwrap();
    scene.set("state-task_1", "working\n");
    scene.set_approvals(&[("apr_old", "answered", "patch", "mem_joan")]);
    scene.until_closed(&scene.config(), |_, _| {});
    assert_eq!(scene.plans.load(Ordering::SeqCst), 0);
    assert_eq!(scene.patches().len(), 1);
    assert!(!scene.sends().iter().any(|s| s.contains("nk resume")), "{:?}", scene.sends());
    // The fake records a call before it writes the task's state file: the file is waited for.
    let began = Instant::now();
    while scene.task_state("task_1") != "done" && began.elapsed() < crate::fakenika::LONG {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(scene.task_state("task_1"), "done");
}

#[test]
fn a_question_that_was_withdrawn_leaves_the_change_on_its_branch() {
    let scene = Scene::new();
    scene.until_closed(&scene.config(), |s, asks| {
        if asks == 1 {
            s.set_approvals(&[("apr_d1", "withdrawn", "", "")]);
        }
    });
    let said = scene.sends().into_iter().find(|s| s.starts_with("The delivery question was closed without an answer")).unwrap();
    assert!(said.contains("branch nk/run_fake1") && said.contains("nk deliver run_fake1 --merge"), "{said}");
    assert_eq!(scene.task_state("task_1"), "done");
    assert_eq!(scene.main_commits_since_base(), "0");
}

#[test]
fn a_task_closed_by_someone_else_while_its_question_is_open_has_the_question_withdrawn() {
    let scene = Scene::new();
    let config = scene.config();
    scene.until_asked(&config);
    // Somebody closes the task in Nanika while the loop is down.
    scene.set("state-task_1", "cancelled\n");
    scene.set_approvals(&[("apr_d1", "pending", "", "")]);
    scene.drive(&config, |_, calls| calls.iter().any(|c| c.verb() == "approvals" && c.has("withdraw")));
    let withdraw = scene.calls().into_iter().find(|c| c.verb() == "approvals" && c.has("withdraw")).unwrap();
    assert_eq!(withdraw.args, ["approvals", "withdraw", "apr_d1"]);
    assert_eq!(scene.state().get("task_1").unwrap(), None);
}

#[test]
fn a_nika_outage_while_asking_posts_the_choices_once_and_asks_once() {
    let scene = Scene::new();
    // More failures than one step retries (5 retries means 6 tries), so the first look gives up
    // and a later poll asks again.
    scene.set("ask-fails", "8\n");
    let driven = scene.until_closed(&scene.config(), |s, _| {
        if s.read("dn").trim() == "1" {
            s.set_approvals(&[("apr_d1", "answered", "leave it", "mem_joan")]);
        }
    });
    assert_eq!(driven.result, Ok(()));
    assert_eq!(scene.read("dn").trim(), "1", "one question was made");
    assert_eq!(scene.waiting_posts().len(), 1, "the short line was said once, with the question that exists");
    assert_eq!(scene.task_state("task_1"), "done");
    assert!(driven.log.iter().any(|l| l.contains("nika ask failed")), "{:?}", driven.log);
}
