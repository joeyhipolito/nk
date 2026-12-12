//! Building the history from run logs.

use crate::{PastAttempt, PastPhase};
use nk_core::{Event, EventKind, Outcome, PhaseId, PhaseKind, Runtime, Tier, WorkerExit};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// What reading a runs folder found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Loaded {
    /// Every phase that ran, oldest first.
    pub phases: Vec<PastPhase>,
    /// Run folders whose log could not be read, with the reason. They add nothing to the history.
    pub skipped: Vec<(String, String)>,
}

/// What one attempt looked like in the log, while it is being read.
#[derive(Default)]
struct Attempt {
    runtime: Option<Runtime>,
    model: String,
    tier: Option<Tier>,
    finished: bool,
    completed: bool,
    cost_cents: Option<f64>,
    checks_failed: bool,
    verdict_passed: Option<bool>,
}

struct Phase {
    kind: PhaseKind,
    at_ms: u64,
    attempts: BTreeMap<u32, Attempt>,
}

/// The phases of one run, from its events.
///
/// Only the first start of a phase is a sample: a phase sent back to fix a reviewer's
/// blockers starts again, and that is not a first attempt. An attempt that never finished (a
/// run that was interrupted) is left out, and a phase whose first attempt never finished is
/// left out entirely, because nothing is known about how it ended.
pub fn history_from_events(events: &[Event]) -> Vec<PastPhase> {
    let Some((run, spec)) = events.iter().find_map(|e| match &e.kind {
        EventKind::RunStarted { spec, .. } => Some((e.run.to_string(), spec)),
        _ => None,
    }) else {
        return Vec::new();
    };
    let mut order: Vec<PhaseId> = Vec::new();
    let mut phases: HashMap<PhaseId, Phase> = HashMap::new();
    for event in events {
        let Some(id) = &event.phase else { continue };
        match &event.kind {
            EventKind::PhaseStarted { kind } if !phases.contains_key(id) => {
                order.push(id.clone());
                phases.insert(id.clone(), Phase { kind: *kind, at_ms: event.at_ms, attempts: BTreeMap::new() });
            }
            kind => {
                let (Some(phase), Some(n)) = (phases.get_mut(id), event.attempt) else { continue };
                let attempt = phase.attempts.entry(n).or_default();
                match kind {
                    EventKind::AttemptStarted { runtime, model, tier, .. } => {
                        attempt.runtime = Some(*runtime);
                        attempt.model = model.clone();
                        attempt.tier = Some(*tier);
                    }
                    EventKind::AttemptFinished { result } => {
                        attempt.finished = true;
                        attempt.completed = result.exit == WorkerExit::Completed;
                        attempt.cost_cents = result.usage.cost_usd.map(|usd| usd * 100.0);
                    }
                    EventKind::CheckFinished { passed, .. } => attempt.checks_failed |= !*passed,
                    EventKind::ReviewFinished { passed, .. } => attempt.verdict_passed = Some(*passed),
                    _ => {}
                }
            }
        }
    }

    // The tier a phase last ran on, for the reviews that depend on it.
    let last_tier = |id: &PhaseId| {
        phases.get(id).and_then(|p| p.attempts.values().rev().find_map(|a| a.tier.filter(|_| a.finished)))
    };
    let mut out = Vec::new();
    for id in &order {
        let (Some(phase), Some(planned)) = (phases.get(id), spec.phases.iter().find(|p| &p.id == id)) else { continue };
        let attempts: Vec<PastAttempt> = phase
            .attempts
            .values()
            .filter(|a| a.finished && a.tier.is_some())
            .map(|a| PastAttempt {
                tier: a.tier.unwrap_or(Tier::Work),
                model: a.model.clone(),
                cost_cents: a.cost_cents,
                passed: match phase.kind {
                    PhaseKind::Work => a.completed && !a.checks_failed,
                    PhaseKind::Review => a.completed && a.verdict_passed == Some(true),
                },
            })
            .collect();
        // The first attempt must be attempt 1 and must have finished.
        let first_is_attempt_one = phase.attempts.iter().next().is_some_and(|(n, a)| *n == 1 && a.finished);
        let Some(first) = attempts.first().filter(|_| first_is_attempt_one) else { continue };
        let Some(runtime) = phase.attempts.values().find_map(|a| a.runtime) else { continue };
        let reviews_tier = (phase.kind == PhaseKind::Review)
            .then(|| planned.depends.iter().filter_map(&last_tier).max())
            .flatten();
        out.push(PastPhase {
            run: run.clone(),
            phase: id.to_string(),
            at_ms: phase.at_ms,
            kind: phase.kind,
            runtime,
            repo: spec.repo.clone(),
            persona: planned.persona.clone(),
            planner_tier: planned.tier.unwrap_or(first.tier),
            reviews_tier,
            files_named: files_named(&planned.objective),
            attempts,
        });
    }
    out
}

/// Reads every run folder under `runs_dir` (`<run>/events.jsonl`) through `nk-log` and
/// returns their phases oldest first. A log that cannot be read is listed in `skipped`, not
/// an error. A runs folder that does not exist is an empty history.
pub fn load_history(runs_dir: impl AsRef<Path>) -> Outcome<Loaded> {
    let dir = runs_dir.as_ref();
    let mut loaded = Loaded::default();
    if !dir.exists() {
        return Ok(loaded);
    }
    let entries = std::fs::read_dir(dir)
        .map_err(|e| nk_core::Fault::io(format!("could not list the runs folder {}: {e}", dir.display())))?;
    let mut runs: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect();
    runs.sort();
    for run in runs {
        let log = run.join("events.jsonl");
        let name = run.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !log.exists() {
            continue;
        }
        match nk_log::read_events(&log) {
            Ok(events) => loaded.phases.extend(history_from_events(&events)),
            Err(fault) => loaded.skipped.push((name, fault.message)),
        }
    }
    loaded.phases.sort_by_key(|p| p.at_ms);
    Ok(loaded)
}

/// How many distinct files an objective names. A word counts when it holds a `/` or ends in
/// a dot and a short extension with a letter in it (`src/lib.rs`, `main.go`, not `3.5` or
/// `e.g.`), after surrounding punctuation is stripped. Web addresses are not files. It is a
/// rough count: a host name such as `example.com` looks like a file too.
pub fn files_named(objective: &str) -> u32 {
    let mut seen: HashSet<&str> = HashSet::new();
    for word in objective.split_whitespace() {
        let word = word.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '"' | '\'' | '`' | '.'));
        if word.is_empty() || word.contains("://") {
            continue;
        }
        let has_slash = word.contains('/') && word.chars().any(char::is_alphabetic);
        let has_ext = word.rsplit_once('.').is_some_and(|(stem, ext)| {
            stem.chars().count() >= 2
                && stem.chars().any(char::is_alphabetic)
                && (1..=5).contains(&ext.len())
                && ext.chars().all(char::is_alphanumeric)
                && ext.chars().any(char::is_alphabetic)
        });
        if has_slash || has_ext {
            seen.insert(word);
        }
    }
    seen.len() as u32
}
