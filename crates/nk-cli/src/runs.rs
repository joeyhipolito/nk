//! Finding runs on disk: resolving `<run>` arguments and listing runs for `nk runs`.

use crate::fmt;
use crate::narrate::run_outcome;
use nk_core::{Fault, Outcome, RunOutcome};
use nk_engine::CostFloor;
use nk_log::{EVENTS_FILE, RunState, RunStatus, read_events};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Finds the `events.jsonl` that `text` names. `text` may be a path to a run folder or to
/// the log file itself, a full run id, or a unique prefix of one (looked up in `runs_dir`).
pub(crate) fn resolve_run(runs_dir: &Path, text: &str) -> Outcome<PathBuf> {
    let as_path = Path::new(text);
    if as_path.is_file() {
        return Ok(as_path.to_path_buf());
    }
    if as_path.is_dir() {
        let log = as_path.join(EVENTS_FILE);
        if log.is_file() {
            return Ok(log);
        }
        // A folder without a log is only a path if it does not look like a run id lookup.
        if text.contains('/') {
            return Err(Fault::invalid(format!("{text} has no {EVENTS_FILE}")));
        }
    }
    let exact = runs_dir.join(text).join(EVENTS_FILE);
    if !text.is_empty() && !text.contains('/') && exact.is_file() {
        return Ok(exact);
    }
    let ids = run_ids(runs_dir)?;
    let matches: Vec<&String> = ids.iter().filter(|id| !text.is_empty() && id.starts_with(text)).collect();
    match matches.as_slice() {
        [one] => Ok(runs_dir.join(one).join(EVENTS_FILE)),
        [] => Err(Fault::invalid(format!("no run matches `{text}` in {}", runs_dir.display()))),
        many => {
            let shown: Vec<&str> = many.iter().take(5).map(|s| s.as_str()).collect();
            Err(Fault::invalid(format!("`{text}` matches {} runs: {}", many.len(), shown.join(", "))))
        }
    }
}

/// The ids of the runs in `runs_dir` (folders holding an `events.jsonl`), oldest first.
/// A missing folder holds no runs.
pub(crate) fn run_ids(runs_dir: &Path) -> Outcome<Vec<String>> {
    let entries = match fs::read_dir(runs_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Fault::io(format!("cannot read {}: {e}", runs_dir.display()))),
    };
    let mut ids: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join(EVENTS_FILE).is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    ids.sort();
    Ok(ids)
}

/// One run as `nk runs` shows it: the words for the table and the numbers for JSON.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunRow {
    pub id: String,
    pub title: Option<String>,
    /// For the table: `accepted`, `failed at ...`, `running`, `unreadable: ...`.
    pub outcome: String,
    /// For JSON: one word, `accepted`, `failed`, `cancelled`, `running`, `waiting`,
    /// `not_started` or `unreadable`.
    pub outcome_word: &'static str,
    /// For the table: the run's time, or the time since it started when it has not finished.
    pub duration: String,
    pub started_ms: Option<u64>,
    /// For JSON: set only once the run has finished.
    pub duration_ms: Option<u64>,
    pub cost_usd: Option<f64>,
    /// What the run is known to have cost when `cost_usd` is `None`: the attempts that reported a
    /// cost, and how many did not. `None` when the log could not give it.
    pub cost_floor: Option<CostFloor>,
    pub log_path: PathBuf,
    /// How many findings reviews of a fix left open in the run's work, and in code it did not change. Both 0 for a run with
    /// none, which then reads and serialises as it always did.
    pub open_in_work: usize,
    pub open_elsewhere: usize,
}

fn outcome_word(state: &RunState) -> &'static str {
    match (&state.outcome, state.status) {
        (Some(RunOutcome::Accepted), _) => "accepted",
        (Some(RunOutcome::Failed { .. }), _) => "failed",
        (Some(RunOutcome::Cancelled), _) => "cancelled",
        (None, RunStatus::NotStarted) => "not_started",
        (None, RunStatus::WaitingForHuman) => "waiting",
        (None, _) => "running",
    }
}

