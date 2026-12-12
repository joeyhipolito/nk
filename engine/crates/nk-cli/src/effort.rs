//! `nk effort report`: what phases cost until they passed, by the effort they were started with.
//!
//! It reads the event logs of finished runs and prints one row for each group of (repository, role, the tier the phase
//! started at, the effort of its first attempt): how many phases, how many passed on their first attempt, the mean number
//! of attempts, for work phases the mean number of blockers the reviews raised, and the mean tokens read, cost and time from
//! the first attempt's start to the phase passing, every attempt and climb counted. It reads only: it writes nothing and
//! starts nothing.
//!
//! The rules that keep it honest:
//!
//! - Tokens are unknown for a phase when an attempt reported no tokens and no cost, or never finished (the rule `nk eval`
//!   uses); cost is unknown when any attempt reported no cost. Each is left out of its own mean and counted in the row, never
//!   counted as zero: an attempt with tokens and no price (a Codex phase with no price file) has known tokens.
//! - An attempt the engine gave back (it could not start, or the session it was to resume was gone: it ended with nothing
//!   produced) is not an attempt of the phase, and is left out of the attempts, the first try and the usage. `1st try` means the
//!   checks passed on the first real attempt of the phase's first round, before any review sent it back; the fix rounds a review
//!   asks for add to `attempts` and not to `1st try`.
//! - A phase that never passed is counted in its group as not passed and left out of the cost-to-passed means.
//! - An attempt with no effort in its log is the group `default` when its run's start says the efforts are recorded
//!   (`RunStarted::effort_recorded`: every run this build starts), and `not recorded` otherwise: an old log, or an old run
//!   carried on by this build. Which one it was is never guessed.
//! - A group of fewer than ten phases says `too few to compare`.
//! - A log that is unreadable, cut short, or holds an event this nk does not know is skipped and counted, and so is a run that
//!   has not finished.

use crate::fmt;
use crate::places::Places;
use crate::runs::run_ids;
use crate::stats::table;
use nk_core::{Event, EventKind, Fault, PhaseId, PhaseKind, PhaseOutcome, Tier, WorkerExit, now_ms};
use nk_log::{EVENTS_FILE, read_events};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// A group with fewer phases than this is printed as `too few to compare`.
pub(crate) const ENOUGH_PHASES: usize = 10;
/// The most lines the text of the report takes.
pub(crate) const MAX_LINES: usize = 40;
/// What a group is called when its first attempt records no effort and its run did not say that efforts are recorded.
pub(crate) const NOT_RECORDED: &str = "not recorded";
/// What a group is called when its first attempt has no effort in a run that records them: the program's default.
pub(crate) const DEFAULT_EFFORT: &str = "default";
const DAY_MS: u64 = 86_400_000;

/// The flags of `nk effort report`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EffortArgs {
    /// `--since <days>`: only runs that started in the last so many days. Every run when not given.
    pub since_days: Option<u64>,
    pub json: bool,
}

/// What a phase is for, as the report groups it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Role {
    Work,
    Review,
}

impl Role {
    fn word(self) -> &'static str {
        match self {
            Role::Work => "work",
            Role::Review => "review",
        }
    }
}

/// One phase of one run, as it is counted.
#[derive(Clone, Debug, PartialEq)]
struct PhaseFact {
    repository: String,
    role: Role,
    tier: Tier,
    /// The word the first real attempt was started with, `DEFAULT_EFFORT` or `NOT_RECORDED`.
    effort: String,
    /// Real attempts, in every round: those the engine gave back are not counted.
    attempts: u32,
    passed: bool,
    /// The checks passed on the first real attempt of the first round.
    first_try: bool,
    /// Blockers the reviews that look at this (work) phase raised. Always 0 for a review.
    blockers: u32,
    /// Tokens read (input, cache read and cache write) and the cost, over the real attempts, and whether each is known.
    tokens_read: u64,
    cost_usd: f64,
    tokens_known: bool,
    cost_known: bool,
    /// From the first attempt's start to the phase passing; `None` for a phase that did not pass.
    time_ms: Option<u64>,
}

/// What reading one run's log gave.
enum Looked {
    Phases(Vec<PhaseFact>),
    /// Started before the window.
    Outside,
    NotFinished,
    Unusable,
}

