//! Showing figures to a person (a text table) or a program (JSON).

use nk_core::{Fault, Outcome};
use serde::Serialize;

use crate::math::Spread;
use crate::summary::{Group, OpenFigures, Summary, Window};

/// Any of this crate's results as pretty-printed JSON.
pub fn to_json<T: Serialize>(value: &T) -> Outcome<String> {
    serde_json::to_string_pretty(value).map_err(|e| Fault::internal(format!("cannot write JSON: {e}")))
}

/// A duration in words a person reads: `850ms`, `42s`, `4m 2s`, `3h 5m`.
pub(crate) fn fmt_duration(ms: u64) -> String {
    let secs = ms / 1_000;
    match ms {
        0..=999 => format!("{ms}ms"),
        _ if secs < 60 => format!("{secs}s"),
        _ if secs < 3_600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3_600, secs % 3_600 / 60),
    }
}

/// Dollars with cents, or four decimals under one cent so tiny costs are not shown as zero.
pub(crate) fn fmt_usd(usd: f64) -> String {
    if usd != 0.0 && usd.abs() < 0.01 { format!("${usd:.4}") } else { format!("${usd:.2}") }
}

fn percent(share: Option<f64>) -> String {
    share.map_or_else(|| "-".to_string(), |s| format!("{:.1}%", s * 100.0))
}

fn number(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_string(), |v| if v.fract() == 0.0 { format!("{v:.0}") } else { format!("{v:.1}") })
}

fn money(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_string(), fmt_usd)
}

fn time(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_string(), |v| fmt_duration(v as u64))
}

fn window_words(window: Window) -> String {
    match window {
        Window::All => "all runs".to_string(),
        Window::LastDays(n) => format!("last {n} day{}", if n == 1 { "" } else { "s" }),
        Window::LastRuns(n) => format!("last {n} run{}", if n == 1 { "" } else { "s" }),
    }
}

/// Lays out rows in columns: the first column left-aligned, the rest right-aligned, two
/// spaces between, every line indented by two.
fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let columns = header.len();
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate().take(columns) {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut out = String::from("  ");
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            let pad = widths[i].saturating_sub(cell.chars().count());
            if i == 0 {
                out.push_str(cell);
                out.push_str(&" ".repeat(pad));
            } else {
                out.push_str(&" ".repeat(pad));
                out.push_str(cell);
            }
        }
        out.trim_end().to_string() + "\n"
    };
    let mut text = line(header.to_vec());
    for row in rows {
        text.push_str(&line(row.iter().map(String::as_str).collect()));
    }
    text
}

fn spread_row(name: &str, spread: &Spread, show: fn(Option<f64>) -> String, with_total: bool) -> Vec<String> {
    vec![
        name.to_string(),
        spread.n.to_string(),
        show(spread.p50),
        show(spread.p90),
        show(spread.mean),
        if with_total { show(spread.total) } else { "-".to_string() },
    ]
}

fn group_table(title: &str, groups: &[Group]) -> String {
    if groups.is_empty() {
        return String::new();
    }
    let rows: Vec<Vec<String>> = groups
        .iter()
        .map(|g| {
            let unknown = if g.unknown_cost_attempts > 0 { format!(" (+{} unknown)", g.unknown_cost_attempts) } else { String::new() };
            vec![
                g.key.clone(),
                g.runs.to_string(),
                percent(g.share_accepted),
                g.attempts.to_string(),
                format!("{}{unknown}", fmt_usd(g.cost_usd)),
                money(g.cost_per_run.p50),
                money(g.cost_per_run.p90),
                time(g.duration_ms.p50),
                percent(g.first_time_share),
            ]
        })
        .collect();
    let header = [title, "runs", "accepted", "attempts", "cost", "cost/run p50", "p90", "time p50", "first time"];
    format!("\n{}", table(&header, &rows))
}

