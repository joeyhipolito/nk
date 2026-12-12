//! The plan names its workers, and the question a worker that could not start
//! raises says what each answer does.

use crate::approval::ask_args;
use crate::choices::run_card;
use crate::text::plan_text;
use nk_core::env::clean;
use nk_core::{CheckSpec, HumanAsk, MissionSpec, PhaseKind, PhaseSpec, Runtime};
use nk_engine::question_about;

fn phase(id: &str, kind: PhaseKind, runtime: Option<Runtime>) -> PhaseSpec {
    PhaseSpec {
        id: id.into(),
        kind,
        objective: format!("{id} is done."),
        persona: None,
        skills: vec![],
        depends: vec![],
        runtime,
        tier: None,
        checks: if kind == PhaseKind::Work { vec![CheckSpec { name: "tests".into(), argv: vec!["false".into()], timeout_secs: 60 }] } else { vec![] },
        max_attempts: None,
        timeout_secs: None,
    }
}

fn spec(phases: Vec<PhaseSpec>) -> MissionSpec {
    MissionSpec { title: "Trust prompt".into(), repo: None, base: None, allow_unchecked: false, phases }
}

const PLACE: &str = "It has no repo: the work happens in an empty folder.";
const PIN_FLAG: &str = "The plan pins Codex workers, which the request did not ask for.";

#[test]
fn the_plan_names_the_workers_of_a_phase_that_is_not_on_the_default_runtime_and_the_checker_flag_is_shown() {
    let plan = spec(vec![phase("package-value", PhaseKind::Work, Some(Runtime::Codex)), phase("review", PhaseKind::Review, None)]);
    let text = plan_text(&plan, "m", &[PIN_FLAG.to_string()], PLACE, false, true);
    assert_eq!(
        text,
        format!(
            "The plan for \"Trust prompt\": 2 steps.\n{PLACE}\n\n\
1. package-value: package-value is done. Proved by 1 check: tests.\n   - tests: false\n\
2. review (a review): review is done.\n\n\
Workers: Codex for package-value.\n\n\
Look at these before you approve:\n- {PIN_FLAG}\n\n\
```\nm\n```\n\n\
Say run or stop, or write what to change and I will plan again."
        )
    );
}

#[test]
fn every_phase_on_a_runtime_that_is_not_the_default_is_named_under_it() {
    let plan = spec(vec![
        phase("a", PhaseKind::Work, Some(Runtime::Codex)),
        phase("b", PhaseKind::Work, None),
        phase("c", PhaseKind::Work, Some(Runtime::Codex)),
        phase("d", PhaseKind::Work, Some(Runtime::Claude)),
    ]);
    let text = plan_text(&plan, "m", &[], PLACE, false, false);
    assert!(text.contains("\n\nWorkers: Codex for a, c.\n\n"), "{text}");
    assert_eq!(text.matches("Workers:").count(), 1, "one line: {text}");
}

#[test]
fn a_plan_on_the_default_runtime_has_no_workers_line() {
    let plan = spec(vec![phase("a", PhaseKind::Work, None), phase("b", PhaseKind::Work, Some(Runtime::Claude))]);
    assert!(!plan_text(&plan, "m", &[], PLACE, false, true).contains("Workers:"));
}

fn question(title: &str, options: &[&str]) -> HumanAsk {
    HumanAsk { ask_id: "ask-1".into(), title: title.into(), detail: String::new(), options: options.iter().map(|o| o.to_string()).collect() }
}

fn card_args(ask: &HumanAsk) -> Vec<String> {
    let about = question_about(ask).unwrap_or_else(|| panic!("{} is one of the engine's questions", ask.title));
    let card = run_card(&about, &ask.options).unwrap_or_else(|| panic!("{} has a card", ask.title));
    let options: Vec<&str> = ask.options.iter().map(String::as_str).collect();
    let args: Vec<String> = ask_args(&clean(&ask.title), &clean("d"), &options, Some(&card), "chan_1", "msg_root").iter().map(|a| a.as_str().to_string()).collect();
    let from = args.iter().position(|a| a == "--choices").unwrap_or(0);
    let to = args.iter().position(|a| a == "--channel").unwrap_or(args.len());
    args[from..to].to_vec()
}

#[test]
fn a_worker_that_could_not_start_says_what_each_answer_does_with_the_switch_first() {
    let ask = question("The Codex worker could not start", &["use Claude workers for this run", "try again", "stop"]);
    assert_eq!(
        card_args(&ask),
        [
            "--choices",
            r#"[{"label":"Use Claude workers","does":"This phase and every phase after it runs on Claude workers, whatever the plan said.","risky":false},{"label":"Try again","does":"The Codex worker is started once more on the same model. Nothing is climbed.","risky":false},{"label":"Stop","does":"The run ends as failed. Its finished work stays on its branch.","risky":false}]"#,
            "--about", "attempts"
        ]
    );
}

#[test]
fn the_same_the_other_way_round_and_without_the_switch_when_the_other_runtime_is_not_there() {
    let ask = question("The Claude worker could not start", &["use Codex workers for this run", "try again", "stop"]);
    let args = card_args(&ask);
    assert!(args[1].starts_with(r#"[{"label":"Use Codex workers","does":"This phase and every phase after it runs on Codex workers, whatever the plan said.""#), "{args:?}");
    assert!(args[1].contains(r#""does":"The Claude worker is started once more on the same model. Nothing is climbed.""#), "{args:?}");
    let alone = question("The Codex worker could not start", &["try again", "stop"]);
    let args = card_args(&alone);
    assert!(args[1].starts_with(r#"[{"label":"Try again""#) && args[1].matches("\"label\"").count() == 2, "one choice for each option: {args:?}");
}
