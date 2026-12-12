//! What a report holds about tokens and the settings of the cost switches, and what
//! `compare` prints from them.

use crate::evidence::{Settings, Switches, TierModels};
use crate::report::{Report, compare};
use crate::run::{CaseResult, run_case};
use crate::testkit::*;
use crate::{Stats, Tokens, UNKNOWN};

fn case(name: &str, trials: Vec<crate::TrialResult>) -> CaseResult {
    CaseResult { name: name.into(), trials }
}

fn known() -> Settings {
    Settings {
        baseline: "record".into(),
        sandbox: "on".into(),
        runtime: "claude".into(),
        reviews: "run".into(),
        budget: "none".into(),
        models: TierModels { quick: "haiku".into(), work: "sonnet".into(), think: "opus".into(), apex: "opus".into() },
        switches: Switches {
            terse: "off".into(),
            lean_code: "off".into(),
            effort: "default".into(),
            review_effort: "default".into(),
            carry_chars: "1500".into(),
            resume_retry: "off".into(),
        },
    }
}

fn report(settings: Settings, trials: Vec<crate::TrialResult>) -> Report {
    Report::from_results(vec![case("a", trials)], 1).with_settings(settings)
}

// ---------------------------------------------------------------- tokens

#[test]
fn a_trials_tokens_are_summed_over_the_attempts_in_the_runs_own_log() {
    let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
    let step = Step::accepted(&[("out.txt", "ok")])
        .with_attempt("build", (100, 10, 1000, 50))
        .with_attempt("build", (40, 5, 2000, 0))
        .with_attempt("review", (7, 1, 0, 3));
    let result = run_case(&env.case, &FakeRunner::new(vec![step]), &ShChecker, 1).unwrap();
    assert_eq!(result.trials[0].tokens, Some(Tokens { input: 147, output: 16, cache_read: 3000, cache_write: 53 }));
}

#[test]
fn a_run_with_no_token_counts_reads_unknown_never_zero() {
    let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
    // No attempt in the log at all, an attempt that reported no tokens, and a runner that failed outright.
    let steps = vec![
        Step::accepted(&[("out.txt", "ok")]),
        Step::accepted(&[("out.txt", "ok")]).with_attempt("build", (0, 0, 0, 0)),
        Step::fault(nk_core::Fault::internal("boom")),
    ];
    let result = run_case(&env.case, &FakeRunner::new(steps), &ShChecker, 3).unwrap();
    for t in &result.trials {
        assert_eq!(t.tokens, None, "{t:?}");
    }
    let report = Report::from_results(vec![result], 0);
    assert_eq!(report.overall.tokens, None);
    assert_eq!((report.overall.mean_tokens_read(), report.overall.mean_output_tokens()), (None, None));
    assert!(report.render_table().contains("unknown"), "{}", report.render_table());
}

#[test]
fn a_cases_tokens_are_the_sum_of_its_trials_and_the_means_are_per_trial() {
    let r = report(known(), vec![trial_with_tokens(1, true, (100, 10, 400, 100)), trial_with_tokens(2, true, (200, 30, 600, 0))]);
    let s = &r.cases[0].stats;
    assert_eq!(s.tokens, Some(Tokens { input: 300, output: 40, cache_read: 1000, cache_write: 100 }));
    assert_eq!(s.mean_tokens_read(), Some(700.0), "input + cache read + cache write, over 2 trials");
    assert_eq!(s.mean_output_tokens(), Some(20.0));
    assert_eq!(r.overall.tokens, s.tokens);
}

#[test]
fn one_trial_with_unknown_tokens_makes_the_case_unknown_as_it_does_for_cost() {
    let r = report(known(), vec![trial_with_tokens(1, true, (1, 1, 1, 1)), trial(2, true, 1, Some(1.0), 1)]);
    assert_eq!(r.cases[0].stats.tokens, None);
    assert_eq!(r.cases[0].stats.mean_tokens_read(), None);
}

