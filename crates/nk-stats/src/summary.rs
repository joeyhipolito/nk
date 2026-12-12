//! The summary: figures over a window of runs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;

use nk_core::{Fault, PhaseKind, Tier, now_ms};
use nk_log::TokenTotals;
use serde::{Deserialize, Serialize};

use crate::evidence::{EvidenceFigures, figures as evidence_figures};
use crate::facts::{AttemptFacts, PhaseFacts, RunFacts, RunStatus};
use crate::math::{Spread, share};

const DAY_MS: u64 = 86_400_000;

/// Which runs a summary covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    /// Every run, including ones whose log could not be read.
    All,
    /// Runs that started in the last N days. A run with no start time is left out.
    LastDays(u32),
    /// The N runs that started most recently. A run with no start time is left out.
    LastRuns(u32),
}

impl FromStr for Window {
    type Err = Fault;

    /// Reads `all`, `last 7 days` or `last 20 runs` (also `last 1 day` and `last 1 run`).
    fn from_str(text: &str) -> Result<Self, Fault> {
        let lower = text.trim().to_ascii_lowercase();
        if lower == "all" {
            return Ok(Window::All);
        }
        let words: Vec<&str> = lower.split_whitespace().collect();
        if let ["last", n, unit] = words.as_slice()
            && let Ok(n) = n.parse::<u32>()
        {
            match *unit {
                "day" | "days" => return Ok(Window::LastDays(n)),
                "run" | "runs" => return Ok(Window::LastRuns(n)),
                _ => {}
            }
        }
        Err(Fault::invalid(format!("window {text:?} is not understood; use \"all\", \"last N days\" or \"last N runs\"")))
    }
}

/// Runs counted by how they ended.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcomes {
    pub accepted: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub running: u64,
    pub unreadable: u64,
}

/// What reviews found.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReviewFigures {
    /// Review phases that started.
    pub phases: u64,
    /// Review phases where some verdict listed a blocker.
    pub with_blockers: u64,
    /// Verdicts given per review phase.
    pub mean_rounds: Option<f64>,
}

/// Runs that ended accepted with findings a review left open, and the follow-up runs that took them up. Everything here is
/// read from the logs. It is empty (and left out of the JSON and the table) for a window with no accepted run that has open findings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OpenFigures {
    /// Runs in the window that ended accepted with at least one open finding.
    pub accepted_with_open: u64,
    /// The accepted runs of the window.
    pub accepted: u64,
    /// Those runs over the accepted runs of the window.
    pub share_of_accepted: Option<f64>,
    /// Open findings a run on average, over the runs that have any (the runs counted in `accepted_with_open`).
    pub mean_open: Option<f64>,
    /// Runs in the window that are a follow-up: their mission starts from `nk/<id>` of a run whose log was read.
    pub follow_ups: u64,
    /// How the follow-up runs ended.
    pub follow_up_accepted_clean: u64,
    pub follow_up_accepted_with_open: u64,
    pub follow_up_failed: u64,
    pub follow_up_cancelled: u64,
    pub follow_up_running: u64,
    /// For each first run of a chain in the window, how many follow-ups it took.
    pub chains: Vec<Chain>,
}

impl OpenFigures {
    /// Nothing to say: no run of the window ended accepted with open findings.
    pub fn is_empty(&self) -> bool {
        self.accepted_with_open == 0
    }
}

/// A first run of a chain of follow-ups: a run that is not itself a follow-up and has open findings, or has a follow-up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chain {
    /// The first run.
    pub first: String,
    /// How many follow-ups it took to reach an accepted run with none open (the fewest, when the first run has several follow-ups
    /// that branch), or `None` when no follow-up has yet.
    pub follow_ups: Option<u32>,
}

/// How often a kind of failure ended a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasonCount {
    pub reason: String,
    pub runs: u64,
}