/// The row for one run's folded state. `now_ms` times a run that has not finished.
pub(crate) fn row_from_state(id: &str, log_path: &Path, state: &RunState, now_ms: u64) -> RunRow {
    let word = outcome_word(state);
    let open = state.open_in_work.len() + state.open_elsewhere.len();
    let outcome = match (&state.outcome, word) {
        (Some(RunOutcome::Accepted), _) if open > 0 => format!("accepted, {open} open"),
        (Some(outcome), _) => run_outcome(outcome),
        (None, "not_started") => "not started".to_string(),
        (None, "waiting") => "waiting".to_string(),
        (None, _) => "running".to_string(),
    };
    let duration = match (state.duration_ms(), state.started_at_ms) {
        (Some(ms), _) => fmt::duration(ms),
        (None, Some(start)) => fmt::duration(now_ms.saturating_sub(start)),
        (None, None) => "-".to_string(),
    };
    RunRow {
        id: id.to_string(),
        title: state.title.clone(),
        outcome,
        outcome_word: word,
        duration,
        started_ms: state.started_at_ms,
        duration_ms: state.duration_ms(),
        cost_usd: state.cost_usd,
        cost_floor: None,
        log_path: log_path.to_path_buf(),
        open_in_work: state.open_in_work.len(),
        open_elsewhere: state.open_elsewhere.len(),
    }
}

/// Every run in `runs_dir`, newest first. A log that cannot be read still gets a row, so
/// one bad run never hides the others.
pub(crate) fn list_runs(runs_dir: &Path, now_ms: u64) -> Outcome<Vec<RunRow>> {
    let mut rows = Vec::new();
    for id in run_ids(runs_dir)?.into_iter().rev() {
        let log = runs_dir.join(&id).join(EVENTS_FILE);
        rows.push(match read_events(&log) {
            Ok(events) => {
                let mut row = row_from_state(&id, &log, &RunState::fold(&events), now_ms);
                row.cost_floor = Some(CostFloor::from_events(&events, None));
                row
            }
            Err(fault) => RunRow {
                id,
                title: None,
                outcome: format!("unreadable: {}", fmt::clip(&fault.message, 80)),
                outcome_word: "unreadable",
                duration: "-".to_string(),
                started_ms: None,
                duration_ms: None,
                cost_usd: None,
                cost_floor: None,
                log_path: log,
                open_in_work: 0,
                open_elsewhere: 0,
            },
        });
    }
    Ok(rows)
}

