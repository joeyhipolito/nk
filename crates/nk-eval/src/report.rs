//! Scoring: folding trial results into a report, comparing two reports, and printing them.

use crate::evidence::{Settings, UNKNOWN};
use crate::run::{CaseResult, TrialResult};
use crate::tokens::Tokens;
use nk_core::{Fault, Outcome};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

/// Pass rates closer than this count as equal.
const EPSILON: f64 = 1e-9;

/// The numbers for one case, or for every case pooled together.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// Trials counted.
    pub trials: u32,
    /// Trials that passed.
    pub passed_trials: u32,
    /// `passed_trials / trials`, or 0 when there are no trials.
    pub pass_rate: f64,
    /// True only when there is at least one trial and every trial passed.
    pub all_trials_pass: bool,
    /// Mean run time in milliseconds.
    pub mean_duration_ms: f64,
    /// Mean cost, or `None` if any trial had no cost.
    pub mean_cost_usd: Option<f64>,
    /// Mean worker attempts per trial.
    pub mean_attempts: f64,
    /// Accepted work phases, over every trial counted, that a check proved: it failed before
    /// the work and passed after it. Zero for runs with no baseline in their log.
    #[serde(default)]
    pub proved_phases: u32,
    /// Accepted work phases, over every trial counted, whose checks had already passed
    /// before the work.
    #[serde(default)]
    pub not_proved_phases: u32,
    /// Tokens summed over every trial counted. `None` ("unknown") when there is no trial or any trial's
    /// tokens are unknown, as for the cost; it is never 0 by guess.
    #[serde(default)]
    pub tokens: Option<Tokens>,
}

impl Stats {
    /// Mean tokens read per trial (input + cache read + cache write), or `None` when unknown.
    pub fn mean_tokens_read(&self) -> Option<f64> {
        self.tokens.filter(|_| self.trials > 0).map(|t| t.read() as f64 / f64::from(self.trials))
    }

    /// Mean output tokens per trial, or `None` when unknown.
    pub fn mean_output_tokens(&self) -> Option<f64> {
        self.tokens.filter(|_| self.trials > 0).map(|t| t.output as f64 / f64::from(self.trials))
    }

    fn from_trials(trials: &[&TrialResult]) -> Self {
        let n = trials.len();
        let passed = trials.iter().filter(|t| t.passed).count();
        let mean = |sum: f64| if n == 0 { 0.0 } else { sum / n as f64 };
        let costs: Option<Vec<f64>> = trials.iter().map(|t| t.cost_usd).collect();
        Stats {
            trials: n as u32,
            passed_trials: passed as u32,
            pass_rate: mean(passed as f64),
            all_trials_pass: n > 0 && passed == n,
            mean_duration_ms: mean(trials.iter().map(|t| t.duration_ms as f64).sum()),
            mean_cost_usd: costs.filter(|c| !c.is_empty()).map(|c| c.iter().sum::<f64>() / c.len() as f64),
            mean_attempts: mean(trials.iter().map(|t| f64::from(t.attempts)).sum()),
            proved_phases: trials.iter().map(|t| t.proved_phases).sum(),
            not_proved_phases: trials.iter().map(|t| t.not_proved_phases).sum(),
            tokens: if n == 0 { None } else { trials.iter().try_fold(Tokens::default(), |sum, t| t.tokens.map(|t| sum.plus(&t))) },
        }
    }
}

/// One case's scores and its trials.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseReport {
    /// The case's name.
    pub name: String,
    /// Scores over this case's trials.
    pub stats: Stats,
    /// The raw trials, kept so a bad score can be traced to its run log.
    pub trials: Vec<TrialResult>,
}