/// The same figures for one repo, model, tier or persona.
///
/// For a repo these are its runs. For a model, tier or persona a run counts under every one
/// it used: `runs`, `share_accepted`, `cost_per_run` and `duration_ms` are over the whole
/// of those runs, while `attempts`, `cost_usd`, `work_phases` and `first_time_share` are
/// only the part of the work that used it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub key: String,
    pub runs: u64,
    /// Accepted runs over accepted plus failed ones.
    pub share_accepted: Option<f64>,
    pub attempts: u64,
    /// Cost of the attempts whose cost is known.
    pub cost_usd: f64,
    /// Attempts whose cost is not known and so are not in `cost_usd`.
    pub unknown_cost_attempts: u64,
    pub cost_per_run: Spread,
    pub duration_ms: Spread,
    pub work_phases: u64,
    /// Work phases that passed on their first attempt, over `work_phases`.
    pub first_time_share: Option<f64>,
}

/// Figures about a window of runs.
///
/// A run's cost is known only when every attempt reported one. Totals and percentiles use the
/// runs with a known cost; `unknown_cost_runs` counts the rest, so nothing is guessed as zero.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub window: Window,
    /// Runs in the window, unreadable ones included.
    pub runs: u64,
    pub outcomes: Outcomes,
    /// Accepted over accepted plus failed. Cancelled and still-running runs are left out.
    pub share_accepted: Option<f64>,
    /// Work phases that started.
    pub work_phases: u64,
    /// Of those, the ones that passed on their first attempt.
    pub work_phases_first_time: u64,
    pub first_time_share: Option<f64>,
    /// How many accepted work phases were proved by a check that failed before the work and
    /// passed after it. Only phases with a baseline count toward the share; the others are
    /// counted apart.
    #[serde(default)]
    pub evidence: EvidenceFigures,
    pub reviews: ReviewFigures,
    /// Accepted runs with open findings and their follow-ups. Absent (the default) when the window has none.
    #[serde(default, skip_serializing_if = "OpenFigures::is_empty")]
    pub open: OpenFigures,
    /// Per run, over runs whose cost is known.
    pub cost_usd: Spread,
    pub unknown_cost_runs: u64,
    /// Unknown-cost runs over readable runs.
    pub unknown_cost_share: Option<f64>,
    /// Per run, over finished runs.
    pub duration_ms: Spread,
    /// Per run, over readable runs.
    pub attempts: Spread,
    pub tokens: TokenTotals,
    pub by_repo: Vec<Group>,
    pub by_model: Vec<Group>,
    pub by_tier: Vec<Group>,
    pub by_persona: Vec<Group>,
    /// The kinds of failure that ended failed runs, commonest first.
    pub failure_reasons: Vec<ReasonCount>,
}

/// The runs in `window`, as of `now_ms`.
pub fn in_window(facts: &[RunFacts], window: Window, now_ms: u64) -> Vec<&RunFacts> {
    match window {
        Window::All => facts.iter().collect(),
        Window::LastDays(days) => {
            let since = now_ms.saturating_sub(u64::from(days) * DAY_MS);
            facts.iter().filter(|f| f.started_at_ms.is_some_and(|s| s >= since)).collect()
        }
        Window::LastRuns(count) => {
            let mut started: Vec<&RunFacts> = facts.iter().filter(|f| f.started_at_ms.is_some()).collect();
            started.sort_by_key(|f| std::cmp::Reverse((f.started_at_ms, &f.run)));
            started.truncate(count as usize);
            started.reverse();
            started
        }
    }
}

/// Summarises `facts` over `window`. "Last N days" is counted back from the present.
pub fn summarise(facts: &[RunFacts], window: Window) -> Summary {
    summarise_at(facts, window, now_ms())
}

