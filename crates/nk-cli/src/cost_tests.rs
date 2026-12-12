//! The cost switches on the command line, in the environment and in the `nk serve` settings file, and where they go.

use crate::args::{Command, Parsed, parse_args};
use crate::commands::recorded_settings;
use crate::cost::{CostFlags, CostSettings};
use crate::sandbox::{SandboxFlags, SandboxSettings};
use crate::wiring::{WireOptions, engine_policy};
use nk_engine::{CostSwitches, Policy};
use nk_worker::Effort;

fn parse(line: &str) -> Result<Parsed, String> {
    let args: Vec<String> = line.split_whitespace().map(str::to_string).collect();
    parse_args(&args)
}

fn command(line: &str) -> Command {
    match parse(line) {
        Ok(Parsed::Invocation { command, .. }) => command,
        other => panic!("expected a command from `{line}`, got {other:?}"),
    }
}

/// The sandbox flags (which hold the cost flags) the command in `line` was given.
fn flags_of(line: &str) -> SandboxFlags {
    match command(line) {
        Command::Run(a) => a.sandbox,
        Command::Resume(a) => a.sandbox,
        Command::EvalRun(a) => a.sandbox,
        Command::Serve(a) => a.sandbox,
        other => panic!("no flags in {other:?}"),
    }
}

const FIVE: &str = "--terse on --lean-code on --effort high --carry-chars 300 --resume-retry on";

fn all_five() -> CostFlags {
    CostFlags { terse: Some(true), lean_code: Some(true), effort: Some(Some(Effort::High)), review_effort: None, carry_chars: Some(300), resume_retry: Some(true) }
}

#[test]
fn run_resume_eval_run_and_serve_take_the_five_flags() {
    for line in [
        format!("run m.md {FIVE}"),
        format!("resume run_1 {FIVE}"),
        format!("eval run cases {FIVE}"),
        format!("serve {FIVE}"),
    ] {
        assert_eq!(flags_of(&line).cost, all_five(), "{line}");
    }
    // `=` works as for the other flags, `--effort default` is a choice, and a case does not matter.
    let c = flags_of("run m.md --terse=OFF --effort=default --carry-chars=20000").cost;
    assert_eq!((c.terse, c.effort, c.carry_chars), (Some(false), Some(None), Some(20_000)));
    assert_eq!(flags_of("run m.md").cost, CostFlags::default(), "nothing said is nothing given");
}

#[test]
fn a_bad_value_is_refused_by_the_flags_name_with_the_allowed_ones() {
    for (line, said) in [
        ("run m.md --terse maybe", "--terse must be on or off, not `maybe`"),
        ("run m.md --lean-code 1", "--lean-code must be on or off, not `1`"),
        ("resume r --resume-retry yes", "--resume-retry must be on or off, not `yes`"),
        ("run m.md --effort turbo", "--effort must be default, low, medium or high, not `turbo`"),
        ("eval run c --carry-chars 100", "--carry-chars must be a number from 200 to 20000, not `100`"),
        ("run m.md --carry-chars 20001", "--carry-chars must be a number from 200 to 20000, not `20001`"),
        ("run m.md --carry-chars lots", "--carry-chars must be a number from 200 to 20000, not `lots`"),
    ] {
        let why = parse(line).unwrap_err();
        assert!(why.contains(said), "{line}: {why}");
    }
}

#[test]
fn nothing_above_high_is_accepted_and_the_refusal_says_why() {
    for value in ["xhigh", "max"] {
        let why = parse(&format!("run m.md --effort {value}")).unwrap_err();
        assert!(why.starts_with("--effort must be default, low, medium or high") && why.contains(&format!("`{value}`")) && why.contains("above high"), "{why}");
    }
}