/// The scored result of running a set of cases. Saved as JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// When the report was made, in milliseconds since the Unix epoch.
    pub created_ms: u64,
    /// The settings the numbers were made under. `"unknown"` for anything the caller did not
    /// say (see [`Report::with_settings`]) and for reports saved before this was recorded.
    #[serde(default)]
    pub settings: Settings,
    /// One entry per case, in the order they ran.
    pub cases: Vec<CaseReport>,
    /// Scores pooled over every trial of every case.
    pub overall: Stats,
}

impl Report {
    /// Scores `results`. `created_ms` is stored as given (pass `nk_core::now_ms()`). The
    /// settings read as unknown until [`Report::with_settings`] says what they were.
    pub fn from_results(results: Vec<CaseResult>, created_ms: u64) -> Self {
        let cases: Vec<CaseReport> = results
            .into_iter()
            .map(|r| CaseReport { name: r.name, stats: Stats::from_trials(&r.trials.iter().collect::<Vec<_>>()), trials: r.trials })
            .collect();
        let all: Vec<&TrialResult> = cases.iter().flat_map(|c| c.trials.iter()).collect();
        let overall = Stats::from_trials(&all);
        Report { created_ms, settings: Settings::default(), cases, overall }
    }

    /// The same report, recording the settings it was made under. `compare` warns when two
    /// reports were made under different ones.
    pub fn with_settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Writes the report as pretty JSON. The file appears whole or not at all.
    pub fn save(&self, path: &Path) -> Outcome<()> {
        let text = serde_json::to_string_pretty(self).map_err(|e| Fault::internal(format!("encode report: {e}")))?;
        let partial = path.with_extension("json.partial");
        fs::write(&partial, text).map_err(|e| Fault::io(format!("write {}: {e}", partial.display())))?;
        fs::rename(&partial, path).map_err(|e| Fault::io(format!("move report to {}: {e}", path.display())))
    }

    /// Reads a report written by [`Report::save`].
    pub fn load(path: &Path) -> Outcome<Self> {
        let text = fs::read_to_string(path).map_err(|e| Fault::io(format!("read {}: {e}", path.display())))?;
        serde_json::from_str(&text).map_err(|e| Fault::invalid(format!("{}: {e}", path.display())))
    }

    /// A plain-text table: one row per case and a final row for everything. `read` and `output` are
    /// the mean tokens per trial (`unknown` when any trial's are, never 0). The last column
    /// is the accepted work phases proved by a check that failed before the work, out of those
    /// with a baseline, or `-` when none had one.
    pub fn render_table(&self) -> String {
        let width = self.cases.iter().map(|c| c.name.chars().count()).max().unwrap_or(0).max("overall".len());
        let mut out = String::new();
        let _ = writeln!(out, "{:<width$}  trials  passed  rate  all  duration  cost    attempts  read     output   proved", "case");
        for (name, s) in self.cases.iter().map(|c| (c.name.as_str(), &c.stats)).chain([("overall", &self.overall)]) {
            let _ = writeln!(
                out,
                "{name:<width$}  {:>6}  {:>6}  {:>4}  {:<3}  {:>8}  {:<6}  {:<8.1}  {:<7}  {:<7}  {}",
                s.trials,
                s.passed_trials,
                percent(s.pass_rate),
                if s.all_trials_pass { "yes" } else { "no" },
                seconds(s.mean_duration_ms),
                cost(s.mean_cost_usd),
                s.mean_attempts,
                tokens_text(s.mean_tokens_read()),
                tokens_text(s.mean_output_tokens()),
                proved(s),
            );
        }
        out
    }
}

fn percent(rate: f64) -> String {
    format!("{:.0}%", rate * 100.0)
}

fn seconds(ms: f64) -> String {
    format!("{:.1}s", ms / 1000.0)
}

fn cost(usd: Option<f64>) -> String {
    usd.map_or_else(|| "n/a".to_string(), |c| format!("${c:.2}"))
}

fn proved(s: &Stats) -> String {
    let with_baseline = s.proved_phases + s.not_proved_phases;
    if with_baseline == 0 { "-".to_string() } else { format!("{}/{with_baseline}", s.proved_phases) }
}