#[test]
fn tokens_and_switches_survive_a_round_trip_and_an_older_report_without_them_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    let r = report(known(), vec![trial_with_tokens(1, true, (1, 2, 3, 4))]);
    r.save(&path).unwrap();
    let back = Report::load(&path).unwrap();
    assert_eq!(back, r);
    assert_eq!(back.cases[0].trials[0].tokens, Some(Tokens { input: 1, output: 2, cache_read: 3, cache_write: 4 }));
    assert_eq!(back.settings.switches.terse, "off");

    let mut value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    value["settings"].as_object_mut().unwrap().remove("switches");
    value["overall"].as_object_mut().unwrap().remove("tokens");
    value["cases"][0]["stats"].as_object_mut().unwrap().remove("tokens");
    value["cases"][0]["trials"][0].as_object_mut().unwrap().remove("tokens");
    std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
    let old = Report::load(&path).unwrap();
    assert_eq!(old.settings.switches, Switches::default());
    assert_eq!((old.overall.tokens, old.cases[0].trials[0].tokens), (None, None));
}

// ---------------------------------------------------------------- settings

#[test]
fn the_five_switches_read_as_unknown_until_said_and_differences_name_each_by_its_flag() {
    assert_eq!(Switches::default().terse, UNKNOWN);
    assert_eq!(Settings::default().switches, Switches::default());
    let mut on = known();
    on.switches.terse = "on".into();
    on.switches.lean_code = "on".into();
    on.switches.effort = "high".into();
    on.switches.carry_chars = "300".into();
    on.switches.resume_retry = "on".into();
    assert_eq!(
        known().differences(&on),
        vec!["terse: off -> on", "lean-code: off -> on", "effort: default -> high", "carry-chars: 1500 -> 300", "resume-retry: off -> on"]
    );
    // A report that never said (every older one) differs from one that did: nothing can be said of the two.
    assert_eq!(Settings::default().differences(&known()).len(), 15);
}

// ---------------------------------------------------------------- compare

fn two(before_trials: Vec<crate::TrialResult>, after_trials: Vec<crate::TrialResult>, after: Settings) -> String {
    compare(&report(known(), before_trials), &report(after, after_trials)).render()
}

#[test]
fn compare_prints_for_each_case_and_in_total_the_five_figures_of_each_report_and_the_difference() {
    let mut before_trial = trial_with_tokens(1, true, (1000, 100, 0, 0));
    before_trial.cost_usd = Some(1.0);
    before_trial.duration_ms = 1000;
    let mut after_trial = trial_with_tokens(1, false, (500, 80, 100, 100));
    after_trial.cost_usd = Some(1.5);
    after_trial.duration_ms = 3000;
    let text = two(vec![before_trial], vec![after_trial], known());
    let table = &text[text.find("per case").expect("a table")..];
    let (case_part, total_part) = table.split_once("\ntotal").expect("a total");
    for part in [case_part, total_part] {
        for needle in [
            "pass rate     100% -> 0%    -100 points",
            "mean cost     $1.00 -> $1.50    +$0.50",
            "mean time     1.0s -> 3.0s    +2.0s",
            "tokens read   1000 -> 700    -300 (-30%)",
            "output tokens   100 -> 80    -20 (-20%)",
        ] {
            let squeezed: String = part.split_whitespace().collect::<Vec<_>>().join(" ");
            let want: String = needle.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(squeezed.contains(&want), "{want:?} not in {part}");
        }
    }
    assert!(case_part.contains("\na\n") || case_part.contains("\n  a\n") || case_part.contains(" a\n"), "the case is named: {case_part}");
}

#[test]
fn compare_names_the_one_switch_that_differs_above_the_table_and_says_nothing_else_differs() {
    let mut on = known();
    on.switches.terse = "on".into();
    let text = two(vec![trial_with_tokens(1, true, (10, 1, 0, 0))], vec![trial_with_tokens(1, true, (8, 1, 0, 0))], on);
    let before_table = &text[..text.find("per case").unwrap()];
    assert!(before_table.contains("terse: off -> on"), "{text}");
    assert!(!before_table.contains("warning"), "only a cost switch differs, so nothing else does: {text}");
    assert!(before_table.contains("differ in these recorded settings"), "{text}");
    assert!(!before_table.contains("only"), "it no longer claims that nothing else differs: {text}");
}