#[test]
fn a_command_that_starts_no_mission_worker_does_not_take_them() {
    for line in ["plan goal --terse on", "adopt m.md --effort high", "status run_1 --carry-chars 300", "stats --terse on"] {
        assert!(parse(line).unwrap_err().contains("unknown flag"), "{line}");
    }
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let owned: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |name: &str| owned.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

#[test]
fn a_run_with_nothing_said_resolves_to_every_switch_at_its_default() {
    let settings = SandboxFlags::default().resolve(&env_of(&[])).unwrap();
    assert_eq!(settings.cost, CostSettings::default());
    assert_eq!(SandboxSettings::default().cost, CostSettings::default());
}

#[test]
fn the_flag_beats_the_variable_beats_the_settings_file_beats_the_default_for_one_switch() {
    let file = SandboxFlags { cost_file: CostFlags { carry_chars: Some(700), ..CostFlags::default() }, ..SandboxFlags::default() };
    let flag = SandboxFlags { cost: CostFlags { carry_chars: Some(300), ..CostFlags::default() }, ..SandboxFlags::default() };
    let env = env_of(&[("NK_CARRY_CHARS", "500")]);
    assert_eq!(SandboxFlags::default().resolve(&env_of(&[])).unwrap().cost.carry_chars, 1500, "the default");
    assert_eq!(SandboxFlags::default().over(&file).resolve(&env_of(&[])).unwrap().cost.carry_chars, 700, "the file over the default");
    assert_eq!(SandboxFlags::default().over(&file).resolve(&env).unwrap().cost.carry_chars, 500, "the variable over the file");
    assert_eq!(flag.over(&file).resolve(&env).unwrap().cost.carry_chars, 300, "the flag over the variable and the file");
}

#[test]
fn a_bad_variable_is_refused_before_anything_starts_and_names_the_variable() {
    let fault = SandboxFlags::default().resolve(&env_of(&[("NK_EFFORT", "max")])).unwrap_err();
    assert!(fault.message.starts_with("NK_EFFORT: must be default, low, medium or high"), "{fault}");
    let fault = SandboxFlags::default().resolve(&env_of(&[("NK_TERSE", "sometimes")])).unwrap_err();
    assert_eq!(fault.message, "NK_TERSE: must be on or off, not `sometimes`");
}

fn options_with(cost: CostSettings) -> WireOptions {
    let mut options = WireOptions {
        runtime: None,
        ask: crate::args::AskMode::None,
        nika_channel: None,
        budget_cents: None,
        sandbox: SandboxSettings::default(),
        quiet: false,
        verbose: false,
    };
    options.sandbox.cost = cost;
    options
}

fn places() -> crate::places::Places {
    crate::places::Places {
        runs_dir: "/r".into(),
        worktrees_dir: "/w".into(),
        personas_dir: "/p".into(),
        skills_dirs: Vec::new(),
        prices_file: None,
        claude_bin: "claude".into(),
        codex_bin: "codex".into(),
        nika_bin: "crew".into(),
        git_bin: "git".into(),
        gh_bin: "gh".into(),
    }
}

#[test]
fn the_switches_reach_the_engines_policy_and_a_default_run_hands_it_its_own_defaults() {
    let at = places();
    assert_eq!(engine_policy(&options_with(CostSettings::default()), &at).cost, Policy::default().cost);
    let s = CostSettings { terse: true, lean_code: true, effort: Some(Effort::Low), review_effort: None, carry_chars: 900, resume_retry: true };
    assert_eq!(engine_policy(&options_with(s), &at).cost, CostSwitches { terse: true, lean_code: true, carry_chars: 900, resume_retry: true, effort: "low", review_effort: "default" });
}

#[test]
fn the_report_of_an_eval_records_the_real_settings_the_switches_included() {
    let at = places();
    let plain = recorded_settings(&options_with(CostSettings::default()), &at);
    assert_eq!((plain.baseline.as_str(), plain.sandbox.as_str(), plain.runtime.as_str()), ("record", "on", "claude"));
    assert_eq!((plain.models.quick.as_str(), plain.models.work.as_str(), plain.models.think.as_str()), ("claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"));
    assert_eq!((plain.reviews.as_str(), plain.budget.as_str()), ("run", "none"));
    let mut limited = options_with(CostSettings::default());
    limited.budget_cents = Some(250);
    limited.sandbox.reviews = nk_engine::ReviewAccess::ReadOnly;
    let limited = recorded_settings(&limited, &at);
    assert_eq!((limited.reviews.as_str(), limited.budget.as_str()), ("read-only", "$2.50"));
    assert_eq!(plain.differences(&limited), ["reviews: run -> read-only", "budget: none -> $2.50"]);
    assert_eq!(plain.switches.terse, "off");
    assert_eq!((plain.switches.effort.as_str(), plain.switches.carry_chars.as_str()), ("default", "1500"));
    assert_ne!(plain, nk_eval::Settings::default(), "no longer the `unknown` of every report of earlier versions");

    let on = recorded_settings(&options_with(CostSettings { terse: true, effort: Some(Effort::High), carry_chars: 300, ..CostSettings::default() }), &at);
    assert_eq!(plain.differences(&on), ["terse: off -> on", "effort: default -> high", "carry-chars: 1500 -> 300"]);
}