/// Like [`summarise`], with the present given, so the answer does not depend on the clock.
pub fn summarise_at(facts: &[RunFacts], window: Window, now_ms: u64) -> Summary {
    let runs = in_window(facts, window, now_ms);
    let readable: Vec<&RunFacts> = runs.iter().copied().filter(|r| r.status != RunStatus::Unreadable).collect();
    let mut outcomes = Outcomes::default();
    for r in &runs {
        match r.status {
            RunStatus::Accepted => outcomes.accepted += 1,
            RunStatus::Failed => outcomes.failed += 1,
            RunStatus::Cancelled => outcomes.cancelled += 1,
            RunStatus::Running => outcomes.running += 1,
            RunStatus::Unreadable => outcomes.unreadable += 1,
        }
    }
    let phases = || readable.iter().flat_map(|r| &r.phases);
    let work: Vec<&PhaseFacts> = phases().filter(|p| p.kind == Some(PhaseKind::Work)).collect();
    let work_first_time = work.iter().filter(|p| p.passed_first_attempt).count() as u64;
    let reviews: Vec<&PhaseFacts> = phases().filter(|p| p.kind == Some(PhaseKind::Review)).collect();
    let rounds: u64 = reviews.iter().map(|p| u64::from(p.review_rounds)).sum();
    let known_costs: Vec<f64> = readable.iter().filter_map(|r| r.cost_usd).collect();
    let unknown_cost_runs = (readable.len() - known_costs.len()) as u64;
    let durations: Vec<f64> = readable.iter().filter_map(|r| r.duration_ms).map(|d| d as f64).collect();
    let attempts: Vec<f64> = readable.iter().map(|r| f64::from(r.attempts)).collect();
    let mut tokens = TokenTotals::default();
    for r in &readable {
        tokens.input += r.tokens.input;
        tokens.output += r.tokens.output;
        tokens.cache_read += r.tokens.cache_read;
        tokens.cache_write += r.tokens.cache_write;
    }
    Summary {
        window,
        runs: runs.len() as u64,
        share_accepted: share(outcomes.accepted, outcomes.accepted + outcomes.failed),
        outcomes,
        work_phases: work.len() as u64,
        work_phases_first_time: work_first_time,
        first_time_share: share(work_first_time, work.len() as u64),
        evidence: evidence_figures(&readable),
        reviews: ReviewFigures {
            phases: reviews.len() as u64,
            with_blockers: reviews.iter().filter(|p| p.found_blockers).count() as u64,
            mean_rounds: (!reviews.is_empty()).then(|| rounds as f64 / reviews.len() as f64),
        },
        open: open_figures(facts, &runs),
        cost_usd: Spread::of(&known_costs),
        unknown_cost_runs,
        unknown_cost_share: share(unknown_cost_runs, readable.len() as u64),
        duration_ms: Spread::of(&durations),
        attempts: Spread::of(&attempts),
        tokens,
        by_repo: by_repo(&readable),
        by_model: by_attempt(&readable, |_, a| a.model.clone().unwrap_or_else(|| "(unknown)".to_string())),
        by_tier: by_attempt(&readable, |_, a| a.tier.map_or_else(|| "(unknown)".to_string(), |t| tier_name(t).to_string())),
        by_persona: by_attempt(&readable, |p, _| p.persona.clone().unwrap_or_else(|| "(none)".to_string())),
        failure_reasons: failure_reasons(&readable),
    }
}

