//! `nk runs --in-motion`: the runs on this Mac that are going on now, whichever `nk` started them.
//!
//! A run is in motion when its log has a start and no end and its writer lock (`events.lock`) is held
//! by a live process. A log that has a start and no end and no holder is a run whose process died (it
//! is not listed; `nk resume` is for it). This only reads: it never takes a lock a run needs. Who holds
//! the lock is asked of the system (`lsof`, which lists the processes that have the file open and says
//! nothing of their command lines); the log is the only program that opens `events.lock`.

use crate::fmt;
use crate::runs::run_ids;
use nk_core::{Fault, Outcome};
use nk_log::{EVENTS_FILE, LOCK_FILE, RunState, read_events};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One run that is going on now.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MotionRow {
    pub id: String,
    pub title: Option<String>,
    pub repository: Option<PathBuf>,
    pub started_ms: Option<u64>,
    /// How long it has gone on, when its start is known.
    pub running_ms: Option<u64>,
    /// The process that holds the run's lock.
    pub holder: u32,
    pub log_path: PathBuf,
}

/// Says, for lock files, which process has each one open (see [`lsof_holders`]). The keys are real paths.
pub(crate) type Holders<'a> = &'a dyn Fn(&[PathBuf]) -> Outcome<HashMap<PathBuf, u32>>;

/// The runs in `runs_dir` that have started, have not ended and whose lock is held, oldest first.
pub(crate) fn in_motion(runs_dir: &Path, now_ms: u64, holders: Holders<'_>) -> Outcome<Vec<MotionRow>> {
    // A log that has no end yet. A log that cannot be read is not a run in motion (`nk runs` shows it).
    let mut open: Vec<(String, PathBuf, RunState)> = Vec::new();
    for id in run_ids(runs_dir)? {
        let log = runs_dir.join(&id).join(EVENTS_FILE);
        let Ok(events) = read_events(&log) else { continue };
        let state = RunState::fold(&events);
        if state.started_at_ms.is_some() && state.outcome.is_none() {
            open.push((id, log, state));
        }
    }
    let locks: Vec<PathBuf> = open.iter().map(|(_, log, _)| log.with_file_name(LOCK_FILE)).filter(|lock| lock.is_file()).collect();
    if locks.is_empty() {
        return Ok(Vec::new());
    }
    let held = holders(&locks)?;
    let mut rows = Vec::new();
    for (id, log, state) in open {
        let lock = log.with_file_name(LOCK_FILE);
        let key = lock.canonicalize().unwrap_or(lock);
        let Some(&holder) = held.get(&key) else { continue };
        rows.push(MotionRow {
            id,
            title: state.title.clone(),
            repository: state.repo.clone(),
            started_ms: state.started_at_ms,
            running_ms: state.started_at_ms.map(|start| now_ms.saturating_sub(start)),
            holder,
            log_path: log,
        });
    }
    Ok(rows)
}

/// For each of `files`, the process that has it open, asked of `lsof` (`-F pn`: process ids and file
/// names, nothing else). The keys are the files' real paths. A file nobody has open is not in the map.
pub(crate) fn lsof_holders(files: &[PathBuf]) -> Outcome<HashMap<PathBuf, u32>> {
    // Every process that has each file open, in the order `lsof` gave them. A process that only looks at the lock (a resume, a
    // status check, `HeldLock::try_take`) has the file open for a moment; the one that holds it is the one whose process id the
    // file says (`pick_holder`).
    let mut open_by: HashMap<PathBuf, Vec<u32>> = HashMap::new();
    for chunk in files.chunks(100) {
        let program = if Path::new("/usr/sbin/lsof").is_file() { "/usr/sbin/lsof" } else { "lsof" };
        let output = Command::new(program)
            .args(["-F", "pn", "--"])
            .args(chunk)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| Fault::io(format!("cannot ask who holds a run's lock (the lsof program would not start: {e})")))?;
        // lsof exits 1 when none of the files is open: that is an answer, not a failure.
        if !output.status.success() && output.status.code() != Some(1) {
            return Err(Fault::io(format!("lsof failed ({}) when asked who holds a run's lock", output.status)));
        }
        let mut pid: Option<u32> = None;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some(number) = line.strip_prefix('p') {
                pid = number.parse().ok();
            } else if let (Some(name), Some(pid)) = (line.strip_prefix('n'), pid) {
                let path = PathBuf::from(name);
                let pids = open_by.entry(path.canonicalize().unwrap_or(path)).or_default();
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
        }
    }
    Ok(open_by.into_iter().filter_map(|(path, pids)| Some((path.clone(), pick_holder(&pids, nk_proc::HeldLock::holder(&path))?))).collect())
}