/// The name of the repository a run worked in: the team's name for it when the log says one, else the folder it was given, else
/// a word that says there was none.
fn repository_of(events: &[Event]) -> String {
    let named = events.iter().find_map(|e| match &e.kind {
        EventKind::PlaceRecorded { repository: Some(named), .. } => Some(named.name.clone()),
        _ => None,
    });
    let folder = events.iter().find_map(|e| match &e.kind {
        EventKind::RunStarted { repo: Some(repo), .. } => Some(repo.display().to_string()),
        _ => None,
    });
    named.or(folder).unwrap_or_else(|| "(no repository)".to_string())
}

/// Whether the engine gave the attempt back: it ended (crashed or timed out) with nothing produced: no tokens, no text, no tool
/// call or result, no change recorded. Such an attempt is the runtime's not starting, or a session that was gone, and the
/// engine does not count it as an attempt of the phase either.
fn given_back(events: &[Event], id: &PhaseId, attempt: Option<u32>) -> bool {
    let of = |e: &&Event| e.phase.as_ref() == Some(id) && e.attempt == attempt;
    let ended_empty = events.iter().filter(of).any(|e| match &e.kind {
        EventKind::AttemptFinished { result } => {
            let u = &result.usage;
            matches!(result.exit, WorkerExit::Crashed { .. } | WorkerExit::TimedOut)
                && u.input_tokens + u.output_tokens + u.cache_read_tokens + u.cache_write_tokens == 0
                && result.final_text.trim().is_empty()
        }
        _ => false,
    });
    ended_empty
        && !events.iter().filter(of).any(|e| {
            matches!(e.kind, EventKind::WorkerText { .. } | EventKind::ToolCall { .. } | EventKind::ToolResult { .. } | EventKind::ChangeRecorded { .. })
        })
}

/// The phases of one finished run that started at least one real attempt, in the order they first did.
fn phases_of(events: &[Event]) -> Vec<PhaseFact> {
    let repository = repository_of(events);
    let recorded = events.iter().any(|e| matches!(e.kind, EventKind::RunStarted { effort_recorded: true, .. }));
    let spec = events.iter().find_map(|e| match &e.kind {
        EventKind::RunStarted { spec, .. } => Some(spec),
        _ => None,
    });
    let mut order: Vec<&PhaseId> = Vec::new();
    for id in events.iter().filter(|e| matches!(e.kind, EventKind::AttemptStarted { .. })).filter_map(|e| e.phase.as_ref()) {
        if !order.contains(&id) {
            order.push(id);
        }
    }
    order
        .into_iter()
        .filter_map(|id| {
            let mine = || events.iter().filter(move |e| e.phase.as_ref() == Some(id));
            let real = |e: &&Event| matches!(e.kind, EventKind::AttemptStarted { .. }) && !given_back(events, id, e.attempt);
            let first = mine().find(real)?;
            let EventKind::AttemptStarted { tier, effort, .. } = &first.kind else { return None };
            let kind = spec
                .and_then(|s| s.phases.iter().find(|p| &p.id == id))
                .map(|p| p.kind)
                .or_else(|| mine().find_map(|e| if let EventKind::PhaseStarted { kind } = &e.kind { Some(*kind) } else { None }))
                .unwrap_or(PhaseKind::Work);
            let role = if kind == PhaseKind::Review { Role::Review } else { Role::Work };
            let real_starts: Vec<&Event> = mine().filter(real).collect();
            let attempts = real_starts.len() as u32;
            let finishes: Vec<&Event> = mine().filter(|e| matches!(e.kind, EventKind::PhaseFinished { .. })).collect();
            let last_finish = finishes.last().copied();
            let passed = last_finish.is_some_and(|e| matches!(e.kind, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }));
            // The first round ends with the phase's first `PhaseFinished`; a fix round a review asks for starts another.
            let first_try = finishes.first().is_some_and(|f| {
                matches!(f.kind, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed })
                    && real_starts.iter().filter(|s| s.seq < f.seq).count() == 1
            });
            let (mut tokens_read, mut cost_usd, mut tokens_known, mut cost_known) = (0u64, 0.0f64, true, true);
            for start in &real_starts {
                let finished = mine().find(|e| e.attempt == start.attempt && matches!(e.kind, EventKind::AttemptFinished { .. }));
                // An attempt that began and never finished (the log has no result for it) reported nothing.
                let Some(Event { kind: EventKind::AttemptFinished { result }, .. }) = finished else {
                    (tokens_known, cost_known) = (false, false);
                    continue;
                };
                let u = &result.usage;
                let read = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens;
                if read + u.output_tokens == 0 && u.cost_usd.is_none() {
                    tokens_known = false;
                }
                match u.cost_usd {
                    Some(cost) => cost_usd += cost,
                    None => cost_known = false,
                }
                tokens_read += read;
            }
            let blockers = if role == Role::Work { blockers_for(events, spec, id) } else { 0 };
            let time_ms = last_finish.filter(|_| passed).map(|e| e.at_ms.saturating_sub(first.at_ms));
            Some(PhaseFact {
                repository: repository.clone(),
                role,
                tier: *tier,
                effort: effort.clone().unwrap_or_else(|| (if recorded { DEFAULT_EFFORT } else { NOT_RECORDED }).to_string()),
                attempts,
                passed,
                first_try,
                blockers,
                tokens_read,
                cost_usd,
                tokens_known,
                cost_known,
                time_ms,
            })
        })
        .collect()
}