/// The figures for runs with open findings. A chain is read over every run whose log was read (`facts`), so that a window which cuts a chain in two still
/// finds the follow-ups of a first run; what is counted and listed is the runs of the window.
fn open_figures(facts: &[RunFacts], window: &[&RunFacts]) -> OpenFigures {
    let with_open: Vec<&&RunFacts> = window.iter().filter(|r| r.status == RunStatus::Accepted && r.open_findings() > 0).collect();
    if with_open.is_empty() {
        return OpenFigures::default();
    }
    let accepted = window.iter().filter(|r| r.status == RunStatus::Accepted).count() as u64;
    let known: HashSet<&str> = facts.iter().map(|r| r.run.as_str()).collect();
    // A run is a follow-up when it starts from the branch of a run whose log is among those read.
    fn parent_of<'a>(r: &'a RunFacts, known: &HashSet<&str>) -> Option<&'a str> {
        r.follow_up_of().filter(|id| known.contains(id))
    }
    let mut children: HashMap<&str, Vec<&RunFacts>> = HashMap::new();
    for r in facts {
        if let Some(parent) = parent_of(r, &known) {
            children.entry(parent).or_default().push(r);
        }
    }
    let mut figures = OpenFigures {
        accepted_with_open: with_open.len() as u64,
        accepted,
        share_of_accepted: share(with_open.len() as u64, accepted),
        mean_open: Some(with_open.iter().map(|r| f64::from(r.open_findings())).sum::<f64>() / with_open.len() as f64),
        ..OpenFigures::default()
    };
    for r in window.iter().filter(|r| parent_of(r, &known).is_some()) {
        figures.follow_ups += 1;
        match r.status {
            RunStatus::Accepted if r.open_findings() == 0 => figures.follow_up_accepted_clean += 1,
            RunStatus::Accepted => figures.follow_up_accepted_with_open += 1,
            RunStatus::Failed => figures.follow_up_failed += 1,
            RunStatus::Cancelled => figures.follow_up_cancelled += 1,
            RunStatus::Running | RunStatus::Unreadable => figures.follow_up_running += 1,
        }
    }
    for r in window {
        let has_follow_up = children.contains_key(r.run.as_str());
        if parent_of(r, &known).is_none() && (r.open_findings() > 0 || has_follow_up) {
            figures.chains.push(Chain { first: r.run.clone(), follow_ups: follow_ups_to_clean(r, &children) });
        }
    }
    figures
}

/// How many follow-ups it takes, from `first`, to reach an accepted run with none open: the depth of the nearest such run below it.
fn follow_ups_to_clean(first: &RunFacts, children: &HashMap<&str, Vec<&RunFacts>>) -> Option<u32> {
    let mut seen: HashSet<&str> = HashSet::from([first.run.as_str()]);
    let mut level: Vec<&RunFacts> = vec![first];
    let mut depth = 0u32;
    while !level.is_empty() {
        depth += 1;
        let mut next = Vec::new();
        for r in level {
            for child in children.get(r.run.as_str()).into_iter().flatten() {
                if !seen.insert(child.run.as_str()) {
                    continue;
                }
                if child.status == RunStatus::Accepted && child.open_findings() == 0 {
                    return Some(depth);
                }
                next.push(*child);
            }
        }
        level = next;
    }
    None
}

fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Quick => "quick",
        Tier::Work => "work",
        Tier::Think => "think",
        Tier::Apex => "apex",
    }
}

fn failure_reasons(runs: &[&RunFacts]) -> Vec<ReasonCount> {
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    for reason in runs.iter().filter_map(|r| r.failure.as_deref()) {
        *counts.entry(reason).or_default() += 1;
    }
    let mut out: Vec<ReasonCount> = counts.into_iter().map(|(reason, runs)| ReasonCount { reason: reason.to_string(), runs }).collect();
    out.sort_by(|a, b| b.runs.cmp(&a.runs).then_with(|| a.reason.cmp(&b.reason)));
    out
}

// ---------------------------------------------------------------------- groups

/// What is collected for one key while walking the runs.
#[derive(Default)]
struct Acc {
    /// Indexes into the run list, in order, each once.
    runs: Vec<usize>,
    attempts: u64,
    cost: f64,
    unknown_cost_attempts: u64,
    work_phases: u64,
    first_time: u64,
}

impl Acc {
    fn touch(&mut self, run: usize) {
        if self.runs.last() != Some(&run) {
            self.runs.push(run);
        }
    }

    fn add_attempt(&mut self, attempt: &AttemptFacts) {
        self.attempts += 1;
        match attempt.cost_usd {
            Some(c) => self.cost += c,
            None => self.unknown_cost_attempts += 1,
        }
    }

    fn add_phase(&mut self, phase: &PhaseFacts) {
        if phase.kind == Some(PhaseKind::Work) {
            self.work_phases += 1;
            self.first_time += u64::from(phase.passed_first_attempt);
        }
    }
}