/// The lines about runs accepted with open findings and their follow-ups. Nothing at all (not even a newline) when the window
/// has no accepted run with open findings, so a summary of such a window is what it was.
fn open_lines(open: &OpenFigures) -> String {
    if open.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "Accepted with open findings: {} of {} accepted runs ({})\n",
        open.accepted_with_open,
        open.accepted,
        percent(open.share_of_accepted)
    );
    out.push_str(&format!("  open findings a run on average, over those runs: {}\n", number(open.mean_open)));
    if open.follow_ups > 0 {
        out.push_str(&format!(
            "Follow-up runs: {} (accepted with none open {}, accepted with open findings {}, failed {}, cancelled {}, running {})\n",
            open.follow_ups,
            open.follow_up_accepted_clean,
            open.follow_up_accepted_with_open,
            open.follow_up_failed,
            open.follow_up_cancelled,
            open.follow_up_running
        ));
    } else {
        out.push_str("Follow-up runs: 0\n");
    }
    if !open.chains.is_empty() {
        out.push_str("Follow-ups it took, for each first run, to reach an accepted run with none open:\n");
        for chain in &open.chains {
            let took = match chain.follow_ups {
                Some(1) => "1 follow-up".to_string(),
                Some(n) => format!("{n} follow-ups"),
                None => "not yet".to_string(),
            };
            out.push_str(&format!("  {}: {took}\n", chain.first));
        }
    }
    out
}