// ---------------------------------------------------------------- comparing

/// How one case moved between two reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseChange {
    /// The case's name.
    pub name: String,
    /// Its scores in the earlier report.
    pub before: Stats,
    /// Its scores in the later report.
    pub after: Stats,
}

/// How the pooled scores moved. A delta is later minus earlier.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverallChange {
    /// Change in pass rate (1.0 is 100 points).
    pub pass_rate_delta: f64,
    /// Change in mean run time in milliseconds.
    pub mean_duration_ms_delta: f64,
    /// Change in mean cost, or `None` when either side has no cost.
    pub mean_cost_usd_delta: Option<f64>,
    /// Change in mean attempts.
    pub mean_attempts_delta: f64,
}

/// What changed between an earlier report and a later one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    /// How the settings differ, one line each (`name: earlier -> later`). When this is not
    /// empty the two reports were made under different conditions and the numbers below may
    /// not mean the same thing.
    #[serde(default)]
    pub settings_differences: Vec<String>,
    /// The part of `settings_differences` that is a cost switch (`terse: off -> on`).
    #[serde(default)]
    pub switch_differences: Vec<String>,
    /// The part of `settings_differences` that is not a cost switch.
    #[serde(default)]
    pub other_differences: Vec<String>,
    /// Every case in both reports, in the later report's order, with its scores in each.
    #[serde(default)]
    pub changes: Vec<CaseChange>,
    /// Everything pooled, in the earlier report.
    #[serde(default)]
    pub before_overall: Stats,
    /// Everything pooled, in the later report.
    #[serde(default)]
    pub after_overall: Stats,
    /// Cases whose pass rate went up.
    pub better: Vec<CaseChange>,
    /// Cases whose pass rate went down.
    pub worse: Vec<CaseChange>,
    /// Cases whose pass rate did not change.
    pub same: Vec<CaseChange>,
    /// Cases only in the later report.
    pub added: Vec<String>,
    /// Cases only in the earlier report.
    pub removed: Vec<String>,
    /// The pooled change.
    pub overall: OverallChange,
}

/// Compares an earlier report with a later one, case by case on pass rate. Cost, time and
/// attempts are shown but never decide better or worse. Differences in the settings the two
/// were made under are listed apart, and never change which cases are better or worse.
pub fn compare(before: &Report, after: &Report) -> Comparison {
    let (mut better, mut worse, mut same, mut added, mut changes) = (vec![], vec![], vec![], vec![], vec![]);
    for case in &after.cases {
        match before.cases.iter().find(|b| b.name == case.name) {
            None => added.push(case.name.clone()),
            Some(old) => {
                let change = CaseChange { name: case.name.clone(), before: old.stats.clone(), after: case.stats.clone() };
                changes.push(change.clone());
                let delta = case.stats.pass_rate - old.stats.pass_rate;
                if delta > EPSILON {
                    better.push(change);
                } else if delta < -EPSILON {
                    worse.push(change);
                } else {
                    same.push(change);
                }
            }
        }
    }
    let removed = before
        .cases
        .iter()
        .filter(|b| !after.cases.iter().any(|a| a.name == b.name))
        .map(|b| b.name.clone())
        .collect();
    let (b, a) = (&before.overall, &after.overall);
    let overall = OverallChange {
        pass_rate_delta: a.pass_rate - b.pass_rate,
        mean_duration_ms_delta: a.mean_duration_ms - b.mean_duration_ms,
        mean_cost_usd_delta: a.mean_cost_usd.zip(b.mean_cost_usd).map(|(a, b)| a - b),
        mean_attempts_delta: a.mean_attempts - b.mean_attempts,
    };
    Comparison {
        settings_differences: before.settings.differences(&after.settings),
        switch_differences: before.settings.switch_differences(&after.settings),
        other_differences: before.settings.other_differences(&after.settings),
        changes,
        before_overall: before.overall.clone(),
        after_overall: after.overall.clone(),
        better,
        worse,
        same,
        added,
        removed,
        overall,
    }
}