fn by_repo(runs: &[&RunFacts]) -> Vec<Group> {
    let mut accs: BTreeMap<String, Acc> = BTreeMap::new();
    for (i, run) in runs.iter().enumerate() {
        let key = run.repo.as_ref().map_or_else(|| "(no repo)".to_string(), |p| p.display().to_string());
        let acc = accs.entry(key).or_default();
        acc.touch(i);
        for phase in &run.phases {
            acc.add_phase(phase);
            phase.attempt_list.iter().for_each(|a| acc.add_attempt(a));
        }
    }
    finish_groups(accs, runs)
}

/// Groups by a key that each attempt gives, given its phase.
fn by_attempt(runs: &[&RunFacts], key: impl Fn(&PhaseFacts, &AttemptFacts) -> String) -> Vec<Group> {
    let mut accs: BTreeMap<String, Acc> = BTreeMap::new();
    for (i, run) in runs.iter().enumerate() {
        for phase in &run.phases {
            let mut seen: Vec<String> = Vec::new();
            for attempt in &phase.attempt_list {
                let k = key(phase, attempt);
                let acc = accs.entry(k.clone()).or_default();
                acc.touch(i);
                acc.add_attempt(attempt);
                if !seen.contains(&k) {
                    seen.push(k);
                }
            }
            // A phase counts once for each key it used, however many attempts used it.
            for k in seen {
                accs.entry(k).or_default().add_phase(phase);
            }
        }
    }
    finish_groups(accs, runs)
}