#[test]
fn reviews_and_budget_are_recorded_and_a_difference_in_either_is_named_and_is_not_a_switch() {
    let mut other = known();
    other.reviews = "read-only".into();
    other.budget = "$0.50".into();
    assert_eq!(known().other_differences(&other), vec!["reviews: run -> read-only", "budget: none -> $0.50"]);
    assert!(known().switch_differences(&other).is_empty());
    let mut with_terse = known();
    with_terse.switches.terse = "on".into();
    let text = two(vec![trial_with_tokens(1, true, (10, 1, 0, 0))], vec![trial_with_tokens(1, true, (8, 1, 0, 0))], other);
    assert!(text.starts_with("warning: these reports were made with different settings"), "{text}");
    // The reviews of one report against the terse of the other: both are named, and the warning says the change is not the switch's alone.
    let text = compare(&report(known(), vec![trial(1, true, 1, Some(1.0), 1)]), &report({ let mut s = with_terse; s.reviews = "read-only".into(); s }, vec![trial(1, true, 1, Some(1.0), 1)])).render();
    assert!(text.contains("reviews: run -> read-only") && text.contains("terse: off -> on") && text.contains("also differ"), "{text}");
}

// ---- an attempt that reported no usage makes the trial's tokens unknown (B1)

fn tokens_of_steps(steps: Vec<Step>) -> Option<Tokens> {
    let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
    run_case(&env.case, &FakeRunner::new(steps), &ShChecker, 1).unwrap().trials[0].tokens
}

#[test]
fn an_attempt_that_reported_no_usage_makes_the_trial_unknown_however_much_the_others_reported() {
    // Attempt 1 was killed at its timeout (no result line: no tokens, no cost); attempt 2 passed.
    let killed_then_passed = Step::accepted(&[("out.txt", "ok")]).with_attempt_without_usage("build").with_attempt("build", (5, 6, 100, 20));
    assert_eq!(tokens_of_steps(vec![killed_then_passed]), None, "30 minutes of reading are not free");
    // The same with the order the other way round.
    let passed_then_killed = Step::accepted(&[("out.txt", "ok")]).with_attempt("build", (5, 6, 100, 20)).with_attempt_without_usage("review");
    assert_eq!(tokens_of_steps(vec![passed_then_killed]), None);
    // Every attempt reported: the sum, as before.
    let all = Step::accepted(&[("out.txt", "ok")]).with_attempt("build", (5, 6, 100, 20)).with_attempt("build", (1, 1, 1, 1));
    assert_eq!(tokens_of_steps(vec![all]), Some(Tokens { input: 6, output: 7, cache_read: 101, cache_write: 21 }));
    // An attempt that reported a cost of 0 and no tokens (a resume of a session that is gone) did report: it spent nothing.
    let gone = Step::accepted(&[("out.txt", "ok")]).with_attempt_costing("build", (0, 0, 0, 0), 0.0).with_attempt("build", (5, 6, 100, 20));
    assert_eq!(tokens_of_steps(vec![gone]), Some(Tokens { input: 5, output: 6, cache_read: 100, cache_write: 20 }));
}

#[test]
fn a_case_with_one_such_trial_has_unknown_tokens_and_compare_prints_unknown_and_no_difference() {
    let env = Env::new(&[], &[grader_contains("has-ok", "out.txt", "ok")]);
    let good = || Step::accepted(&[("out.txt", "ok")]).with_attempt("build", (5, 6, 100, 20));
    let killed = Step::accepted(&[("out.txt", "ok")]).with_attempt_without_usage("build").with_attempt("build", (5, 6, 100, 20));
    let result = run_case(&env.case, &FakeRunner::new(vec![good(), killed, good()]), &ShChecker, 3).unwrap();
    assert_eq!((result.trials[0].tokens.is_some(), result.trials[1].tokens, result.trials[2].tokens.is_some()), (true, None, true));
    let after = Report::from_results(vec![result], 2).with_settings(known());
    assert_eq!((after.cases[0].stats.tokens, after.cases[0].stats.mean_tokens_read(), after.overall.mean_output_tokens()), (None, None, None));
    let before = Report::from_results(vec![case("case", vec![trial_with_tokens(1, true, (100, 10, 0, 0))])], 1).with_settings(known());
    let text = compare(&before, &after).render();
    for row in text.lines().filter(|l| l.contains("tokens read") || l.contains("output tokens")) {
        assert!(row.contains("100 -> unknown") || row.contains("10 -> unknown"), "{row}");
        assert!(row.trim_end().ends_with("n/a"), "no difference is taken from an unknown: {row}");
    }
    assert!(text.lines().filter(|l| l.contains("-> unknown")).count() >= 4, "per case and in total, both rows: {text}");
}

