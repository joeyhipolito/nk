//! `nk stats`: the figures `nk-stats` gives about the runs folder. Nothing is computed here:
//! this module only chooses the view, applies the window, and lays trend and oddities out as
//! text (`nk-stats` draws only the summary).

use crate::fmt;
use crate::places::Places;
use nk_core::now_ms;
use nk_stats::{Bucket, Oddity, OddityKind, RunFacts, RunStatus, TrendBucket, Window, in_window, oddities, render_summary, scan, summarise, to_json, trend};
use std::path::Path;

/// What `nk stats` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatsView {
    /// The summary of the runs in the window (the default).
    Summary,
    /// Runs, share accepted and cost by day or week.
    Trend(Bucket),
    /// A short list of runs and phases that look wrong.
    Oddities,
}

/// The flags of `nk stats`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatsArgs {
    pub view: StatsView,
    /// Which runs are looked at (`--window`); every run when not given.
    pub window: Window,
    pub json: bool,
}

/// The single line printed when the runs folder holds no runs.
pub(crate) fn no_runs_line(runs_dir: &Path) -> String {
    format!("no runs in {} yet", runs_dir.display())
}

/// A plain-text table: the header and rows are padded to the widest cell of each column;
/// the first column is left-aligned and the others right-aligned. Trailing spaces are cut.
pub(crate) fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                *w = (*w).max(cell.chars().count());
            }
        }
    }
    let line = |cells: Vec<&str>| -> String {
        let parts: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let width = widths.get(i).copied().unwrap_or(0);
                if i == 0 { format!("{cell:<width$}") } else { format!("{cell:>width$}") }
            })
            .collect();
        parts.join("  ").trim_end().to_string()
    };
    let mut out = vec![line(header.to_vec())];
    out.extend(rows.iter().map(|row| line(row.iter().map(String::as_str).collect())));
    out.join("\n")
}

/// The trend as a table, oldest bucket first. A bucket with no run shows dashes, so a quiet
/// day is visibly quiet. Cost counts the runs whose cost is known; the others are counted
/// in the last column instead of being guessed.
pub(crate) fn trend_text(buckets: &[TrendBucket], by: Bucket) -> String {
    if buckets.is_empty() {
        return "no runs with a start time to chart".to_string();
    }
    let first = match by {
        Bucket::Day => "day",
        Bucket::Week => "week of",
    };
    let rows: Vec<Vec<String>> = buckets
        .iter()
        .map(|b| {
            let share = match (b.runs, b.share_accepted) {
                (0, _) | (_, None) => "-".to_string(),
                (_, Some(share)) => format!("{:.0}%", share * 100.0),
            };
            let cost = if b.runs == 0 { "-".to_string() } else { format!("${:.4}", b.cost_usd) };
            let unknown = if b.unknown_cost_runs == 0 { String::new() } else { format!("{} cost unknown", b.unknown_cost_runs) };
            vec![
                b.label.clone(),
                b.runs.to_string(),
                b.accepted.to_string(),
                b.failed.to_string(),
                b.cancelled.to_string(),
                b.running.to_string(),
                share,
                cost,
                unknown,
            ]
        })
        .collect();
    table(&[first, "runs", "accepted", "failed", "cancelled", "running", "share", "cost", "note"], &rows)
}

/// What kind of oddity a line is about, in words.
fn oddity_label(kind: OddityKind) -> &'static str {
    match kind {
        OddityKind::CostOutlier => "cost",
        OddityKind::DurationOutlier => "duration",
        OddityKind::NeededTopTier => "top tier",
        OddityKind::AcceptanceDrop => "acceptance",
        OddityKind::StuckRunning => "stuck",
        OddityKind::AcceptedWithoutProof => "no proof",
    }
}

/// One line per oddity: the kind, the run and phase it is about, and why it was picked.
/// An empty list says so, with the number of runs that were looked at.
pub(crate) fn oddities_text(found: &[Oddity], runs_looked_at: usize) -> String {
    if found.is_empty() {
        return format!("nothing looks wrong across {}", fmt::count(runs_looked_at, "run"));
    }
    let verdict = if found.len() == 1 { "1 thing looks wrong".to_string() } else { format!("{} things look wrong", found.len()) };
    let mut lines = vec![format!("{verdict} across {}:", fmt::count(runs_looked_at, "run"))];
    for odd in found {
        let about = match (&odd.run, &odd.phase) {
            (Some(run), Some(phase)) => format!(" {run} / {phase}"),
            (Some(run), None) => format!(" {run}"),
            (None, Some(phase)) => format!(" {phase}"),
            (None, None) => String::new(),
        };
        lines.push(format!("  [{}]{about}: {}", oddity_label(odd.kind), odd.why));
    }
    lines.join("\n")
}

/// The line that says how many runs could not be read, or `None` when all could.
pub(crate) fn unreadable_note(facts: &[RunFacts]) -> Option<String> {
    let n = facts.iter().filter(|f| f.status == RunStatus::Unreadable).count();
    (n > 0).then(|| format!("{} could not be read and {} counted only as unreadable", fmt::count(n, "run"), if n == 1 { "is" } else { "are" }))
}