fn finish_groups(accs: BTreeMap<String, Acc>, runs: &[&RunFacts]) -> Vec<Group> {
    let mut groups: Vec<Group> = accs
        .into_iter()
        .map(|(key, acc)| {
            let members: Vec<&RunFacts> = acc.runs.iter().map(|&i| runs[i]).collect();
            let accepted = members.iter().filter(|r| r.status == RunStatus::Accepted).count() as u64;
            let failed = members.iter().filter(|r| r.status == RunStatus::Failed).count() as u64;
            let costs: Vec<f64> = members.iter().filter_map(|r| r.cost_usd).collect();
            let durations: Vec<f64> = members.iter().filter_map(|r| r.duration_ms).map(|d| d as f64).collect();
            Group {
                key,
                runs: members.len() as u64,
                share_accepted: share(accepted, accepted + failed),
                attempts: acc.attempts,
                cost_usd: acc.cost,
                unknown_cost_attempts: acc.unknown_cost_attempts,
                cost_per_run: Spread::of(&costs),
                duration_ms: Spread::of(&durations),
                work_phases: acc.work_phases,
                first_time_share: share(acc.first_time, acc.work_phases),
            }
        })
        .collect();
    groups.sort_by(|a, b| b.runs.cmp(&a.runs).then_with(|| a.key.cmp(&b.key)));
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::scan;
    use crate::testkit::*;

    /// Three runs on two repos: accepted first time, accepted after one retry, failed.
    fn mixed(dir: &std::path::Path) -> Vec<RunFacts> {
        let mut a = Script::new(1, 1_000_000);
        a.start("a", Some("/r/app"), &[("build", PhaseKind::Work, Some("engineer")), ("review", PhaseKind::Review, Some("reviewer"))]);
        a.work_ok("build", "sonnet", Tier::Work, Some(1.0), 60_000, 1_000, 200);
        a.review_pass("review", "opus", Tier::Think, Some(0.5), 30_000);
        a.finish(RunOutcome::Accepted);
        a.write(dir);

        let mut b = Script::new(2, 2_000_000);
        b.start("b", Some("/r/app"), &[("fix", PhaseKind::Work, Some("engineer")), ("review", PhaseKind::Review, Some("reviewer"))]);
        b.work_failed_check("fix", 1, "sonnet", Tier::Work, Some(0.5), "tests");
        b.work_ok_attempt("fix", 2, "opus", Tier::Think, Some(1.5), 20_000);
        b.pass_phase("fix");
        b.review_blocked("review", "opus", Tier::Think, Some(0.5), &["no test"]);
        b.work_ok_attempt("fix", 3, "opus", Tier::Think, Some(0.5), 5_000);
        b.pass_phase("fix");
        b.review_pass("review", "opus", Tier::Think, Some(0.5), 5_000);
        b.finish(RunOutcome::Accepted);
        b.write(dir);

        let mut c = Script::new(3, 3_000_000);
        c.start("c", Some("/r/other"), &[("x", PhaseKind::Work, None)]);
        c.work_failed_check("x", 1, "sonnet", Tier::Work, Some(0.25), "tests");
        let why = FailReason::CheckFailed { check: "tests".into() };
        c.fail_phase("x", why.clone());
        c.finish(RunOutcome::Failed { phase: Some("x".into()), why });
        c.write(dir);
        scan(dir).unwrap()
    }

    #[test]
    fn outcomes_and_the_share_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let s = summarise_at(&mixed(dir.path()), Window::All, 10_000_000);
        assert_eq!(s.runs, 3);
        assert_eq!(s.outcomes, Outcomes { accepted: 2, failed: 1, cancelled: 0, running: 0, unreadable: 0 });
        assert!((s.share_accepted.unwrap() - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn cancelled_and_running_runs_are_not_in_the_share() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, 1_000, None, 1_000, Some(0.1), true);
        let mut cancelled = Script::new(2, 2_000);
        cancelled.start("c", None, &[("a", PhaseKind::Work, None)]);
        cancelled.finish(RunOutcome::Cancelled);
        cancelled.write(dir.path());
        let mut running = Script::new(3, 3_000);
        running.start("r", None, &[("a", PhaseKind::Work, None)]);
        running.write(dir.path());

        let s = summarise_at(&scan(dir.path()).unwrap(), Window::All, 10_000);
        assert_eq!((s.outcomes.accepted, s.outcomes.cancelled, s.outcomes.running), (1, 1, 1));
        assert_eq!(s.share_accepted, Some(1.0));
    }

    #[test]
    fn work_phases_that_passed_first_time() {
        let dir = tempfile::tempdir().unwrap();
        let s = summarise_at(&mixed(dir.path()), Window::All, 10_000_000);
        // build passes first time; fix needed a retry; x failed. Reviews are not work phases.
        assert_eq!((s.work_phases, s.work_phases_first_time), (3, 1));
        assert!((s.first_time_share.unwrap() - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn reviews_with_blockers_and_the_mean_number_of_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let s = summarise_at(&mixed(dir.path()), Window::All, 10_000_000);
        assert_eq!((s.reviews.phases, s.reviews.with_blockers), (2, 1));
        assert_eq!(s.reviews.mean_rounds, Some(1.5));
    }

    #[test]
    fn cost_total_and_percentiles_use_only_known_costs() {
        let dir = tempfile::tempdir().unwrap();
        for (n, cost) in [(1, Some(1.0)), (2, Some(3.0)), (3, None)] {
            quick_run(dir.path(), n, u64::from(n) * 1_000, None, 1_000, cost, true);
        }
        let s = summarise_at(&scan(dir.path()).unwrap(), Window::All, 100_000);
        assert_eq!(s.cost_usd.n, 2);
        assert_eq!((s.cost_usd.total, s.cost_usd.p50), (Some(4.0), Some(2.0)));
        assert!((s.cost_usd.p90.unwrap() - 2.8).abs() < 1e-9);
        assert_eq!(s.unknown_cost_runs, 1);
        assert!((s.unknown_cost_share.unwrap() - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn duration_and_attempts_per_run() {
        let dir = tempfile::tempdir().unwrap();
        for (n, dur) in [(1, 10_000u64), (2, 20_000), (3, 30_000)] {
            quick_run(dir.path(), n, u64::from(n) * 1_000_000, None, dur, Some(0.1), true);
        }
        let s = summarise_at(&scan(dir.path()).unwrap(), Window::All, 100_000_000);
        assert_eq!((s.duration_ms.p50, s.duration_ms.mean), (Some(20_000.0), Some(20_000.0)));
        assert_eq!((s.attempts.p50, s.attempts.total), (Some(1.0), Some(3.0)));
    }

    #[test]
    fn tokens_are_added_by_kind() {
        let dir = tempfile::tempdir().unwrap();
        let s = summarise_at(&mixed(dir.path()), Window::All, 10_000_000);
        // Eight attempts in all, each 1000 in and 200 out.
        assert_eq!((s.tokens.input, s.tokens.output), (8_000, 1_600));
    }

    #[test]
    fn figures_by_repo() {
        let dir = tempfile::tempdir().unwrap();
        let s = summarise_at(&mixed(dir.path()), Window::All, 10_000_000);
        assert_eq!(s.by_repo.len(), 2);
        let app = &s.by_repo[0];
        assert_eq!((app.key.as_str(), app.runs), ("/r/app", 2));
        assert_eq!(app.share_accepted, Some(1.0));
        assert!((app.cost_usd - 5.0).abs() < 1e-9);
        assert_eq!(app.attempts, 7);
        let other = &s.by_repo[1];
        assert_eq!((other.key.as_str(), other.share_accepted), ("/r/other", Some(0.0)));
    }

    #[test]
    fn figures_by_model_count_attempts_and_cost_where_used() {
        let dir = tempfile::tempdir().unwrap();
        let s = summarise_at(&mixed(dir.path()), Window::All, 10_000_000);
        let opus = s.by_model.iter().find(|g| g.key == "opus").unwrap();
        let sonnet = s.by_model.iter().find(|g| g.key == "sonnet").unwrap();
        // opus: one review in run 1; in run 2 two fix attempts and two review rounds.
        assert_eq!((opus.runs, opus.attempts), (2, 5));
        assert!((opus.cost_usd - (0.5 + 1.5 + 0.5 + 0.5 + 0.5)).abs() < 1e-9);
        assert_eq!((sonnet.runs, sonnet.attempts), (3, 3));
        // The two runs that used opus were both accepted; sonnet was also in the failed one.
        assert_eq!(opus.share_accepted, Some(1.0));
        assert!((sonnet.share_accepted.unwrap() - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn figures_by_tier_and_persona() {
        let dir = tempfile::tempdir().unwrap();
        let s = summarise_at(&mixed(dir.path()), Window::All, 10_000_000);
        let tiers: Vec<(&str, u64)> = s.by_tier.iter().map(|g| (g.key.as_str(), g.attempts)).collect();
        assert!(tiers.contains(&("work", 3)) && tiers.contains(&("think", 5)), "{tiers:?}");
        let engineer = s.by_persona.iter().find(|g| g.key == "engineer").unwrap();
        assert_eq!((engineer.runs, engineer.attempts, engineer.work_phases), (2, 4, 2));
        // build passed first time, fix did not.
        assert_eq!(engineer.first_time_share, Some(0.5));
        assert!(s.by_persona.iter().any(|g| g.key == "(none)"));
    }

    #[test]
    fn the_commonest_failure_reasons_come_first() {
        let dir = tempfile::tempdir().unwrap();
        for n in 1..=3 {
            quick_run(dir.path(), n, u64::from(n) * 1_000, None, 2_000, Some(0.1), false);
        }
        let mut t = Script::new(9, 9_000);
        t.start("t", None, &[("a", PhaseKind::Work, None)]);
        t.fail_phase("a", FailReason::TimedOut);
        t.finish(RunOutcome::Failed { phase: Some("a".into()), why: FailReason::TimedOut });
        t.write(dir.path());
        let s = summarise_at(&scan(dir.path()).unwrap(), Window::All, 100_000);
        assert_eq!(
            s.failure_reasons,
            vec![
                ReasonCount { reason: "check_failed".into(), runs: 3 },
                ReasonCount { reason: "timed_out".into(), runs: 1 },
            ]
        );
    }

    #[test]
    fn an_unreadable_log_is_counted_but_adds_no_figures() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, 1_000, None, 1_000, Some(0.1), true);
        std::fs::create_dir(dir.path().join("run_bad")).unwrap();
        let s = summarise_at(&scan(dir.path()).unwrap(), Window::All, 10_000);
        assert_eq!((s.runs, s.outcomes.unreadable, s.outcomes.accepted), (2, 1, 1));
        assert_eq!(s.cost_usd.n, 1);
        assert_eq!(s.unknown_cost_runs, 0, "an unreadable run is not an unknown cost");
    }

    #[test]
    fn last_n_days_counts_back_from_now_and_drops_unreadable_runs() {
        let dir = tempfile::tempdir().unwrap();
        let day = 86_400_000u64;
        quick_run(dir.path(), 1, 10 * day, None, 1_000, Some(0.1), true);
        quick_run(dir.path(), 2, 18 * day, None, 1_000, Some(0.1), true);
        quick_run(dir.path(), 3, 19 * day, None, 1_000, Some(0.1), false);
        std::fs::create_dir(dir.path().join("run_bad")).unwrap();
        let facts = scan(dir.path()).unwrap();
        let s = summarise_at(&facts, Window::LastDays(3), 20 * day);
        assert_eq!((s.runs, s.outcomes.accepted, s.outcomes.failed, s.outcomes.unreadable), (2, 1, 1, 0));
        assert_eq!(summarise_at(&facts, Window::All, 20 * day).runs, 4);
    }

    #[test]
    fn last_n_runs_takes_the_newest_by_start_time() {
        let dir = tempfile::tempdir().unwrap();
        for n in 1..=5u32 {
            quick_run(dir.path(), n, u64::from(n) * 1_000, None, 100, Some(f64::from(n)), true);
        }
        let facts = scan(dir.path()).unwrap();
        let s = summarise_at(&facts, Window::LastRuns(2), 1_000_000);
        assert_eq!(s.runs, 2);
        assert_eq!(s.cost_usd.total, Some(9.0), "runs 4 and 5");
        assert_eq!(summarise_at(&facts, Window::LastRuns(50), 1_000_000).runs, 5);
    }

    #[test]
    fn an_empty_set_gives_empty_figures_not_a_panic() {
        let s = summarise_at(&[], Window::All, 0);
        assert_eq!(s.runs, 0);
        assert_eq!((s.share_accepted, s.first_time_share, s.reviews.mean_rounds), (None, None, None));
        assert_eq!(s.cost_usd, Spread::default());
        assert_eq!(s.evidence, EvidenceFigures::default());
        assert!(s.by_repo.is_empty() && s.failure_reasons.is_empty());
    }

    #[test]
    fn a_single_run_has_every_percentile_equal() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, 1_000, None, 5_000, Some(0.8), true);
        let s = summarise_at(&scan(dir.path()).unwrap(), Window::All, 10_000);
        assert_eq!((s.cost_usd.p50, s.cost_usd.p90), (Some(0.8), Some(0.8)));
        assert_eq!((s.duration_ms.p50, s.duration_ms.p90), (Some(5_000.0), Some(5_000.0)));
    }

    #[test]
    fn windows_are_read_from_text() {
        assert_eq!("all".parse::<Window>().unwrap(), Window::All);
        assert_eq!("last 7 days".parse::<Window>().unwrap(), Window::LastDays(7));
        assert_eq!("Last 20 runs".parse::<Window>().unwrap(), Window::LastRuns(20));
        assert_eq!("last 1 day".parse::<Window>().unwrap(), Window::LastDays(1));
        assert!("last week".parse::<Window>().is_err());
        assert!("last x days".parse::<Window>().is_err());
    }

    #[test]
    fn older_logs_count_every_accepted_work_phase_as_without_a_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let s = summarise_at(&mixed(dir.path()), Window::All, 10_000_000);
        // build and fix passed; x failed and is not an accepted phase.
        let e = &s.evidence;
        assert_eq!((e.accepted_work_phases, e.with_baseline, e.proved, e.without_baseline, e.proved_share), (2, 0, 0, 2, None));
    }
}