#[test]
fn a_report_records_both_efforts_and_compare_names_either_when_it_differs() {
    // The writers' effort differs: that one is named, and the reviewers' is not.
    let mut writers = known();
    writers.switches.effort = "low".into();
    assert_eq!(known().switch_differences(&writers), vec!["effort: default -> low"]);
    // The reviewers' effort differs: that one is named, and the writers' is not.
    let mut reviewers = known();
    reviewers.switches.review_effort = "medium".into();
    assert_eq!(known().switch_differences(&reviewers), vec!["review-effort: default -> medium"]);
    let text = two(vec![trial_with_tokens(1, true, (10, 1, 0, 0))], vec![trial_with_tokens(1, true, (8, 1, 0, 0))], reviewers);
    let before_table = &text[..text.find("per case").unwrap()];
    assert!(before_table.contains("review-effort: default -> medium") && !before_table.contains("effort: default -> low"), "{text}");
    // Both are recorded and survive the file.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    let mut both = known();
    both.switches.effort = "low".into();
    both.switches.review_effort = "high".into();
    report(both, vec![trial_with_tokens(1, true, (1, 2, 3, 4))]).save(&path).unwrap();
    let back = Report::load(&path).unwrap();
    assert_eq!((back.settings.switches.effort.as_str(), back.settings.switches.review_effort.as_str()), ("low", "high"));
    // A report saved before the field existed reads `unknown` for it, and compare says it cannot tell.
    let mut value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    value["settings"]["switches"].as_object_mut().unwrap().remove("review_effort");
    std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
    let old = Report::load(&path).unwrap();
    assert_eq!(old.settings.switches.review_effort, UNKNOWN);
    assert_eq!(known().switch_differences(&old.settings), vec!["effort: default -> low", "review-effort: default -> unknown"]);
}

#[test]
fn compare_says_so_when_something_else_differs_as_well() {
    let mut other = known();
    other.switches.terse = "on".into();
    other.models.work = "opus".into();
    let text = two(vec![trial_with_tokens(1, true, (10, 1, 0, 0))], vec![trial_with_tokens(1, true, (8, 1, 0, 0))], other);
    let before_table = &text[..text.find("per case").unwrap()];
    assert!(before_table.starts_with("warning: these reports were made with different settings"), "{text}");
    assert!(before_table.contains("terse: off -> on") && before_table.contains("model for work: sonnet -> opus"), "{text}");
    assert!(before_table.contains("also"), "it says other things differ besides the switch: {text}");
}

#[test]
fn compare_with_nothing_different_names_no_setting_and_unknown_tokens_print_as_unknown() {
    let text = two(vec![trial(1, true, 1000, Some(1.0), 1)], vec![trial_with_tokens(1, true, (5, 5, 5, 5))], known());
    assert!(!text.contains("differ") && !text.contains("warning"), "{text}");
    let row = text.lines().find(|l| l.contains("tokens read")).expect("a tokens row");
    assert!(row.contains("unknown -> 15"), "{row}");
    assert!(row.trim_end().ends_with("n/a"), "no difference can be taken from an unknown: {row}");
}

#[test]
fn a_case_in_only_one_report_gets_no_row_and_the_existing_summary_is_still_there() {
    let before = Report::from_results(vec![case("gone", vec![trial(1, true, 1, Some(1.0), 1)]), case("kept", vec![trial(1, true, 1, Some(1.0), 1)])], 1);
    let after = Report::from_results(vec![case("kept", vec![trial(1, true, 1, Some(1.0), 1)]), case("new", vec![trial(1, true, 1, Some(1.0), 1)])], 2);
    let text = compare(&before, &after).render();
    assert!(text.contains("added: new") && text.contains("removed: gone"), "{text}");
    let table = &text[text.find("per case").unwrap()..];
    assert!(table.contains("kept") && !table.contains("gone") && !table.contains("new"), "{table}");
    assert!(text.contains("overall: pass rate"), "the one-line summary stays: {text}");
}

#[test]
fn stats_of_no_trials_have_no_tokens() {
    let s: Stats = Report::from_results(vec![], 0).overall;
    assert_eq!((s.tokens, s.mean_tokens_read()), (None, None));
}