/// What the runs are known to have cost when some attempts reported no cost: the sum of the ones
/// that did, how many did not, and in how many runs. `None` when every attempt reported one, so
/// the figures above already say it all, or when none did. Unreadable runs have no attempts to count.
pub(crate) fn cost_floor_note(facts: &[RunFacts]) -> Option<String> {
    let (mut known, mut priced, mut unknown, mut affected, mut runs) = (0.0f64, 0u32, 0u32, 0usize, 0usize);
    for run in facts.iter().filter(|f| f.status != RunStatus::Unreadable) {
        runs += 1;
        let before = unknown;
        for attempt in run.phases.iter().flat_map(|p| &p.attempt_list) {
            match attempt.cost_usd {
                Some(cost) => {
                    known += cost;
                    priced += 1;
                }
                None => unknown += 1,
            }
        }
        affected += usize::from(unknown > before);
    }
    // With no attempt priced there is no floor to give; the figures above already say "unknown".
    (unknown > 0 && priced > 0).then(|| {
        let floor = nk_engine::describe_floor(&format!("${known:.4}"), unknown);
        format!("cost over {}: {floor}; {} affected", fmt::count(runs, "run"), fmt::count(affected, "run"))
    })
}

/// Runs `nk stats`: scans the runs folder, picks the view, prints it. Exit 0 whenever the
/// folder could be listed (no runs, or unreadable runs, are not failures), 1 when it could
/// not be listed or the figures could not be written as JSON.
pub(crate) fn run_stats(args: &StatsArgs, places: &Places) -> i32 {
    let facts = match scan(&places.runs_dir) {
        Ok(facts) => facts,
        Err(fault) => {
            eprintln!("nk: {fault}");
            return 1;
        }
    };
    if facts.is_empty() && !args.json {
        println!("{}", no_runs_line(&places.runs_dir));
        return 0;
    }
    let now = now_ms();
    let windowed: Vec<RunFacts> = in_window(&facts, args.window, now).into_iter().cloned().collect();
    let printed = match (args.view, args.json) {
        (StatsView::Summary, true) => to_json(&summarise(&facts, args.window)),
        (StatsView::Summary, false) => Ok(render_summary(&summarise(&facts, args.window))),
        (StatsView::Trend(by), true) => to_json(&trend(&windowed, by)),
        (StatsView::Trend(by), false) => Ok(trend_text(&trend(&windowed, by), by)),
        (StatsView::Oddities, true) => to_json(&oddities(&windowed)),
        (StatsView::Oddities, false) => Ok(oddities_text(&oddities(&windowed), windowed.len())),
    };
    match printed {
        Ok(text) => {
            println!("{}", text.trim_end());
            if !args.json
                && let Some(note) = unreadable_note(&windowed)
            {
                println!("{note}");
            }
            // The summary and the trend show only the costs that are known; say what is left out.
            if !args.json
                && args.view != StatsView::Oddities
                && let Some(note) = cost_floor_note(&windowed)
            {
                println!("{note}");
            }
            0
        }
        Err(fault) => {
            eprintln!("nk: {fault}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_stats::{AttemptFacts, PhaseFacts};

    fn bucket(label: &str, runs: u64, accepted: u64, failed: u64, cost: f64, unknown: u64) -> TrendBucket {
        let decided = accepted + failed;
        TrendBucket {
            label: label.to_string(),
            start_ms: 0,
            runs,
            accepted,
            failed,
            cancelled: 0,
            running: 0,
            share_accepted: (decided > 0).then(|| accepted as f64 / decided as f64),
            cost_usd: cost,
            unknown_cost_runs: unknown,
        }
    }

    fn facts_stub() -> RunFacts {
        RunFacts {
            run: "run_x".to_string(),
            dir: "/runs/run_x".into(),
            title: None,
            repo: None,
            status: RunStatus::Accepted,
            unreadable: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_event_ms: None,
            duration_ms: None,
            failure: None,
            failed_phase: None,
            cost_usd: None,
            attempts: 0,
            tokens: Default::default(),
            human_wait_ms: 0,
            stopped_on_repeat: false,
            over_budget: false,
            open_in_work: 0,
            open_elsewhere: 0,
            base: None,
            phases: vec![],
        }
    }

    fn run_with_attempt_costs(costs: &[Option<f64>]) -> RunFacts {
        let attempts = costs
            .iter()
            .enumerate()
            .map(|(i, cost)| AttemptFacts {
                number: i as u32 + 1,
                runtime: None,
                model: None,
                tier: None,
                duration_ms: None,
                cost_usd: *cost,
                ok: true,
            })
            .collect();
        let phase = PhaseFacts {
            id: "build".into(),
            kind: None,
            persona: None,
            status: nk_log::PhaseStatus::Passed,
            attempts: costs.len() as u32,
            tiers: vec![],
            models: vec![],
            checks_failed: 0,
            review_rounds: 0,
            found_blockers: false,
            passed_first_attempt: false,
            attempt_list: attempts,
            evidence: Default::default(),
        };
        RunFacts { phases: vec![phase], ..facts_stub() }
    }

    #[test]
    fn a_floor_note_says_at_least_and_how_many_attempts_and_runs_were_left_out() {
        let facts = [run_with_attempt_costs(&[Some(0.5), None]), run_with_attempt_costs(&[Some(1.0)]), run_with_attempt_costs(&[None, None, Some(0.25)])];
        assert_eq!(
            cost_floor_note(&facts).as_deref(),
            Some("cost over 3 runs: at least $1.7500 (3 attempts with no cost reported); 2 runs affected")
        );
    }

    #[test]
    fn no_floor_note_when_every_attempt_reported_a_cost_and_unreadable_runs_are_not_counted() {
        let mut bad = run_with_attempt_costs(&[None]);
        bad.status = RunStatus::Unreadable;
        assert_eq!(cost_floor_note(&[run_with_attempt_costs(&[Some(0.5)]), bad]), None);
        assert_eq!(cost_floor_note(&[]), None);
        assert_eq!(cost_floor_note(&[run_with_attempt_costs(&[None, None])]), None, "nothing was priced: no floor");
    }

    fn odd(kind: OddityKind, run: Option<&str>, phase: Option<&str>, why: &str) -> Oddity {
        Oddity { kind, run: run.map(str::to_string), phase: phase.map(str::to_string), why: why.to_string() }
    }

    #[test]
    fn the_no_runs_line_names_the_folder() {
        assert_eq!(no_runs_line(Path::new("/x/runs")), "no runs in /x/runs yet");
    }

    #[test]
    fn a_trend_table_lines_up_and_shows_quiet_days_as_dashes() {
        let text = trend_text(&[bucket("2026-11-09", 3, 2, 1, 0.5, 0), bucket("2026-11-10", 0, 0, 0, 0.0, 0), bucket("2026-11-11", 10, 10, 0, 12.0, 2)], Bucket::Day);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with("day         runs  accepted"), "{}", lines[0]);
        assert!(lines[1].starts_with("2026-11-09     3         2"), "{}", lines[1]);
        assert!(lines[1].contains("67%") && lines[1].contains("$0.5000"), "{}", lines[1]);
        assert!(lines[2].contains(" -") && !lines[2].contains('%') && !lines[2].contains('$'), "a quiet day: {}", lines[2]);
        assert!(lines[3].contains("100%") && lines[3].ends_with("2 cost unknown"), "{}", lines[3]);
    }

    #[test]
    fn a_weekly_trend_says_week_of() {
        let text = trend_text(&[bucket("2026-11-09", 1, 1, 0, 0.1, 0)], Bucket::Week);
        assert!(text.starts_with("week of"), "{text}");
    }

    #[test]
    fn an_empty_trend_says_so() {
        assert_eq!(trend_text(&[], Bucket::Day), "no runs with a start time to chart");
    }

    #[test]
    fn oddities_are_one_line_each_with_the_run_phase_and_reason() {
        let text = oddities_text(
            &[
                odd(OddityKind::CostOutlier, Some("run_a"), None, "cost $9.00 is far above the usual $1.00 for this repo"),
                odd(OddityKind::NeededTopTier, Some("run_b"), Some("build"), "needed apex"),
                odd(OddityKind::AcceptanceDrop, None, None, "share accepted fell"),
                odd(OddityKind::AcceptedWithoutProof, Some("run_c"), Some("build"), "its checks had already passed"),
            ],
            41,
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "4 things look wrong across 41 runs:");
        assert_eq!(lines[1], "  [cost] run_a: cost $9.00 is far above the usual $1.00 for this repo");
        assert_eq!(lines[2], "  [top tier] run_b / build: needed apex");
        assert_eq!(lines[3], "  [acceptance]: share accepted fell");
        assert_eq!(lines[4], "  [no proof] run_c / build: its checks had already passed");
    }

    #[test]
    fn one_oddity_is_worded_in_the_singular() {
        let text = oddities_text(&[odd(OddityKind::StuckRunning, Some("run_a"), None, "silent")], 5);
        assert_eq!(text.lines().next(), Some("1 thing looks wrong across 5 runs:"));
    }

    #[test]
    fn no_oddities_says_how_many_runs_were_looked_at() {
        assert_eq!(oddities_text(&[], 1), "nothing looks wrong across 1 run");
        assert_eq!(oddities_text(&[], 12), "nothing looks wrong across 12 runs");
    }

    #[test]
    fn the_unreadable_note_counts_only_unreadable_runs() {
        let mut bad = facts_stub();
        assert_eq!(unreadable_note(std::slice::from_ref(&bad)), None);
        bad.status = RunStatus::Unreadable;
        assert_eq!(unreadable_note(std::slice::from_ref(&bad)).as_deref(), Some("1 run could not be read and is counted only as unreadable"));
        assert_eq!(unreadable_note(&[bad.clone(), bad]).as_deref(), Some("2 runs could not be read and are counted only as unreadable"));
    }
}