/// The blockers raised by the reviews that depend on `work`, over the whole run.
fn blockers_for(events: &[Event], spec: Option<&nk_core::MissionSpec>, work: &PhaseId) -> u32 {
    let Some(spec) = spec else { return 0 };
    let reviews: Vec<&PhaseId> =
        spec.phases.iter().filter(|p| p.kind == PhaseKind::Review && p.depends.contains(work)).map(|p| &p.id).collect();
    events
        .iter()
        .filter(|e| e.phase.as_ref().is_some_and(|p| reviews.contains(&p)))
        .map(|e| if let EventKind::ReviewFinished { blockers, .. } = &e.kind { blockers.len() as u32 } else { 0 })
        .sum()
}

/// Whether a file's last byte is not a newline: the log was cut in the middle of a line.
fn ends_mid_line(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else { return true };
    let Ok(len) = file.seek(SeekFrom::End(0)) else { return true };
    if len == 0 || file.seek(SeekFrom::Start(len - 1)).is_err() {
        return len != 0;
    }
    let mut last = [0u8; 1];
    !file.read_exact(&mut last).is_ok_and(|()| last[0] == b'\n')
}

/// Reads one run's log: its phases, or why it is left out.
fn read_run(path: &Path, since_ms: Option<u64>) -> Looked {
    let Ok(events) = read_events(path) else { return Looked::Unusable };
    if events.is_empty() {
        return Looked::Unusable;
    }
    // The window first: a log whose first line is whole has a start time, even when its last line was cut.
    if since_ms.is_some_and(|since| events[0].at_ms < since) {
        return Looked::Outside;
    }
    if ends_mid_line(path) {
        return Looked::Unusable;
    }
    if !events.iter().any(|e| matches!(e.kind, EventKind::RunFinished { .. })) {
        return Looked::NotFinished;
    }
    Looked::Phases(phases_of(&events))
}

/// One row of the report.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Group {
    pub repository: String,
    pub role: &'static str,
    pub tier: Tier,
    pub effort: String,
    pub phases: usize,
    pub passed: usize,
    pub passed_first_attempt: usize,
    pub mean_attempts: f64,
    /// For work phases only.
    pub mean_blockers: Option<f64>,
    /// Passed phases whose tokens are unknown: left out of the mean tokens.
    pub unknown_tokens: usize,
    /// Passed phases whose cost is unknown: left out of the mean cost.
    pub unknown_cost: usize,
    pub mean_tokens_read: Option<f64>,
    pub mean_cost_usd: Option<f64>,
    pub mean_time_ms: Option<f64>,
}

impl Group {
    /// Whether the group has too few phases to compare with another.
    pub(crate) fn too_few(&self) -> bool {
        self.phases < ENOUGH_PHASES
    }
}

