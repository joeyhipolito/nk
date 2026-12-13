//! The command line's half of reviews of a fix: the switch `--later-reviews fix|full` (flag, `NK_LATER_REVIEWS`, the `later_reviews` key of
//! `serve.json`, the command's default `fix`) and the words a person reads when a run ends accepted with findings that reviews of a
//! fix left open (the narration, `nk status`, `nk runs`), each with a run that has none reading exactly as it always did.

use crate::args::{Command, Parsed, USAGE, parse_args};
use crate::narrate::Narrator;
use crate::narrate::tests::{event, scripted_run};
use crate::runs::{row_from_state, runs_json, runs_table};
use crate::sandbox::{SandboxFlags, SandboxSettings};
use crate::serve::{describe, load_settings};
use crate::status::status_text;
use crate::wiring::{WireOptions, engine_policy};
use nk_core::{Event, EventKind, FailReason, Level, PhaseKind, PhaseOutcome, RunOutcome};
use nk_engine::{LaterReviews, Policy};
use nk_log::RunState;
use std::path::Path;

// ---- (k) the switch ----

fn parse(line: &str) -> Result<Parsed, String> {
    let args: Vec<String> = line.split_whitespace().map(str::to_string).collect();
    parse_args(&args)
}

fn flags_of(line: &str) -> SandboxFlags {
    match parse(line) {
        Ok(Parsed::Invocation { command: Command::Run(a), .. }) => a.sandbox,
        Ok(Parsed::Invocation { command: Command::Resume(a), .. }) => a.sandbox,
        Ok(Parsed::Invocation { command: Command::EvalRun(a), .. }) => a.sandbox,
        Ok(Parsed::Invocation { command: Command::Serve(a), .. }) => a.sandbox,
        other => panic!("expected a command with flags from `{line}`, got {other:?}"),
    }
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let owned: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |name: &str| owned.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

#[test]
fn the_flag_is_read_by_run_resume_eval_run_and_serve_and_by_nothing_else() {
    for line in ["run m.md --later-reviews full", "resume run_1 --later-reviews=full", "eval run cases --later-reviews FULL", "serve --later-reviews Full"] {
        assert_eq!(flags_of(line).later_reviews, Some(LaterReviews::Full), "{line}");
    }
    assert_eq!(flags_of("run m.md --later-reviews fix").later_reviews, Some(LaterReviews::Fix));
    assert_eq!(flags_of("run m.md").later_reviews, None, "not given is a gap for the variable, the file and the default to fill");
    assert_eq!(flags_of("serve").later_reviews_file, None, "the file's value never comes from the command line");
    for line in ["status r1 --later-reviews fix", "doctor --later-reviews fix", "plan x --later-reviews fix", "stats --later-reviews fix", "prune --later-reviews fix"] {
        assert!(parse(line).unwrap_err().contains("unknown flag --later-reviews"), "{line}");
    }
}

#[test]
fn a_word_that_is_not_fix_or_full_is_a_plain_sentence_naming_the_switch_and_the_two_words() {
    assert_eq!(parse("run m.md --later-reviews sometimes").unwrap_err(), "--later-reviews must be fix or full, not `sometimes`");
    assert!(parse("run m.md --later-reviews").unwrap_err().contains("--later-reviews needs a value"));
    let fault = SandboxFlags::default().resolve(&env_of(&[("NK_LATER_REVIEWS", "often")])).unwrap_err();
    assert_eq!(fault.message, "NK_LATER_REVIEWS: must be fix or full, not `often`");
}

#[test]
fn a_flag_beats_the_variable_which_beats_the_settings_file_which_beats_the_default_fix() {
    let settle = |flags: &SandboxFlags, env: &[(&str, &str)]| flags.resolve(&env_of(env)).unwrap().later_reviews;
    // The default: the command asks for `fix`.
    assert_eq!(settle(&SandboxFlags::default(), &[]), LaterReviews::Fix);
    assert_eq!(SandboxSettings::default().later_reviews, LaterReviews::Fix);
    // The file over the default.
    let file = SandboxFlags { later_reviews_file: Some(LaterReviews::Full), ..SandboxFlags::default() };
    assert_eq!(settle(&file, &[]), LaterReviews::Full);
    // The variable over the file (unlike the guard settings, as for the cost switches), and a blank one is not given.
    assert_eq!(settle(&file, &[("NK_LATER_REVIEWS", "fix")]), LaterReviews::Fix);
    assert_eq!(settle(&file, &[("NK_LATER_REVIEWS", "")]), LaterReviews::Full);
    assert_eq!(settle(&SandboxFlags::default(), &[("NK_LATER_REVIEWS", "FULL")]), LaterReviews::Full);
    // The flag over the variable and the file, and a flag that decided never reads a bad variable.
    let flag = SandboxFlags { later_reviews: Some(LaterReviews::Fix), later_reviews_file: Some(LaterReviews::Full), ..SandboxFlags::default() };
    assert_eq!(settle(&flag, &[("NK_LATER_REVIEWS", "full")]), LaterReviews::Fix);
    assert_eq!(settle(&flag, &[("NK_LATER_REVIEWS", "garbage")]), LaterReviews::Fix);
    // The way `nk serve` puts them together: the command line over the settings file's flags.
    let line = flags_of("serve --later-reviews full");
    assert_eq!(line.over(&file.clone()).resolve(&env_of(&[("NK_LATER_REVIEWS", "fix")])).unwrap().later_reviews, LaterReviews::Full);
    assert_eq!(SandboxFlags::default().over(&file).resolve(&env_of(&[("NK_LATER_REVIEWS", "fix")])).unwrap().later_reviews, LaterReviews::Fix);
    assert_eq!(SandboxFlags::default().over(&file).resolve(&env_of(&[])).unwrap().later_reviews, LaterReviews::Full);
}

fn options_with(later: LaterReviews) -> WireOptions {
    let mut options = WireOptions {
        runtime: None,
        ask: crate::args::AskMode::None,
        nika_channel: None,
        budget_cents: None,
        sandbox: SandboxSettings::default(),
        quiet: false,
        verbose: false,
    };
    options.sandbox.later_reviews = later;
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
fn the_setting_reaches_the_engines_policy_fix_by_default_and_full_as_full() {
    let at = places();
    assert_eq!(Policy::default().later_reviews, LaterReviews::Full, "the engine's own default is today's loop");
    assert_eq!(engine_policy(&options_with(SandboxSettings::default().later_reviews), &at).later_reviews, LaterReviews::Fix, "the command sets fix");
    assert_eq!(engine_policy(&options_with(LaterReviews::Full), &at).later_reviews, LaterReviews::Full);
    assert_eq!(engine_policy(&options_with(LaterReviews::Fix), &at).later_reviews, LaterReviews::Fix);
}

#[test]
fn the_flag_reaches_the_policy_through_the_whole_chain_for_run_resume_and_serve() {
    let at = places();
    for (line, want) in [
        ("run m.md", LaterReviews::Fix),
        ("run m.md --later-reviews full", LaterReviews::Full),
        ("resume run_1", LaterReviews::Fix),
        ("resume run_1 --later-reviews=full", LaterReviews::Full),
        ("serve", LaterReviews::Fix),
        ("serve --later-reviews full", LaterReviews::Full),
    ] {
        let settings = flags_of(line).resolve(&env_of(&[])).unwrap();
        let options = WireOptions { sandbox: settings, ..options_with(LaterReviews::Fix) };
        assert_eq!(engine_policy(&options, &at).later_reviews, want, "{line}");
    }
}

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn load(&self, json: &str) -> Result<crate::serve::Settings, Vec<String>> {
        let file = self.dir.path().join("serve.json");
        std::fs::write(&file, json).unwrap();
        load_settings(&file, Some(self.dir.path()))
    }
}

#[test]
fn the_later_reviews_key_of_serve_json_is_read_described_and_refused_when_wrong() {
    let home = Home { dir: tempfile::tempdir().unwrap() };
    let bare = home.load(r#"{"agent": "nk"}"#).unwrap();
    assert_eq!(bare.sandbox.later_reviews_file, None);
    assert_eq!(bare.sandbox, SandboxFlags::default(), "no key, no change to what the file says");
    let text = describe(&bare, Path::new("crew")).join("\n");
    assert!(text.contains("later reviews: fix, unless --later-reviews or NK_LATER_REVIEWS says otherwise"), "{text}");
    let full = home.load(r#"{"agent": "nk", "later_reviews": "full"}"#).unwrap();
    assert_eq!(full.sandbox.later_reviews_file, Some(LaterReviews::Full));
    assert_eq!(full.sandbox.later_reviews, None, "the key is the file's layer, not the command line's");
    assert!(describe(&full, Path::new("crew")).join("\n").contains("later reviews: full;"), "the row says what the file says");
    let fix = home.load(r#"{"agent": "nk", "later_reviews": "FIX"}"#).unwrap();
    assert_eq!(fix.sandbox.later_reviews_file, Some(LaterReviews::Fix));
    let problems = home.load(r#"{"agent": "nk", "later_reviews": "never"}"#).unwrap_err();
    assert_eq!(problems, ["\"later_reviews\" must be fix or full, not `never`"]);
    // What `nk serve` does with it: the command line over the file, and the variable between them and the file.
    let resolve = |line: &str, env: &[(&str, &str)]| flags_of(line).over(&full.sandbox).resolve(&env_of(env)).unwrap().later_reviews;
    assert_eq!(resolve("serve", &[]), LaterReviews::Full);
    assert_eq!(resolve("serve", &[("NK_LATER_REVIEWS", "fix")]), LaterReviews::Fix);
    assert_eq!(resolve("serve --later-reviews full", &[("NK_LATER_REVIEWS", "fix")]), LaterReviews::Full);
}

#[test]
fn the_usage_names_the_switch_for_each_command_that_takes_it_and_the_long_help_names_the_variable_and_the_key() {
    for command in ["nk run ", "nk resume ", "nk serve [", "nk eval run "] {
        let start = USAGE.find(command).unwrap_or_else(|| panic!("usage lacks {command}"));
        let block: String = USAGE[start..].lines().take_while(|l| l.starts_with(command) || l.starts_with("         ")).collect::<Vec<_>>().join(" ");
        assert!(block.contains("--later-reviews fix|full"), "{command}: {block}");
    }
    let doctor = USAGE.find("nk doctor [").map(|start| USAGE[start..].lines().take_while(|l| l.starts_with("nk doctor [") || l.starts_with("  nk doctor [") || l.starts_with("         ")).collect::<Vec<_>>().join(" "));
    assert!(!doctor.unwrap_or_default().contains("--later-reviews"), "the doctor does not take it");
    assert!(USAGE.contains("NK_LATER_REVIEWS") && USAGE.contains("\"later_reviews\""), "the long help names the variable and the key");
}

// ---- (i) the words ----


fn review(seq: u64, blockers: &[&str], work: &[&str], elsewhere: &[&str]) -> Event {
    event(
        seq,
        1_000 + seq * 10,
        Some("review"),
        Some(1),
        EventKind::ReviewFinished {
            passed: blockers.is_empty(),
            blockers: blockers.iter().map(|s| s.to_string()).collect(),
            warnings: Vec::new(),
            earlier: Vec::new(),
            open_in_work: work.iter().map(|s| s.to_string()).collect(),
            open_elsewhere: elsewhere.iter().map(|s| s.to_string()).collect(),
        },
    )
}

/// The scripted run with a review of its own before the end: round 1 blocks, round 2 passes and lists what it left open.
fn run_with(work: &[&str], elsewhere: &[&str]) -> Vec<Event> {
    let mut events = scripted_run();
    let end = events.pop().unwrap();
    events.push(event(30, 9_200, Some("review"), None, EventKind::PhaseStarted { kind: PhaseKind::Review }));
    events.push(review(31, &["null deref in a.rs:3"], &[], &[]));
    events.push(review(32, &[], work, elsewhere));
    events.push(event(33, 9_300, Some("review"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }));
    events.push(end);
    events
}

fn last_line(events: &[Event]) -> String {
    let mut narrator = Narrator::new(false);
    events.iter().filter_map(|e| narrator.line(e)).last().unwrap()
}

const OLD_END: &str = "[+1m05s] run finished: accepted in 1m05s, 2 attempts, $0.7500";

#[test]
fn the_last_narration_line_says_how_many_findings_are_open_and_where() {
    let three = run_with(&["src/a.rs:1 first", "src/b.rs:2 second"], &["lib/z.rs:3 far"]);
    assert_eq!(
        last_line(&three),
        "[+1m05s] run finished: accepted with 3 open findings (2 in this run's work, 1 in code it did not change) in 1m05s, 2 attempts, $0.7500"
    );
    let one = run_with(&["src/a.rs:1 first"], &[]);
    assert_eq!(
        last_line(&one),
        "[+1m05s] run finished: accepted with 1 open finding (1 in this run's work, 0 in code it did not change) in 1m05s, 2 attempts, $0.7500"
    );
    // The same text in two rounds is one finding, as the folded state counts it.
    let mut again = run_with(&["src/a.rs:1 first"], &["lib/z.rs:3 far"]);
    let end = again.pop().unwrap();
    again.push(review(34, &[], &["src/a.rs:1 first"], &["lib/z.rs:3 far", "lib/y.rs:9 more"]));
    again.push(end);
    assert_eq!(
        last_line(&again),
        "[+1m05s] run finished: accepted with 3 open findings (1 in this run's work, 2 in code it did not change) in 1m05s, 2 attempts, $0.7500"
    );
    // A run that did not end accepted never says so.
    let mut failed = run_with(&["src/a.rs:1 first"], &[]);
    failed.pop();
    failed.push(event(40, 66_000, None, None, EventKind::RunFinished { outcome: RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable } }));
    assert!(last_line(&failed).starts_with("[+1m05s] run finished: failed at `review`: the review could not be read in 1m05s"), "{}", last_line(&failed));
}

#[test]
fn with_no_open_finding_the_last_narration_line_is_the_one_it_always_was() {
    assert_eq!(last_line(&scripted_run()), OLD_END);
    assert_eq!(last_line(&run_with(&[], &[])), OLD_END, "a run whose later review left nothing open ends as before");
}

#[test]
fn the_note_that_names_the_follow_up_is_narrated_without_verbose_and_other_info_notes_still_are_not() {
    let note = |message: &str| event(50, 9_250, None, None, EventKind::Note { level: Level::Info, message: message.into() });
    let mut narrator = Narrator::new(false);
    let shown = narrator.line(&note("follow-up mission: /runs/run_x/followup.md (read it, then nk check and nk run)"));
    assert_eq!(shown.as_deref(), Some("[+0ms] note: follow-up mission: /runs/run_x/followup.md (read it, then nk check and nk run)"));
    assert_eq!(narrator.line(&note("something quiet")), None);
}

fn status_of(events: &[Event]) -> String {
    status_text(&RunState::fold(events), events, 0)
}

#[test]
fn status_says_the_same_line_and_lists_every_finding_whole_under_two_headings() {
    let long = format!("src/long.rs:7 {}\nsecond line of the same finding", "x".repeat(300));
    let text = status_of(&run_with(&["src/a.rs:1 first", &long], &["lib/z.rs:3 far"]));
    assert!(text.contains("status:    finished, accepted with 3 open findings (2 in this run's work, 1 in code it did not change)\n"), "{text}");
    let expected_tail = format!(
        "\nOpen findings in this run's work:\n  1. src/a.rs:1 first\n  2. src/long.rs:7 {}\n     second line of the same finding\n\nOpen findings in code this run did not change:\n  1. lib/z.rs:3 far",
        "x".repeat(300)
    );
    assert!(text.ends_with(&expected_tail), "{text}");
    // Only the heading that has findings.
    let only_elsewhere = status_of(&run_with(&[], &["lib/z.rs:3 far"]));
    assert!(!only_elsewhere.contains("Open findings in this run's work:") && only_elsewhere.contains("Open findings in code this run did not change:\n  1. lib/z.rs:3 far"), "{only_elsewhere}");
}

#[test]
fn with_no_open_finding_status_is_the_text_it_always_was() {
    // The run of the existing test, byte for byte.
    let expected = "\
run:       run_x
title:     Build it
status:    finished, accepted
branch:    nk/run (from abc)
duration:  1m05s
cost:      $0.7500
attempts:  2
tokens:    0 in, 0 out, 0 cache read, 0 cache write

phases:
  build  passed   work    2 attempts
      tests: passed (250ms)";
    assert_eq!(status_of(&scripted_run()), expected);
    let with_review = status_of(&run_with(&[], &[]));
    assert!(with_review.contains("status:    finished, accepted\n") && !with_review.contains("Open findings") && !with_review.contains("open finding"), "{with_review}");
    assert!(with_review.starts_with(&expected[..expected.find("\n\nphases:").unwrap()]), "{with_review}");
}

fn row_of(events: &[Event]) -> crate::runs::RunRow {
    row_from_state("run_x", Path::new("/x/events.jsonl"), &RunState::fold(events), 0)
}

#[test]
fn runs_says_accepted_comma_n_open_and_the_json_holds_the_two_counts() {
    let row = row_of(&run_with(&["src/a.rs:1 first", "src/b.rs:2 second"], &["lib/z.rs:3 far"]));
    assert_eq!((row.outcome.as_str(), row.outcome_word), ("accepted, 3 open", "accepted"));
    let table = runs_table(std::slice::from_ref(&row));
    assert!(table.lines().nth(1).unwrap().contains("  accepted, 3 open  "), "{table}");
    let json = runs_json(&[row]);
    assert_eq!(json[0]["outcome"], "accepted", "the machine word is unchanged");
    assert_eq!((json[0]["open_in_work"].as_u64(), json[0]["open_elsewhere"].as_u64()), (Some(2), Some(1)));
    let only_elsewhere = runs_json(&[row_of(&run_with(&[], &["lib/z.rs:3 far"]))]);
    assert_eq!((only_elsewhere[0]["open_in_work"].as_u64(), only_elsewhere[0]["open_elsewhere"].as_u64()), (Some(0), Some(1)));
}

#[test]
fn with_no_open_finding_runs_and_its_json_are_what_they_always_were() {
    for events in [scripted_run(), run_with(&[], &[])] {
        let row = row_of(&events);
        assert_eq!(row.outcome, "accepted");
        let json = runs_json(&[row]);
        let mut keys: Vec<&str> = json[0].as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["cost_usd", "duration_ms", "log_path", "outcome", "run", "started_ms", "title"]);
    }
    // A run that failed with findings on record is still just failed.
    let mut failed = run_with(&["src/a.rs:1 first"], &[]);
    failed.pop();
    failed.push(event(40, 66_000, None, None, EventKind::RunFinished { outcome: RunOutcome::Cancelled }));
    assert_eq!(row_of(&failed).outcome, "cancelled");
}


#[test]
fn review_rounds_flag_and_env_are_read() {
    for line in ["run m.md --review-rounds 0", "resume run_1 --review-rounds=0", "eval run cases --review-rounds 0"] {
        assert_eq!(flags_of(line).review_rounds, Some(0), "{line}");
    }
    assert_eq!(flags_of("run m.md").review_rounds, None);
    let none = SandboxFlags::default().resolve(&env_of(&[])).unwrap();
    assert_eq!(none.review_rounds, None, "not given leaves the engine's default");
    let from_env = SandboxFlags::default().resolve(&env_of(&[("NK_REVIEW_ROUNDS", "4")])).unwrap();
    assert_eq!(from_env.review_rounds, Some(4));
    let flags = flags_of("run m.md --review-rounds 1");
    assert_eq!(flags.resolve(&env_of(&[("NK_REVIEW_ROUNDS", "4")])).unwrap().review_rounds, Some(1), "the flag wins");
    assert!(parse("run m.md --review-rounds 6").unwrap_err().contains("0 to 5"));
    assert!(parse("run m.md --review-rounds x").unwrap_err().contains("0 to 5"));
    let fault = SandboxFlags::default().resolve(&env_of(&[("NK_REVIEW_ROUNDS", "6")])).unwrap_err();
    assert!(fault.message.starts_with("NK_REVIEW_ROUNDS: ") && fault.message.contains("0 to 5"));
    assert!(parse("doctor --review-rounds 1").unwrap_err().contains("unknown flag --review-rounds"));
}