/// The summary as a table a person can read in a terminal. Every figure that is not known
/// is shown as `-`, never as zero.
pub fn render_summary(summary: &Summary) -> String {
    let s = summary;
    let o = &s.outcomes;
    let mut out = format!("Runs: {} ({})\n", s.runs, window_words(s.window));
    out.push_str(&format!(
        "  accepted {}, failed {}, cancelled {}, running {}, unreadable {}\n",
        o.accepted, o.failed, o.cancelled, o.running, o.unreadable
    ));
    out.push_str(&format!("  share accepted: {} (of {} accepted or failed)\n", percent(s.share_accepted), o.accepted + o.failed));
    out.push_str(&format!(
        "Work phases passed first time: {} of {} ({})\n",
        s.work_phases_first_time,
        s.work_phases,
        percent(s.first_time_share)
    ));
    let e = &s.evidence;
    out.push_str(&format!(
        "Accepted work phases proved by a failing check: {} of {} with a baseline ({}); {} had no baseline\n",
        e.proved,
        e.with_baseline,
        percent(e.proved_share),
        e.without_baseline
    ));
    out.push_str(&format!(
        "Reviews: {} started, {} found blockers, {} verdicts per review on average\n",
        s.reviews.phases,
        s.reviews.with_blockers,
        number(s.reviews.mean_rounds)
    ));
    out.push_str(&open_lines(&s.open));
    out.push('\n');
    out.push_str(&table(
        &["per run", "n", "median", "p90", "mean", "total"],
        &[
            spread_row("cost", &s.cost_usd, money, true),
            spread_row("duration", &s.duration_ms, time, false),
            spread_row("attempts", &s.attempts, number, true),
        ],
    ));
    out.push_str(&format!(
        "  cost unknown for {} runs ({}); the cost row covers the others\n",
        s.unknown_cost_runs,
        percent(s.unknown_cost_share)
    ));
    out.push_str(&format!(
        "  tokens: {} in, {} out, {} cache read, {} cache write\n",
        s.tokens.input, s.tokens.output, s.tokens.cache_read, s.tokens.cache_write
    ));
    out.push_str(&group_table("by repo", &s.by_repo));
    out.push_str(&group_table("by model", &s.by_model));
    out.push_str(&group_table("by tier", &s.by_tier));
    out.push_str(&group_table("by persona", &s.by_persona));
    if !s.failure_reasons.is_empty() {
        out.push_str("\nfailure reasons\n");
        let rows: Vec<Vec<String>> = s.failure_reasons.iter().map(|r| vec![r.reason.clone(), r.runs.to_string()]).collect();
        out.push_str(&table(&["reason", "runs"], &rows));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::scan;
    use crate::summary::summarise_at;
    use crate::testkit::*;

    #[test]
    fn durations_are_written_in_words() {
        assert_eq!(fmt_duration(850), "850ms");
        assert_eq!(fmt_duration(42_000), "42s");
        assert_eq!(fmt_duration(242_000), "4m 2s");
        assert_eq!(fmt_duration(3 * 3_600_000 + 5 * 60_000), "3h 5m");
        assert_eq!(fmt_duration(0), "0ms");
    }

    #[test]
    fn money_shows_cents_and_never_hides_a_tiny_cost() {
        assert_eq!(fmt_usd(1.5), "$1.50");
        assert_eq!(fmt_usd(0.0), "$0.00");
        assert_eq!(fmt_usd(0.0042), "$0.0042");
    }

    #[test]
    fn the_summary_table_shows_the_figures_a_person_looks_for() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, 1_000, Some("/r/app"), 60_000, Some(1.0), true);
        quick_run(dir.path(), 2, 2_000, Some("/r/app"), 120_000, Some(3.0), true);
        quick_run(dir.path(), 3, 3_000, Some("/r/app"), 30_000, None, false);
        let text = render_summary(&summarise_at(&scan(dir.path()).unwrap(), Window::LastRuns(10), 10_000));
        assert!(text.starts_with("Runs: 3 (last 10 runs)\n"), "{text}");
        assert!(text.contains("accepted 2, failed 1, cancelled 0, running 0, unreadable 0"), "{text}");
        assert!(text.contains("share accepted: 66.7% (of 3 accepted or failed)"), "{text}");
        assert!(text.contains("Work phases passed first time: 2 of 3 (66.7%)"), "{text}");
        assert!(text.contains("cost unknown for 1 runs (33.3%)"), "{text}");
        assert!(text.contains("by repo") && text.contains("/r/app"), "{text}");
        assert!(text.contains("failure reasons") && text.contains("check_failed"), "{text}");
        let cost_row = text.lines().find(|l| l.trim_start().starts_with("cost ")).unwrap_or_default();
        assert!(cost_row.contains("$2.00") && cost_row.contains("$4.00"), "median 2.00 and total 4.00: {cost_row}");
        let duration_row = text.lines().find(|l| l.trim_start().starts_with("duration")).unwrap_or_default();
        assert!(duration_row.contains("1m 0s"), "{duration_row}");
    }

    #[test]
    fn table_columns_line_up() {
        let t = table(&["name", "n"], &[vec!["alpha".into(), "1".into()], vec!["b".into(), "100".into()]]);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines, vec!["  name     n", "  alpha    1", "  b      100"]);
    }

    #[test]
    fn an_empty_summary_prints_dashes_not_zeros() {
        let text = render_summary(&summarise_at(&[], Window::All, 0));
        assert!(text.starts_with("Runs: 0 (all runs)\n"), "{text}");
        assert!(text.contains("share accepted: - (of 0 accepted or failed)"), "{text}");
        assert!(text.contains("proved by a failing check: 0 of 0 with a baseline (-); 0 had no baseline"), "{text}");
        assert!(text.contains("Reviews: 0 started, 0 found blockers, - verdicts per review on average"), "{text}");
        assert!(!text.contains("by repo"));
        assert!(!text.contains("failure reasons"));
    }

    #[test]
    fn everything_is_available_as_json_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, 1_000, Some("/r/app"), 60_000, Some(1.0), true);
        let facts = scan(dir.path()).unwrap();
        let summary = summarise_at(&facts, Window::All, 10_000);
        let json = to_json(&summary).unwrap();
        let back: Summary = serde_json::from_str(&json).unwrap();
        assert_eq!(back, summary);
        let facts_back: Vec<crate::facts::RunFacts> = serde_json::from_str(&to_json(&facts).unwrap()).unwrap();
        assert_eq!(facts_back, facts);
        assert!(json.contains("\"window\": \"all\""), "{json}");
        assert!(json.contains("\"evidence\""), "{json}");
    }
}