/// One row of the table: a label, `before -> after`, and the difference.
fn row(label: &str, before: &str, after: &str, change: &str) -> String {
    format!("  {label:<14}{:<30}{change}\n", format!("{before} -> {after}"))
}

/// The difference of two amounts that may be unknown, as `+0.50`-style text from `show`; `n/a` when either is unknown.
fn change_of(before: Option<f64>, after: Option<f64>, show: impl Fn(f64) -> String) -> String {
    match before.zip(after) {
        Some((b, a)) => show(a - b),
        None => "n/a".to_string(),
    }
}

/// A count of tokens, or `unknown`.
fn tokens_text(mean: Option<f64>) -> String {
    mean.map_or_else(|| UNKNOWN.to_string(), |t| format!("{t:.0}"))
}

/// The difference of two mean token counts: `-300 (-30%)`, without the percentage when the earlier one is 0.
fn tokens_change(before: Option<f64>, after: Option<f64>) -> String {
    change_of(before, after, |d| match before {
        Some(b) if b.abs() > f64::EPSILON => format!("{d:+.0} ({:+.0}%)", d / b * 100.0),
        _ => format!("{d:+.0}"),
    })
}

/// The five rows for one case or for the total: pass rate, mean cost, mean time, mean tokens read and mean output tokens.
fn rows(b: &Stats, a: &Stats) -> String {
    let money = |d: f64| format!("{}${:.2}", if d < 0.0 { "-" } else { "+" }, d.abs());
    let mut out = String::new();
    out.push_str(&row("pass rate", &percent(b.pass_rate), &percent(a.pass_rate), &format!("{:+.0} points", (a.pass_rate - b.pass_rate) * 100.0)));
    out.push_str(&row("mean cost", &cost(b.mean_cost_usd), &cost(a.mean_cost_usd), &change_of(b.mean_cost_usd, a.mean_cost_usd, money)));
    out.push_str(&row(
        "mean time",
        &seconds(b.mean_duration_ms),
        &seconds(a.mean_duration_ms),
        &format!("{:+.1}s", (a.mean_duration_ms - b.mean_duration_ms) / 1000.0),
    ));
    let (br, ar) = (b.mean_tokens_read(), a.mean_tokens_read());
    out.push_str(&row("tokens read", &tokens_text(br), &tokens_text(ar), &tokens_change(br, ar)));
    let (bo, ao) = (b.mean_output_tokens(), a.mean_output_tokens());
    out.push_str(&row("output tokens", &tokens_text(bo), &tokens_text(ao), &tokens_change(bo, ao)));
    out
}

impl Comparison {
    /// True when any case got worse.
    pub fn has_regression(&self) -> bool {
        !self.worse.is_empty()
    }

