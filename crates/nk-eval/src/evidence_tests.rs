//! Tests for what a report records about the settings it was made under and about proof.

use crate::evidence::{Settings, TierModels};
use crate::report::{Report, compare};
use crate::run::{CaseResult, TrialResult};
use crate::testkit::trial;

fn case(name: &str, trials: Vec<TrialResult>) -> CaseResult {
    CaseResult { name: name.into(), trials }
}

fn known_settings() -> Settings {
    Settings {
        baseline: "record".into(),
        sandbox: "on".into(),
        runtime: "claude".into(),
        models: TierModels { quick: "haiku".into(), work: "sonnet".into(), think: "opus".into(), apex: "opus".into() },
        ..Settings::default()
    }
}

fn one_case_report(settings: Settings) -> Report {
    Report::from_results(vec![case("a", vec![trial(1, true, 1000, Some(1.0), 1)])], 1).with_settings(settings)
}

#[test]
fn a_report_without_settings_reads_as_unknown_and_with_them_records_them() {
    let plain = Report::from_results(vec![], 0);
    assert_eq!(plain.settings, Settings::default());
    assert_eq!(plain.settings.baseline, "unknown");
    assert_eq!(one_case_report(known_settings()).settings.models.work, "sonnet");
}

#[test]
fn settings_are_saved_with_the_report_and_an_old_report_without_them_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    one_case_report(known_settings()).save(&path).unwrap();
    assert_eq!(Report::load(&path).unwrap().settings, known_settings());

    // What a report saved before settings and proof counts existed looks like.
    let mut value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("settings");
    let strip = |stats: &mut serde_json::Value| {
        let stats = stats.as_object_mut().unwrap();
        stats.remove("proved_phases");
        stats.remove("not_proved_phases");
    };
    strip(&mut value["overall"]);
    strip(&mut value["cases"][0]["stats"]);
    strip(&mut value["cases"][0]["trials"][0]);
    std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();

    let old = Report::load(&path).unwrap();
    assert_eq!(old.settings, Settings::default());
    assert_eq!((old.overall.proved_phases, old.overall.not_proved_phases), (0, 0));
    assert_eq!((old.cases[0].trials[0].proved_phases, old.cases[0].trials[0].not_proved_phases), (0, 0));
}

#[test]
fn compare_warns_before_any_number_when_the_settings_differ_and_names_each_difference() {
    let before = one_case_report(known_settings());
    let mut changed = known_settings();
    changed.baseline = "require".into();
    changed.sandbox = "off".into();
    changed.models.work = "opus".into();
    let c = compare(&before, &one_case_report(changed));
    assert_eq!(
        c.settings_differences,
        vec!["baseline mode: record -> require", "sandbox: on -> off", "model for work: sonnet -> opus"]
    );
    let text = c.render();
    assert!(text.starts_with("warning: these reports were made with different settings"), "{text}");
    let warning_end = text.find("worse:").unwrap();
    for line in &c.settings_differences {
        assert!(text[..warning_end].contains(line.as_str()), "{text}");
    }
    assert!(!text[..warning_end].contains("pass rate"), "no number before the warning ends: {text}");
}

#[test]
fn compare_says_nothing_about_settings_when_they_match() {
    let c = compare(&one_case_report(known_settings()), &one_case_report(known_settings()));
    assert!(c.settings_differences.is_empty());
    assert!(c.render().starts_with("worse: 0"), "{}", c.render());
}

#[test]
fn a_report_that_did_not_record_settings_is_flagged_against_one_that_did() {
    let c = compare(&Report::from_results(vec![], 1), &one_case_report(known_settings()));
    assert!(c.settings_differences.contains(&"sandbox: unknown -> on".to_string()), "{:?}", c.settings_differences);
    assert_eq!(c.settings_differences.len(), 7);
}

#[test]
fn two_reports_that_both_left_settings_unknown_raise_no_warning() {
    let c = compare(&Report::from_results(vec![], 1), &Report::from_results(vec![], 2));
    assert!(c.settings_differences.is_empty());
}

#[test]
fn different_settings_never_change_which_cases_are_better_or_worse() {
    let mut changed = known_settings();
    changed.runtime = "codex".into();
    let c = compare(&one_case_report(known_settings()), &one_case_report(changed));
    assert_eq!((c.better.len(), c.worse.len(), c.same.len()), (0, 0, 1));
    assert!(!c.has_regression());
}

#[test]
fn proved_and_not_proved_phases_add_up_per_case_and_overall_and_show_in_the_table() {
    let mut a1 = trial(1, true, 1, Some(0.0), 1);
    a1.proved_phases = 2;
    a1.not_proved_phases = 1;
    let mut a2 = trial(2, true, 1, Some(0.0), 1);
    a2.proved_phases = 1;
    let b1 = trial(1, true, 1, Some(0.0), 1);
    let report = Report::from_results(vec![case("a", vec![a1, a2]), case("b", vec![b1])], 0);
    let (a, b) = (&report.cases[0].stats, &report.cases[1].stats);
    assert_eq!((a.proved_phases, a.not_proved_phases), (3, 1));
    assert_eq!((b.proved_phases, b.not_proved_phases), (0, 0));
    assert_eq!((report.overall.proved_phases, report.overall.not_proved_phases), (3, 1));
    let table = report.render_table();
    let lines: Vec<&str> = table.lines().collect();
    assert!(lines[0].trim_end().ends_with("proved"), "{table}");
    assert!(lines[1].trim_end().ends_with("3/4"), "{table}");
    assert!(lines[2].trim_end().ends_with('-'), "a case with no baseline shows a dash: {table}");
    assert!(lines[3].trim_end().ends_with("3/4"), "{table}");
}