/// Which of the processes that have a lock file open holds it: the one whose process id the lock file names (the holder writes its own
/// id there when it takes the lock) when that process is among them, else the first. `None` when nobody has it open.
pub(crate) fn pick_holder(open: &[u32], written: Option<u32>) -> Option<u32> {
    written.filter(|pid| open.contains(pid)).or_else(|| open.first().copied())
}

/// The `nk runs --in-motion` table.
pub(crate) fn motion_table(rows: &[MotionRow]) -> String {
    if rows.is_empty() {
        return "no runs in motion".to_string();
    }
    let mut cells: Vec<[String; 5]> = vec![["RUN".into(), "TITLE".into(), "REPOSITORY".into(), "FOR".into(), "PROCESS".into()]];
    for row in rows {
        cells.push([
            row.id.clone(),
            fmt::clip(row.title.as_deref().unwrap_or("-"), 40),
            row.repository.as_ref().map_or_else(|| "-".to_string(), |repo| repo.display().to_string()),
            row.running_ms.map_or_else(|| "-".to_string(), fmt::duration),
            row.holder.to_string(),
        ]);
    }
    let width = |column: usize| cells.iter().map(|r| r[column].chars().count()).max().unwrap_or(0);
    let (w_id, w_title, w_repo, w_for) = (width(0), width(1), width(2), width(3));
    cells
        .iter()
        .map(|r| format!("{:<w_id$}  {:<w_title$}  {:<w_repo$}  {:>w_for$}  {}", r[0], r[1], r[2], r[3], r[4]).trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `nk runs --in-motion --json` array: `{run, title, repository, started_ms, running_ms, process, log_path}` per run.
/// Unknown values are `null`.
pub(crate) fn motion_json(rows: &[MotionRow]) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| {
                json!({
                    "run": r.id,
                    "title": r.title,
                    "repository": r.repository.as_ref().map(|repo| repo.display().to_string()),
                    "started_ms": r.started_ms,
                    "running_ms": r.running_ms,
                    "process": r.holder,
                    "log_path": r.log_path.display().to_string(),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{EventKind, EventSink, MissionSpec, RunId, RunOutcome};
    use nk_log::RunLog;
    use std::io::{BufRead, BufReader};

    fn start(runs: &Path, id: &str, title: &str, repo: &str, finish: bool) -> RunLog {
        let log = RunLog::create(runs, &RunId::from(id)).unwrap();
        let spec = MissionSpec { title: title.into(), repo: Some(repo.into()), base: None, allow_unchecked: false, phases: vec![] };
        log.emit(None, None, EventKind::RunStarted { title: title.into(), repo: Some(repo.into()), phases: vec![], spec, effort_recorded: false }).unwrap();
        if finish {
            log.emit(None, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }).unwrap();
        }
        log
    }

    /// A process of its own that holds the lock file of a run, as a hand-started `nk run` would. It says `held` when it does.
    fn hold_lock_in_another_process(lock: &Path) -> std::process::Child {
        let mut child = Command::new("perl")
            .args(["-e", r#"use Fcntl ":flock"; open(my $f, ">>", $ARGV[0]) or die; flock($f, LOCK_EX) or die; $| = 1; print "held\n"; sleep 120;"#])
            .arg(lock)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut said = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut said).unwrap();
        assert_eq!(said.trim(), "held");
        child
    }

    #[test]
    fn drain_and_in_motion_in_motion_shows_a_hand_started_run_and_the_loops_run_and_not_a_run_whose_process_died_or_one_that_ended() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path();
        // The loop's run: its lock is held by this process (the loop is a process of `nk serve`).
        let _loops = start(runs, "run_0001-loop", "The loop's run", "/repos/a", false);
        // A hand-started `nk run`: another process holds the lock.
        let hand_dir = runs.join("run_0002-hand");
        {
            // The log is written by a process that is gone by now (the lock is released when it is dropped here)...
            let _written = start(runs, "run_0002-hand", "Started by hand", "/repos/b", false);
        }
        // ...and the lock is held by the live process that still runs it.
        let mut hand = hold_lock_in_another_process(&hand_dir.join(LOCK_FILE));
        // A run whose process died: a start, no end, nobody holds the lock.
        drop(start(runs, "run_0003-died", "Died", "/repos/c", false));
        // A run that ended, whose lock this process still has open.
        let _ended = start(runs, "run_0004-ended", "Ended", "/repos/d", true);

        let rows = in_motion(runs, nk_core::now_ms() + 5_000, &lsof_holders).unwrap();
        let _ = hand.kill();
        let _ = hand.wait();

        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["run_0001-loop", "run_0002-hand"], "the live ones, and not the dead or the ended: {rows:?}");
        assert_eq!(rows[0].holder, std::process::id(), "the loop's run is held by this process");
        assert_ne!(rows[1].holder, std::process::id(), "the hand-started run is held by another process");
        assert_eq!(rows[1].repository.as_deref(), Some(Path::new("/repos/b")));
        assert_eq!(rows[1].title.as_deref(), Some("Started by hand"));
        assert!(rows[1].running_ms.is_some_and(|ms| ms >= 5_000));
        // The tables and the JSON say the same.
        let table = motion_table(&rows);
        assert!(table.contains("run_0002-hand") && table.contains("/repos/b") && table.contains(&rows[1].holder.to_string()), "{table}");
        let json = motion_json(&rows);
        assert_eq!(json[1]["run"], "run_0002-hand");
        assert_eq!(json[1]["process"], rows[1].holder);
        assert_eq!(json[0]["repository"], "/repos/a");
        // It read: the lock of a live run was never taken, so the holder still has it.
        assert!(nk_proc::HeldLock::try_take(&runs.join("run_0001-loop").join(LOCK_FILE)).unwrap().is_none(), "the lock is still held by its run");
    }

    #[test]
    fn drain_and_in_motion_the_holder_is_the_process_the_lock_file_names_and_not_one_that_merely_has_the_file_open() {
        assert_eq!(pick_holder(&[10, 20], Some(20)), Some(20), "the process the file names, though it is not the first");
        assert_eq!(pick_holder(&[10, 20], Some(30)), Some(10), "a name that is not among them is not believed: the first");
        assert_eq!(pick_holder(&[10, 20], None), Some(10));
        assert_eq!(pick_holder(&[], Some(1)), None);
        // For real: another process holds the lock and its id is in the file (as `HeldLock` writes it); this process only has the
        // file open, with a lower process id than the holder's.
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("events.lock");
        let mut holder = hold_lock_in_another_process(&lock);
        std::fs::write(&lock, format!("{}\n", holder.id())).unwrap();
        let _only_looking = std::fs::File::open(&lock).unwrap();
        let found = lsof_holders(std::slice::from_ref(&lock));
        let _ = holder.kill();
        let _ = holder.wait();
        let found = found.unwrap();
        assert_eq!(found.get(&lock.canonicalize().unwrap()), Some(&holder.id()), "the holder, not the process that only looks");
    }

    #[test]
    fn drain_and_in_motion_with_no_run_in_motion_the_table_says_so_and_the_json_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        drop(start(dir.path(), "run_0001-died", "Died", "/r", false));
        let rows = in_motion(dir.path(), 0, &lsof_holders).unwrap();
        assert!(rows.is_empty());
        assert_eq!(motion_table(&rows), "no runs in motion");
        assert_eq!(motion_json(&rows), json!([]));
        assert!(in_motion(Path::new("/definitely/not/here"), 0, &lsof_holders).unwrap().is_empty());
    }
}
