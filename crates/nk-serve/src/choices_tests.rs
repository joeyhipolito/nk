//! What each answer does, as it is handed to Nanika with a question. One test for each kind of question, to the letter.

use crate::approval::{ask_args, ask_args_text};
use crate::choices::{Card, delivery_card, plan_card, release_card, run_card};
use crate::deliver::Choice;
use crate::state::DeliveryWords;
use nk_core::HumanAsk;
use nk_core::env::{Clean, clean};
use nk_engine::question_about;

/// The arguments of an ask made with `card`, as the loop would put them (no free text, no `--run`).
fn args_of(title: &str, options: &[&str], card: &Card) -> Vec<String> {
    ask_args(&clean(title), &clean("d"), options, Some(card), "chan_1", "msg_root").iter().map(|a| a.as_str().to_string()).collect()
}

/// The card of one of the engine's own questions, told from its title and options the way the loop tells it.
fn run_question(title: &str, options: &[&str]) -> Card {
    let ask = HumanAsk { ask_id: "ask-1".into(), title: title.into(), detail: String::new(), options: options.iter().map(|o| o.to_string()).collect() };
    let about = question_about(&ask).unwrap_or_else(|| panic!("{title} is one of the engine's questions"));
    run_card(&about, &ask.options).unwrap_or_else(|| panic!("{title} has a card"))
}

fn tail(args: &[String]) -> Vec<&str> {
    // Everything from `--choices` on, up to the channel: the three flags and what they carry.
    let from = args.iter().position(|a| a == "--choices").expect("the question carries --choices");
    let to = args.iter().position(|a| a == "--channel").expect("the question is aimed at a channel");
    args[from..to].iter().map(String::as_str).collect()
}

#[test]
fn the_plan_question_says_what_run_and_stop_do() {
    let args = ask_args_text(&clean("Run the plan for \"X\"?"), &Clean::empty(), &["run", "stop"], true, Some(&plan_card()), "chan_1", "msg_root");
    assert_eq!(
        args,
        [
            "ask", "Run the plan for \"X\"?", "--kind", "question", "--options", "run,stop", "--text", "--choices",
            r#"[{"label":"Run it","does":"Starts now, or takes its turn when another run is going.","risky":false},{"label":"Drop it","does":"Nothing is run.","risky":false}]"#,
            "--about", "plan", "--channel", "chan_1", "--thread", "msg_root"
        ]
    );
}

#[test]
fn the_budget_question_says_what_keep_going_and_stop_do() {
    let card = run_question("Phase build has reached the budget", &["keep going", "stop"]);
    assert_eq!(
        tail(&args_of("t", &["keep going", "stop"], &card)),
        [
            "--choices",
            r#"[{"label":"Keep going","does":"The run carries on with phase build.","risky":false},{"label":"Stop","does":"The run ends. Its finished work stays on its branch.","risky":false}]"#,
            "--about", "budget"
        ]
    );
}

#[test]
fn the_out_of_attempts_question_says_a_fresh_round_is_what_try_again_gives() {
    let card = run_question("Phase build is out of attempts", &["try again", "stop"]);
    assert_eq!(
        tail(&args_of("t", &["try again", "stop"], &card)),
        [
            "--choices",
            r#"[{"label":"Try again","does":"A fresh round of attempts at phase build.","risky":false},{"label":"Stop","does":"The run ends as failed. Its finished work stays on its branch.","risky":false}]"#,
            "--about", "attempts"
        ]
    );
}

#[test]
fn the_same_way_twice_question_says_one_more_attempt() {
    let card = run_question("Phase build failed the same way twice", &["try again", "stop"]);
    assert_eq!(
        tail(&args_of("t", &["try again", "stop"], &card)),
        [
            "--choices",
            r#"[{"label":"Try again","does":"One more attempt at phase build.","risky":false},{"label":"Stop","does":"The run ends as failed. Its finished work stays on its branch.","risky":false}]"#,
            "--about", "attempts"
        ]
    );
}

#[test]
fn the_same_with_or_without_the_work_question_marks_accepting_without_the_check_as_a_risk() {
    let card = run_question("Check `suite` fails the same way with or without the work", &["accept without it", "try again", "stop"]);
    assert_eq!(
        tail(&args_of("t", &["accept without it", "try again", "stop"], &card)),
        [
            "--choices",
            r#"[{"label":"Accept without it","does":"The phase is judged on its other checks. This one is set aside, and the log says by whom.","risky":true},{"label":"Try again","does":"One more attempt at this phase.","risky":false},{"label":"Stop","does":"The phase ends.","risky":false}]"#,
            "--about", "attempts"
        ]
    );
}

#[test]
fn the_review_question_marks_accepting_the_blockers_as_a_risk() {
    let card = run_question("Review review still has 2 blocker(s)", &["accept anyway", "stop"]);
    assert_eq!(
        tail(&args_of("t", &["accept anyway", "stop"], &card)),
        [
            "--choices",
            r#"[{"label":"Accept anyway","does":"The review passes with its blockers still open.","risky":true},{"label":"Stop","does":"The run ends as failed. Its finished work stays on its branch.","risky":false}]"#,
            "--about", "review"
        ]
    );
}