/// The whole report.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EffortReport {
    pub runs_read: usize,
    /// Runs left out because their log could not be used (unreadable, cut short, an event this nk does not know).
    pub skipped: usize,
    /// Runs left out because they have not finished.
    pub not_finished: usize,
    pub groups: Vec<Group>,
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, n) = values.fold((0.0, 0usize), |(s, n), v| (s + v, n + 1));
    (n > 0).then(|| sum / n as f64)
}

/// Where a word sorts among the efforts: default, low, medium, high, then anything else, `not recorded` last.
fn effort_rank(word: &str) -> u8 {
    match word {
        DEFAULT_EFFORT => 0,
        "low" => 1,
        "medium" => 2,
        "high" => 3,
        NOT_RECORDED => 5,
        _ => 4,
    }
}

/// Folds the phases of many runs into groups.
fn group(facts: Vec<PhaseFact>) -> Vec<Group> {
    let mut by: BTreeMap<(String, Role, Tier, u8, String), Vec<PhaseFact>> = BTreeMap::new();
    for fact in facts {
        by.entry((fact.repository.clone(), fact.role, fact.tier, effort_rank(&fact.effort), fact.effort.clone())).or_default().push(fact);
    }
    by.into_iter()
        .map(|((repository, role, tier, _, effort), phases)| {
            let passed: Vec<&PhaseFact> = phases.iter().filter(|p| p.passed).collect();
            let tokens: Vec<&&PhaseFact> = passed.iter().filter(|p| p.tokens_known).collect();
            let costs: Vec<&&PhaseFact> = passed.iter().filter(|p| p.cost_known).collect();
            Group {
                repository,
                role: role.word(),
                tier,
                effort,
                phases: phases.len(),
                passed: passed.len(),
                passed_first_attempt: passed.iter().filter(|p| p.first_try).count(),
                mean_attempts: phases.iter().map(|p| f64::from(p.attempts)).sum::<f64>() / phases.len() as f64,
                mean_blockers: (role == Role::Work).then(|| phases.iter().map(|p| f64::from(p.blockers)).sum::<f64>() / phases.len() as f64),
                unknown_tokens: passed.len() - tokens.len(),
                unknown_cost: passed.len() - costs.len(),
                mean_tokens_read: mean(tokens.iter().map(|p| p.tokens_read as f64)),
                mean_cost_usd: mean(costs.iter().map(|p| p.cost_usd)),
                mean_time_ms: mean(passed.iter().filter_map(|p| p.time_ms).map(|t| t as f64)),
            }
        })
        .collect()
}

/// Reads every run in `runs_dir` that started at or after `since_ms` and folds what it finds. `Err` only when the folder cannot
/// be listed.
pub(crate) fn build(runs_dir: &Path, since_ms: Option<u64>) -> Result<EffortReport, Fault> {
    let (mut runs_read, mut skipped, mut not_finished) = (0usize, 0usize, 0usize);
    let mut facts: Vec<PhaseFact> = Vec::new();
    for id in run_ids(runs_dir)? {
        match read_run(&runs_dir.join(&id).join(EVENTS_FILE), since_ms) {
            Looked::Phases(phases) => {
                runs_read += 1;
                facts.extend(phases);
            }
            Looked::Outside => {}
            Looked::NotFinished => not_finished += 1,
            Looked::Unusable => skipped += 1,
        }
    }
    Ok(EffortReport { runs_read, skipped, not_finished, groups: group(facts) })
}

fn tokens_text(value: Option<f64>) -> String {
    match value {
        None => "unknown".to_string(),
        Some(v) if v >= 10_000.0 => format!("{:.0}k", v / 1000.0),
        Some(v) => format!("{v:.0}"),
    }
}

fn row(g: &Group) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    if g.unknown_tokens > 0 {
        notes.push(format!("{} unknown tokens", g.unknown_tokens));
    }
    if g.unknown_cost > 0 {
        notes.push(format!("{} unknown cost", g.unknown_cost));
    }
    if g.too_few() {
        notes.push("too few to compare".to_string());
    }
    vec![
        g.repository.clone(),
        g.role.to_string(),
        format!("{:?}", g.tier).to_lowercase(),
        g.effort.clone(),
        g.phases.to_string(),
        g.passed.to_string(),
        g.passed_first_attempt.to_string(),
        format!("{:.1}", g.mean_attempts),
        g.mean_blockers.map_or("-".to_string(), |b| format!("{b:.1}")),
        tokens_text(g.mean_tokens_read),
        g.mean_cost_usd.map_or("unknown".to_string(), |c| format!("${c:.2}")),
        g.mean_time_ms.map_or("-".to_string(), |t| fmt::duration(t as u64)),
        notes.join("; "),
    ]
}