/// The `nk runs` table.
pub(crate) fn runs_table(rows: &[RunRow]) -> String {
    if rows.is_empty() {
        return "no runs yet".to_string();
    }
    // (id, title, outcome, duration, cost) as the words shown in each column.
    let mut cells: Vec<[String; 5]> = vec![["RUN".into(), "TITLE".into(), "OUTCOME".into(), "DURATION".into(), "COST".into()]];
    for row in rows {
        cells.push([
            row.id.clone(),
            fmt::clip(row.title.as_deref().unwrap_or("-"), 40),
            fmt::clip(&row.outcome, 60),
            row.duration.clone(),
            fmt::cost_or_floor(row.cost_usd, row.cost_floor.as_ref()),
        ]);
    }
    let width = |column: usize| cells.iter().map(|r| r[column].chars().count()).max().unwrap_or(0);
    let (w_id, w_title, w_outcome, w_duration) = (width(0), width(1), width(2), width(3));
    cells
        .iter()
        .map(|r| format!("{:<w_id$}  {:<w_title$}  {:<w_outcome$}  {:>w_duration$}  {}", r[0], r[1], r[2], r[3], r[4]).trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `nk runs --json` array: `{run, title, outcome, started_ms, duration_ms, cost_usd,
/// log_path}` per run, newest first. Unknown values are `null`; a cost is `null` when any
/// attempt reported none, never zero.
pub(crate) fn runs_json(rows: &[RunRow]) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| {
                let mut one = json!({
                    "run": r.id,
                    "title": r.title,
                    "outcome": r.outcome_word,
                    "started_ms": r.started_ms,
                    "duration_ms": r.duration_ms,
                    "cost_usd": r.cost_usd,
                    "log_path": r.log_path.display().to_string(),
                });
                // The two counts, only when a run has open findings, so that every other run's object is what it was.
                if let (true, Some(object)) = (r.open_in_work + r.open_elsewhere > 0, one.as_object_mut()) {
                    object.insert("open_in_work".to_string(), json!(r.open_in_work));
                    object.insert("open_elsewhere".to_string(), json!(r.open_elsewhere));
                }
                one
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{EventKind, EventSink, RunId};
    use nk_log::RunLog;

    /// Writes a small run through a real `RunLog`.
    fn write_run(runs: &Path, id: &str, title: &str, outcome: Option<RunOutcome>) -> PathBuf {
        let run = RunId::from(id);
        let log = RunLog::create(runs, &run).unwrap();
        let spec = nk_core::MissionSpec { title: title.into(), repo: None, base: None, allow_unchecked: false, phases: vec![] };
        log.emit(None, None, EventKind::RunStarted { title: title.into(), repo: None, phases: vec![], spec, effort_recorded: false }).unwrap();
        if let Some(outcome) = outcome {
            log.emit(None, None, EventKind::RunFinished { outcome }).unwrap();
        }
        log.path().to_path_buf()
    }

    fn row(id: &str, title: &str, outcome: &str, duration: &str, cost: Option<f64>) -> RunRow {
        RunRow {
            id: id.into(),
            title: Some(title.into()),
            outcome: outcome.into(),
            outcome_word: "running",
            duration: duration.into(),
            started_ms: None,
            duration_ms: None,
            cost_usd: cost,
            cost_floor: None,
            log_path: PathBuf::from("/x/events.jsonl"),
            open_in_work: 0,
            open_elsewhere: 0,
        }
    }

    #[test]
    fn a_run_with_some_costs_missing_shows_a_floor_in_the_table() {
        let mut floored = row("run_1", "One", "failed at `a`", "1.0s", None);
        floored.cost_floor = Some(CostFloor { known_usd: 0.5, priced_attempts: 1, unknown_attempts: 2 });
        let plain = row("run_2", "Two", "accepted", "2.0s", None);
        let text = runs_table(&[floored, plain]);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[1].ends_with("at least $0.5000 (2 attempts with no cost reported)"), "{}", lines[1]);
        assert!(lines[2].ends_with("cost unknown"), "a row with no floor to give stays unknown: {}", lines[2]);
    }

    #[test]
    fn listing_a_real_log_with_an_unpriced_attempt_gives_its_floor() {
        use nk_core::{AttemptResult, Usage, WorkerExit};
        let dir = tempfile::tempdir().unwrap();
        let log = write_run(dir.path(), "run_0001-aaaa", "A", None);
        let sink = RunLog::open(&log).unwrap();
        let finished = |cost| {
            let usage = Usage { cost_usd: cost, ..Usage::default() };
            EventKind::AttemptFinished { result: AttemptResult { exit: WorkerExit::Completed, usage, session: None, final_text: String::new() } }
        };
        sink.emit(Some(&"a".into()), Some(1), finished(Some(0.25))).unwrap();
        sink.emit(Some(&"a".into()), Some(2), finished(None)).unwrap();
        drop(sink);
        let rows = list_runs(dir.path(), 10).unwrap();
        assert_eq!(rows[0].cost_usd, None);
        assert_eq!(rows[0].cost_floor, Some(CostFloor { known_usd: 0.25, priced_attempts: 1, unknown_attempts: 1 }));
        assert!(runs_table(&rows).contains("at least $0.2500 (1 attempt with no cost reported)"));
    }

    #[test]
    fn a_full_id_a_unique_prefix_and_both_kinds_of_path_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_run(dir.path(), "run_0001-aaaa", "A", Some(RunOutcome::Accepted));
        write_run(dir.path(), "run_0002-bbbb", "B", None);
        assert_eq!(resolve_run(dir.path(), "run_0001-aaaa").unwrap(), a);
        assert_eq!(resolve_run(dir.path(), "run_0001").unwrap(), a);
        assert_eq!(resolve_run(Path::new("/nowhere"), a.to_str().unwrap()).unwrap(), a);
        assert_eq!(resolve_run(Path::new("/nowhere"), a.parent().unwrap().to_str().unwrap()).unwrap(), a);
    }

    #[test]
    fn an_ambiguous_or_unknown_run_is_refused_with_a_clear_message() {
        let dir = tempfile::tempdir().unwrap();
        write_run(dir.path(), "run_0001-aaaa", "A", None);
        write_run(dir.path(), "run_0001-bbbb", "B", None);
        let ambiguous = resolve_run(dir.path(), "run_0001").unwrap_err();
        assert!(ambiguous.message.contains("matches 2 runs: run_0001-aaaa, run_0001-bbbb"), "{ambiguous}");
        let unknown = resolve_run(dir.path(), "run_9").unwrap_err();
        assert!(unknown.message.contains("no run matches `run_9`"), "{unknown}");
        assert!(resolve_run(dir.path(), "").is_err());
        let missing_dir = resolve_run(&dir.path().join("none"), "run_1").unwrap_err();
        assert!(missing_dir.message.contains("no run matches"), "{missing_dir}");
    }

    #[test]
    fn a_folder_path_without_a_log_is_not_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let fault = resolve_run(dir.path(), empty.to_str().unwrap()).unwrap_err();
        assert!(fault.message.contains("has no events.jsonl"), "{fault}");
    }

    #[test]
    fn runs_are_listed_newest_first_with_their_outcome() {
        let dir = tempfile::tempdir().unwrap();
        write_run(dir.path(), "run_0001-aaaa", "Old job", Some(RunOutcome::Accepted));
        write_run(dir.path(), "run_0002-bbbb", "New job", None);
        fs::create_dir(dir.path().join("run_0003-torn")).unwrap();
        fs::write(dir.path().join("run_0003-torn").join(EVENTS_FILE), "not json\nmore\n").unwrap();
        let rows = list_runs(dir.path(), u64::MAX / 2).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["run_0003-torn", "run_0002-bbbb", "run_0001-aaaa"]);
        assert!(rows[0].outcome.starts_with("unreadable: "), "{:?}", rows[0]);
        assert_eq!(rows[1].outcome, "running");
        assert_eq!(rows[2].outcome, "accepted");
        assert_eq!(rows[2].title.as_deref(), Some("Old job"));
    }

    #[test]
    fn a_missing_runs_folder_lists_nothing() {
        assert!(list_runs(Path::new("/definitely/not/here"), 0).unwrap().is_empty());
        assert_eq!(runs_table(&[]), "no runs yet");
        assert_eq!(runs_json(&[]), json!([]));
    }

    #[test]
    fn the_table_aligns_its_columns() {
        let rows = vec![
            row("run_2", "Second", "running", "1.0s", None),
            row("run_10", "A longer title", "accepted", "1m05s", Some(0.5)),
        ];
        let expected = "\
RUN     TITLE           OUTCOME   DURATION  COST
run_2   Second          running       1.0s  cost unknown
run_10  A longer title  accepted     1m05s  $0.5000";
        assert_eq!(runs_table(&rows), expected);
    }

    #[test]
    fn a_running_run_is_timed_from_its_start() {
        let state = RunState::fold(&[nk_core::Event {
            seq: 1,
            at_ms: 1_000,
            run: "r".into(),
            phase: None,
            attempt: None,
            kind: EventKind::RunStarted { title: "T".into(), repo: None, phases: vec![], spec: nk_core::MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: false, phases: vec![] }, effort_recorded: false },
        }]);
        let row = row_from_state("r", Path::new("/l"), &state, 4_500);
        assert_eq!((row.outcome.as_str(), row.duration.as_str()), ("running", "3.5s"));
        assert_eq!(row.duration_ms, None, "a run that has not finished has no duration in JSON");
        assert_eq!(row.started_ms, Some(1_000));
    }

    #[test]
    fn json_rows_carry_exact_numbers_and_nulls_for_unknowns() {
        let dir = tempfile::tempdir().unwrap();
        let log = write_run(dir.path(), "run_0001-aaaa", "Done", Some(RunOutcome::Accepted));
        write_run(dir.path(), "run_0002-bbbb", "Going", None);
        fs::create_dir(dir.path().join("run_0003-torn")).unwrap();
        fs::write(dir.path().join("run_0003-torn").join(EVENTS_FILE), "not json\nmore\n").unwrap();
        let rows = list_runs(dir.path(), 0).unwrap();
        let value = runs_json(&rows);
        let array = value.as_array().unwrap();
        assert_eq!(array.len(), 3);

        let torn = &array[0];
        assert_eq!((torn["run"].as_str(), torn["outcome"].as_str()), (Some("run_0003-torn"), Some("unreadable")));
        assert!(torn["title"].is_null() && torn["started_ms"].is_null() && torn["duration_ms"].is_null() && torn["cost_usd"].is_null());

        let going = &array[1];
        assert_eq!(going["outcome"], "running");
        assert!(going["started_ms"].is_u64() && going["duration_ms"].is_null());

        let done = &array[2];
        assert_eq!(done["run"], "run_0001-aaaa");
        assert_eq!(done["title"], "Done");
        assert_eq!(done["outcome"], "accepted");
        assert!(done["duration_ms"].is_u64());
        assert_eq!(done["cost_usd"], 0.0, "no attempts, so the folded cost is a real zero");
        assert_eq!(done["log_path"], log.display().to_string());
        let keys: Vec<&String> = done.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 7, "{keys:?}");
    }
}