    /// A plain-text summary: a warning first when the settings differ, then the cases in each
    /// group, then the pooled change.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if !self.other_differences.is_empty() {
            let _ = writeln!(out, "warning: these reports were made with different settings, so the numbers may not be comparable:");
            for line in &self.settings_differences {
                let _ = writeln!(out, "  {line}");
            }
            if !self.switch_differences.is_empty() {
                let _ = writeln!(out, "  (the cost switches are among them, but other settings also differ, so the change cannot be put down to the switches alone)");
            }
            out.push('\n');
        } else if !self.switch_differences.is_empty() {
            let _ = writeln!(out, "the two reports differ in these recorded settings (what a report does not record may differ too):");
            for line in &self.switch_differences {
                let _ = writeln!(out, "  {line}");
            }
            out.push('\n');
        }
        for (title, group) in [("worse", &self.worse), ("better", &self.better), ("same", &self.same)] {
            let _ = writeln!(out, "{title}: {}", group.len());
            for c in group {
                let _ = writeln!(out, "  {}  {} -> {}", c.name, percent(c.before.pass_rate), percent(c.after.pass_rate));
            }
        }
        for (title, names) in [("added", &self.added), ("removed", &self.removed)] {
            if !names.is_empty() {
                let _ = writeln!(out, "{title}: {}", names.join(", "));
            }
        }
        let o = &self.overall;
        let _ = writeln!(
            out,
            "overall: pass rate {:+.0} points, time {:+.1}s, cost {}, attempts {:+.1}",
            o.pass_rate_delta * 100.0,
            o.mean_duration_ms_delta / 1000.0,
            o.mean_cost_usd_delta.map_or_else(|| "n/a".to_string(), |c| format!("{c:+.2} USD")),
            o.mean_attempts_delta,
        );
        out.push_str("\nper case (earlier -> later, and the change):\n");
        for c in &self.changes {
            let _ = writeln!(out, "{}", c.name);
            out.push_str(&rows(&c.before, &c.after));
        }
        out.push_str("\ntotal\n");
        out.push_str(&rows(&self.before_overall, &self.after_overall));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::trial;

    fn case(name: &str, trials: Vec<TrialResult>) -> CaseResult {
        CaseResult { name: name.into(), trials }
    }

    #[test]
    fn case_stats_cover_pass_rate_all_pass_and_means() {
        let report = Report::from_results(
            vec![case("a", vec![trial(1, true, 1000, Some(1.0), 1), trial(2, false, 3000, Some(2.0), 3)])],
            7,
        );
        let s = &report.cases[0].stats;
        assert_eq!((s.trials, s.passed_trials), (2, 1));
        assert!((s.pass_rate - 0.5).abs() < EPSILON);
        assert!(!s.all_trials_pass);
        assert!((s.mean_duration_ms - 2000.0).abs() < EPSILON);
        assert_eq!(s.mean_cost_usd, Some(1.5));
        assert!((s.mean_attempts - 2.0).abs() < EPSILON);
        assert_eq!(report.created_ms, 7);
    }

    #[test]
    fn all_trials_pass_is_true_only_when_every_trial_passed() {
        let report = Report::from_results(
            vec![
                case("good", vec![trial(1, true, 1, Some(0.0), 1), trial(2, true, 1, Some(0.0), 1)]),
                case("bad", vec![trial(1, true, 1, Some(0.0), 1), trial(2, false, 1, Some(0.0), 1)]),
            ],
            0,
        );
        assert!(report.cases[0].stats.all_trials_pass);
        assert!(!report.cases[1].stats.all_trials_pass);
        assert!(!report.overall.all_trials_pass);
        assert_eq!((report.overall.trials, report.overall.passed_trials), (4, 3));
    }

    #[test]
    fn mean_cost_is_unknown_when_any_trial_has_no_cost() {
        let report = Report::from_results(
            vec![
                case("a", vec![trial(1, true, 1, Some(1.0), 1), trial(2, true, 1, None, 1)]),
                case("b", vec![trial(1, true, 1, Some(1.0), 1)]),
            ],
            0,
        );
        assert_eq!(report.cases[0].stats.mean_cost_usd, None);
        assert_eq!(report.cases[1].stats.mean_cost_usd, Some(1.0));
        assert_eq!(report.overall.mean_cost_usd, None, "one missing cost makes the overall cost unknown");
    }

    #[test]
    fn an_empty_report_has_no_vacuous_success() {
        let report = Report::from_results(vec![], 0);
        assert_eq!(report.overall.trials, 0);
        assert!(!report.overall.all_trials_pass);
        assert_eq!(report.overall.mean_cost_usd, None);
        assert!(report.overall.pass_rate.abs() < EPSILON);
    }

    #[test]
    fn a_report_survives_a_round_trip_through_a_json_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        let report = Report::from_results(vec![case("a", vec![trial(1, true, 5, None, 2)])], 9);
        report.save(&path).unwrap();
        assert_eq!(Report::load(&path).unwrap(), report);
        assert!(!dir.path().join("report.json.partial").exists());
        std::fs::write(&path, "not json").unwrap();
        assert!(Report::load(&path).is_err());
        assert!(Report::load(&dir.path().join("missing.json")).is_err());
    }

    #[test]
    fn compare_sorts_cases_into_better_worse_and_same() {
        let before = Report::from_results(
            vec![
                case("improves", vec![trial(1, false, 1000, Some(1.0), 3)]),
                case("regresses", vec![trial(1, true, 1000, Some(1.0), 1), trial(2, true, 1000, Some(1.0), 1)]),
                case("steady", vec![trial(1, true, 1000, Some(1.0), 1)]),
                case("dropped", vec![trial(1, true, 1, Some(1.0), 1)]),
            ],
            1,
        );
        let after = Report::from_results(
            vec![
                case("improves", vec![trial(1, true, 2000, Some(2.0), 1)]),
                case("regresses", vec![trial(1, true, 1000, Some(1.0), 1), trial(2, false, 1000, Some(1.0), 2)]),
                case("steady", vec![trial(1, true, 9000, Some(9.0), 4)]),
                case("fresh", vec![trial(1, true, 1, Some(1.0), 1)]),
            ],
            2,
        );
        let c = compare(&before, &after);
        let names = |v: &[CaseChange]| v.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&c.better), ["improves"]);
        assert_eq!(names(&c.worse), ["regresses"]);
        assert_eq!(names(&c.same), ["steady"], "cost and time alone never make a case better or worse");
        assert_eq!(c.added, ["fresh"]);
        assert_eq!(c.removed, ["dropped"]);
        assert!(c.has_regression());
        // Pooled: 4 of 5 trials passed before and 4 of 5 after, so the overall rate is flat.
        assert!(c.overall.pass_rate_delta.abs() < 1e-9, "{}", c.overall.pass_rate_delta);
        assert_eq!(c.overall.mean_cost_usd_delta.map(|d| (d * 100.0).round()), Some(180.0));
    }

    #[test]
    fn comparing_a_report_with_itself_shows_no_change() {
        let report = Report::from_results(vec![case("a", vec![trial(1, true, 1, Some(1.0), 1)])], 1);
        let c = compare(&report, &report);
        assert!(c.better.is_empty() && c.worse.is_empty() && c.added.is_empty() && c.removed.is_empty());
        assert_eq!(c.same.len(), 1);
        assert!(!c.has_regression());
    }

    #[test]
    fn the_text_table_lists_every_case_and_an_overall_row() {
        let report = Report::from_results(
            vec![
                case("add-parser", vec![trial(1, true, 12_300, Some(0.456), 1)]),
                case("fix-bug", vec![trial(1, false, 500, None, 3)]),
            ],
            0,
        );
        let table = report.render_table();
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 4, "{table}");
        assert!(lines[1].starts_with("add-parser"), "{table}");
        assert!(lines[1].contains("100%") && lines[1].contains("12.3s") && lines[1].contains("$0.46"), "{table}");
        assert!(lines[2].contains("0%") && lines[2].contains("n/a"), "{table}");
        assert!(lines[3].starts_with("overall") && lines[3].contains("50%"), "{table}");
    }

    #[test]
    fn the_comparison_text_names_regressions() {
        let before = Report::from_results(vec![case("a", vec![trial(1, true, 1000, Some(1.0), 1)])], 1);
        let after = Report::from_results(vec![case("a", vec![trial(1, false, 3000, Some(1.5), 2)])], 2);
        let text = compare(&before, &after).render();
        assert!(text.contains("worse: 1"), "{text}");
        assert!(text.contains("a  100% -> 0%"), "{text}");
        assert!(text.contains("pass rate -100 points"), "{text}");
        assert!(text.contains("+0.50 USD"), "{text}");
    }
}