/// The report as text, at most [`MAX_LINES`] lines.
pub(crate) fn render_text(report: &EffortReport, runs_dir: &Path, since_days: Option<u64>) -> String {
    let window = since_days.map_or(String::new(), |d| format!(" from the last {d} day{}", if d == 1 { "" } else { "s" }));
    if report.runs_read == 0 && report.skipped == 0 && report.not_finished == 0 {
        return format!("no runs{window} in {} yet", runs_dir.display());
    }
    let mut lines = vec![format!("effort report: {}{window}", fmt::count(report.runs_read, "finished run"))];
    let mut left_out: Vec<String> = Vec::new();
    if report.skipped > 0 {
        left_out.push(format!("{} skipped (unreadable, cut short, or with an event this nk does not know)", report.skipped));
    }
    if report.not_finished > 0 {
        left_out.push(format!("{} not finished", fmt::count(report.not_finished, "run")));
    }
    if !left_out.is_empty() {
        lines.push(format!("left out: {}", left_out.join("; ")));
    }
    if report.groups.is_empty() {
        lines.push("no phase with an attempt to count".to_string());
        return lines.join("\n");
    }
    lines.push(
        "tokens are read (input + cache read + cache write); tokens, cost and time are means over passed phases, from the first attempt's start to the phase passing; 1st try = checks passed on the first real attempt, before any review; attempts the engine gave back are not counted".to_string(),
    );
    let rows: Vec<Vec<String>> = report.groups.iter().map(row).collect();
    // The table takes a header line and the rows; one line is kept for the words that say rows were left out.
    let room = MAX_LINES.saturating_sub(lines.len() + 2);
    let shown = if rows.len() > room { room.saturating_sub(1) } else { rows.len() };
    let header = [
        "repository", "role", "tier", "effort", "phases", "passed", "1st try", "attempts", "blockers", "tokens", "cost", "time", "note",
    ];
    lines.push(table(&header, &rows[..shown]));
    if shown < rows.len() {
        lines.push(format!("... {} more groups; --json lists every one", rows.len() - shown));
    }
    lines.join("\n")
}

/// The report as JSON: every group, with the numbers as numbers and unknown as null.
pub(crate) fn render_json(report: &EffortReport) -> Value {
    let groups: Vec<Value> = report
        .groups
        .iter()
        .map(|g| {
            json!({
                "repository": g.repository,
                "role": g.role,
                "tier": format!("{:?}", g.tier).to_lowercase(),
                "effort": g.effort,
                "phases": g.phases,
                "passed": g.passed,
                "passed_first_attempt": g.passed_first_attempt,
                "mean_attempts": g.mean_attempts,
                "mean_blockers": g.mean_blockers,
                "unknown_tokens": g.unknown_tokens,
                "unknown_cost": g.unknown_cost,
                "mean_tokens_read": g.mean_tokens_read,
                "mean_cost_usd": g.mean_cost_usd,
                "mean_time_ms": g.mean_time_ms,
                "too_few_to_compare": g.too_few(),
            })
        })
        .collect();
    json!({ "runs_read": report.runs_read, "skipped": report.skipped, "not_finished": report.not_finished, "groups": groups })
}

/// `nk effort report`.
pub(crate) fn run_effort_report(args: &EffortArgs, places: &Places) -> i32 {
    let since = args.since_days.map(|days| now_ms().saturating_sub(days.saturating_mul(DAY_MS)));
    let report = match build(&places.runs_dir, since) {
        Ok(report) => report,
        Err(fault) => {
            eprintln!("nk: {fault}");
            return 1;
        }
    };
    if args.json {
        println!("{}", render_json(&report));
    } else {
        println!("{}", render_text(&report, &places.runs_dir, args.since_days));
    }
    0
}