#[test]
fn the_hold_question_says_what_carry_on_and_drop_it_do() {
    assert_eq!(
        tail(&args_of("t", &["carry on", "drop it"], &release_card())),
        [
            "--choices",
            r#"[{"label":"Carry on","does":"The run goes on from where it was paused.","risky":false},{"label":"Drop it","does":"The run ends as cancelled. Its finished work stays on its branch.","risky":false}]"#,
            "--about", "hold"
        ]
    );
}

fn words(does: &[&str]) -> DeliveryWords {
    DeliveryWords { target: "main".into(), does: does.iter().map(|d| d.to_string()).collect(), summary: "The run added 1 line to a.txt and was accepted.".into() }
}

#[test]
fn the_delivery_question_carries_each_ways_sentence_the_summary_and_the_word_delivery() {
    let offered = [Choice::Merge, Choice::PullRequest, Choice::Patch, Choice::Leave];
    let does = [
        "one commit on main, in ~/code/x. Nothing is pushed.",
        "pushes nk/add-x to origin and opens a pull request against main.",
        "a patch file in the run's folder. The repository stays as it is.",
        "Nothing is merged; the work stays on its branch.",
    ];
    let card = delivery_card(&offered, &words(&does)).unwrap();
    let args = args_of("t", &["merge", "pull request", "patch", "leave it"], &card);
    assert_eq!(
        tail(&args),
        [
            "--choices",
            r#"[{"label":"Merge into main","does":"one commit on main, in ~/code/x. Nothing is pushed.","risky":false},{"label":"Open a pull request","does":"pushes nk/add-x to origin and opens a pull request against main.","risky":false},{"label":"Save a patch","does":"a patch file in the run's folder. The repository stays as it is.","risky":false},{"label":"Leave it on its branch","does":"Nothing is merged; the work stays on its branch.","risky":false}]"#,
            "--summary", "The run added 1 line to a.txt and was accepted.", "--about", "delivery"
        ]
    );
}

#[test]
fn a_delivery_that_offers_fewer_ways_has_one_choice_for_each_option_and_no_more() {
    let card = delivery_card(&[Choice::Patch, Choice::Leave], &words(&["a patch.", "Nothing."])).unwrap();
    let args = args_of("t", &["patch", "leave it"], &card);
    assert!(tail(&args)[1].starts_with(r#"[{"label":"Save a patch""#) && tail(&args)[1].contains(r#"{"label":"Leave it on its branch""#), "{args:?}");
    assert_eq!(delivery_card(&[Choice::Merge, Choice::Leave], &words(&["only one sentence"])), None, "a sentence missing for a way: no choices, never a wrong one");
}

#[test]
fn an_empty_summary_is_left_out() {
    let mut said = words(&["a.", "b."]);
    said.summary.clear();
    let card = delivery_card(&[Choice::Patch, Choice::Leave], &said).unwrap();
    assert!(!args_of("t", &["patch", "leave it"], &card).iter().any(|a| a == "--summary"));
}

#[test]
fn a_label_over_sixty_characters_is_cut_and_every_sentence_is_one_line_of_at_most_three_hundred() {
    let mut said = words(&["one commit on main.\nSecond \"quoted\" line with `ticks`.", "x", "y", "z"]);
    said.target = "feature/".to_string() + &"very-long-branch-name-".repeat(5);
    let card = delivery_card(&[Choice::Merge, Choice::PullRequest, Choice::Patch, Choice::Leave], &said).unwrap();
    for button in &card.buttons {
        assert!(button.label.chars().count() <= 60, "{}", button.label);
        assert!(!button.does.contains('\n') && button.does.chars().count() <= 300, "{}", button.does);
    }
    assert_eq!(card.buttons[0].label.chars().count(), 60);
    assert!(card.buttons[0].label.starts_with("Merge into feature/very-long") && card.buttons[0].label.ends_with('…'), "{}", card.buttons[0].label);
    assert_eq!(card.buttons[0].does, "one commit on main. Second \"quoted\" line with `ticks`.");

    let long = "w ".repeat(400);
    let card = delivery_card(&[Choice::Patch, Choice::Leave], &words(&[&long, "ok"])).unwrap();
    assert_eq!(card.buttons[0].does.chars().count(), 300);
    // The JSON that carries them is still one argument that reads back.
    let json = &tail(&args_of("t", &["patch", "leave it"], &card))[1].to_string();
    let back: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(back.as_array().map(Vec::len), Some(2));
}

#[test]
fn a_question_whose_option_the_table_does_not_know_has_no_card() {
    let ask = HumanAsk { ask_id: "a".into(), title: "Phase build has reached the budget".into(), detail: String::new(), options: vec!["keep going".into(), "stop".into()] };
    let about = question_about(&ask).unwrap();
    assert!(run_card(&about, &["keep going".to_string(), "stop".to_string()]).is_some());
    assert_eq!(run_card(&about, &["keep going".to_string(), "or else".to_string()]), None, "one choice for each option, or none");
}

#[test]
fn a_secret_in_a_sentence_is_taken_out_before_it_is_sent() {
    let card = delivery_card(&[Choice::Patch, Choice::Leave], &words(&["see https://u:hunter2@h/x", "ok"])).unwrap();
    let args = args_of("t", &["patch", "leave it"], &card);
    assert!(!args.iter().any(|a| a.contains("hunter2")), "{args:?}");
}
