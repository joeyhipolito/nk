//! Writing and reading the log file.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nk_core::env::Door;
use nk_core::{Event, EventKind, EventSink, Fault, Outcome, PhaseId, Reporter, RunId, now_ms};

/// The name of the log file inside a run's folder.
pub const EVENTS_FILE: &str = "events.jsonl";
/// The name of the lock file next to the log. It stays on disk; the lock itself is held
/// by the operating system and goes away when the writer exits, even by crashing.
pub const LOCK_FILE: &str = "events.lock";
/// The field the first line of a log carries (`"mission_altered":true`) when the cleaner changed
/// the mission text or a check as it stored them: the log then does not hold the exact mission, and
/// a run cannot be carried on from it. The engine, which depends on no other crate of the engine than
/// `nk-core`, reads the field by this name (see `nk-engine`'s `altered.rs`). A reader that reads the
/// log as events ignores the field, like any field it does not know.
pub const MISSION_ALTERED_FIELD: &str = "mission_altered";

/// The mutable part of a log: the open file and where the next event goes.
struct Inner {
    file: File,
    next_seq: u64,
    /// Bytes of good, complete lines in the file. A failed write is cut back to this.
    len: u64,
    last_at_ms: u64,
    /// Set when a failed write could not be undone. Nothing more is written after that.
    broken: bool,
}

/// The one writer of a run's log.
///
/// It assigns `seq` (1, 2, 3 with no gaps) and `at_ms` to each event, appends the event as
/// one line, flushes it to disk, and only then tells the reporters. It is safe to share
/// between threads. Only one `RunLog` can exist for a run at a time, in any process.
///
/// **Every text in every event is cleaned where it is written.** The log passes each event
/// through the engine's one cleaner (`nk_core::env::Door`) before it is numbered, stored and shown
/// to the reporters, so a dropped value, the password of an address or a secret query value never
/// reaches the file, Nanika or a terminal whoever made the text (a worker, a check, git's own words,
/// the engine). A path, a branch, a commit or an id is never altered.
///
/// **A mission that was changed by the cleaner says so.** When the start of the run holds, in its
/// mission text or in a check's command, something the cleaner takes out, the stored mission is not
/// the exact one, and the run's first line carries `"mission_altered":true`
/// ([`MISSION_ALTERED_FIELD`]) so that a resume can refuse it instead of carrying on with words that
/// are not the person's.
pub struct RunLog {
    run: RunId,
    path: PathBuf,
    inner: Mutex<Inner>,
    reporters: Mutex<Vec<Arc<dyn Reporter>>>,
    torn_bytes_dropped: usize,
    /// What cleans each event before it is written: this process's own environment, unless a
    /// caller gave another with [`RunLog::with_door`].
    door: Door,
    /// Held for as long as the log lives; dropping it releases the writer lock.
    _lock: File,
}

impl Drop for RunLog {
    /// Lets go of the writer lock now, not when the last copy of the lock file's descriptor is
    /// closed. The lock belongs to the open file description, and a program that another thread
    /// of this process is starting holds a copy of it from the fork until it has finished
    /// starting, which can take seconds for a program the system has not seen before. Closing
    /// the file alone would leave the log looking written for that long after its writer was gone.
    fn drop(&mut self) {
        let _ = self._lock.unlock();
    }
}

impl RunLog {
    /// Starts the log of a new run at `<runs_dir>/<run>/events.jsonl`.
    ///
    /// Creates `runs_dir` if needed. Fails with `Invalid` when the run id is not a plain
    /// folder name or the run already exists (use [`RunLog::open`] to continue one). **The
    /// folder of a run that never began is taken up**: it exists, its events file is missing,
    /// empty, or holds no whole line, and nobody holds its lock (a start cut off between the
    /// folder and the first event). Anything else is "already exists".
    pub fn create(runs_dir: impl AsRef<Path>, run: &RunId) -> Outcome<RunLog> {
        check_run_id(run)?;
        let runs_dir = runs_dir.as_ref();
        fs::create_dir_all(runs_dir).map_err(|e| io_fault("create the runs folder", runs_dir, &e))?;
        let dir = runs_dir.join(run.as_str());
        let exists = || Fault::invalid(format!("run {run} already exists at {}", dir.display()));
        let taken_up = match fs::create_dir(&dir) {
            Ok(()) => false,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => true,
            Err(e) => return Err(io_fault("create the run folder", &dir, &e)),
        };
        // A folder that is there: only the folder of a run that never began is taken up (below). Another writer
        // holding the lock means the run is alive.
        let lock = match acquire_lock(&dir) {
            Ok(lock) => lock,
            Err(_) if taken_up => return Err(exists()),
            Err(fault) => return Err(fault),
        };
        let path = dir.join(EVENTS_FILE);
        let mut options = OpenOptions::new();
        options.append(true);
        if taken_up {
            // The loop names a run before the engine makes its log, so a start that was cut off leaves the folder
            // with its events file missing, empty, or holding no whole line. Anything with an event in it is a run
            // that began, and is refused as it always was.
            let began = match fs::read(&path) {
                Ok(bytes) => scan(&bytes, &path).map_or(true, |found| !found.events.is_empty()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(io_fault("read the run log", &path, &e)),
            };
            if began {
                return Err(exists());
            }
            options.create(true);
        } else {
            options.create_new(true);
        }
        let file = options.open(&path).map_err(|e| io_fault("create the run log", &path, &e))?;
        if taken_up {
            file.set_len(0).and_then(|()| file.sync_data()).map_err(|e| io_fault("clear the cut-off start of", &path, &e))?;
        }
        // Make the new file's directory entry durable, not only its contents.
        File::open(&dir).and_then(|d| d.sync_all()).map_err(|e| io_fault("sync the run folder", &dir, &e))?;
        Ok(RunLog {
            run: run.clone(),
            path,
            inner: Mutex::new(Inner { file, next_seq: 1, len: 0, last_at_ms: 0, broken: false }),
            reporters: Mutex::new(Vec::new()),
            torn_bytes_dropped: 0,
            door: Door::for_this_process(),
            _lock: lock,
        })
    }

    /// Continues an existing run: `path` is its `events.jsonl`.
    ///
    /// Takes the writer lock, checks the whole log, and carries on numbering after the last
    /// event. A torn final line (a crash in the middle of a write) is cut off, so the file is
    /// clean again; [`RunLog::torn_bytes_dropped`] says how much. Any other damage is a
    /// `Invalid` fault and nothing is changed. A second writer is refused with `Invalid`.
    pub fn open(path: impl AsRef<Path>) -> Outcome<RunLog> {
        let path = path.as_ref().to_path_buf();
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        if !path.is_file() {
            return Err(Fault::invalid(format!("no run log at {}", path.display())));
        }
        let lock = acquire_lock(&dir)?;
        let bytes = fs::read(&path).map_err(|e| io_fault("read the run log", &path, &e))?;
        let scan = scan(&bytes, &path)?;
        let mut file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(|e| io_fault("open the run log for writing", &path, &e))?;
        let mut len = scan.good_len as u64;
        if scan.torn_bytes > 0 {
            file.set_len(len).and_then(|()| file.sync_data()).map_err(|e| io_fault("cut off the torn line in", &path, &e))?;
        }
        if scan.needs_newline {
            file.write_all(b"\n").and_then(|()| file.sync_data()).map_err(|e| io_fault("finish the last line of", &path, &e))?;
            len += 1;
        }
        let run = match scan.events.first() {
            Some(first) => first.run.clone(),
            None => {
                let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                RunId::from(name)
            }
        };
        Ok(RunLog {
            run,
            path,
            inner: Mutex::new(Inner {
                file,
                next_seq: scan.events.last().map_or(1, |e| e.seq + 1),
                len,
                last_at_ms: scan.events.last().map_or(0, |e| e.at_ms),
                broken: false,
            }),
            reporters: Mutex::new(Vec::new()),
            torn_bytes_dropped: scan.torn_bytes,
            door: Door::for_this_process(),
            _lock: lock,
        })
    }

    /// The same log, cleaning with `door` instead of the one made from this process's own
    /// environment. For a caller that knows better, and for tests, which cannot change the
    /// environment of the process they run in.
    #[must_use]
    pub fn with_door(mut self, door: Door) -> Self {
        self.door = door;
        self
    }

    /// The run this log belongs to.
    pub fn run_id(&self) -> &RunId {
        &self.run
    }

    /// The path of the `events.jsonl` file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How many bytes of a torn final line [`RunLog::open`] cut off. Zero for a clean log
    /// and for a log made by [`RunLog::create`].
    pub fn torn_bytes_dropped(&self) -> usize {
        self.torn_bytes_dropped
    }

    /// Adds a reporter. From now on it is told about every event after the event is on disk.
    ///
    /// Reporters are called one at a time, in the order added and in `seq` order, while the
    /// log is held. They must be quick and must not emit into the same log. A reporter that
    /// panics is skipped for that event and the run carries on.
    pub fn add_reporter(&self, reporter: Arc<dyn Reporter>) {
        lock(&self.reporters).push(reporter);
    }

    fn deliver(&self, event: &Event) {
        let reporters: Vec<Arc<dyn Reporter>> = lock(&self.reporters).clone();
        for reporter in reporters {
            // A reporter must never break the run; its panic is the price of its own bug.
            let _ = catch_unwind(AssertUnwindSafe(|| reporter.on_event(event)));
        }
    }
}

impl EventSink for RunLog {
    /// Appends one event: cleans its texts, assigns the next `seq` and a non-decreasing `at_ms`,
    /// writes the line, syncs it to disk, tells the reporters, and returns the event (as it was
    /// written, cleaned). If the write fails the file is put back as it was, `seq` is not used up,
    /// and a `Fault` is returned. The start of a run whose mission the cleaner altered is written
    /// with `"mission_altered":true` in its line.
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut inner = lock(&self.inner);
        if inner.broken {
            return Err(Fault::internal(format!(
                "run log {} is unusable after a failed write that could not be undone",
                self.path.display()
            )));
        }
        // Whether storing the mission changes it is asked of the event as it was given, before it
        // is cleaned.
        let altered = self.door.cleaner().alters_mission(&kind);
        // Cleaned here, where the event is written, and under the lock, so the pieces of a stream
        // are judged in the order they are numbered.
        let kind = self.door.kind(phase, attempt, kind);
        let event = Event {
            seq: inner.next_seq,
            at_ms: now_ms().max(inner.last_at_ms),
            run: self.run.clone(),
            phase: phase.cloned(),
            attempt,
            kind,
        };
        let mut line = encode(&event, altered).map_err(|e| Fault::internal(format!("cannot encode event {}: {e}", event.seq)))?;
        line.push(b'\n');
        let written = inner.file.write_all(&line).and_then(|()| inner.file.sync_data());
        if let Err(e) = written {
            let undone = inner.file.set_len(inner.len).is_ok();
            if !undone {
                inner.broken = true;
            }
            return Err(io_fault("append to the run log", &self.path, &e));
        }
        inner.next_seq += 1;
        inner.len += line.len() as u64;
        inner.last_at_ms = event.at_ms;
        self.deliver(&event);
        Ok(event)
    }
}

/// The event as one JSON line, with `"mission_altered":true` added when the cleaner altered the
/// mission it holds.
fn encode(event: &Event, altered: bool) -> Result<Vec<u8>, serde_json::Error> {
    if !altered {
        return serde_json::to_vec(event);
    }
    let mut value = serde_json::to_value(event)?;
    if let Some(fields) = value.as_object_mut() {
        fields.insert(MISSION_ALTERED_FIELD.to_string(), serde_json::Value::Bool(true));
    }
    serde_json::to_vec(&value)
}

/// Reads every event of a log.
///
/// A torn final line (no newline and not a whole event, which is what a crash in the
/// middle of a write leaves) is ignored. Any other bad line, an event from another run,
/// or a `seq` that is not exactly 1, 2, 3… is a loud `Invalid` fault naming the line.
/// Does not take the writer lock, so it is safe to call while a run is being written.
pub fn read_events(path: impl AsRef<Path>) -> Outcome<Vec<Event>> {
    let path = path.as_ref();
    let bytes = fs::read(path).map_err(|e| io_fault("read the run log", path, &e))?;
    scan(&bytes, path).map(|s| s.events)
}

// ------------------------------------------------------------------ internals

/// What a pass over a log's bytes found.
struct Scan {
    events: Vec<Event>,
    /// Bytes up to the end of the last good line (not counting a missing final newline).
    good_len: usize,
    /// Bytes of a torn final line that follow `good_len`.
    torn_bytes: usize,
    /// The last event is whole but its newline never landed.
    needs_newline: bool,
}

fn scan(bytes: &[u8], source: &Path) -> Outcome<Scan> {
    let mut events: Vec<Event> = Vec::new();
    let mut pos = 0usize;
    let mut line_no = 0usize;
    let mut needs_newline = false;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        let (line, terminated) = match rest.iter().position(|b| *b == b'\n') {
            Some(i) => (&rest[..i], true),
            None => (rest, false),
        };
        line_no += 1;
        match serde_json::from_slice::<Event>(line) {
            Ok(event) => {
                check_next(events.last(), &event, line_no, source)?;
                events.push(event);
                pos += line.len() + usize::from(terminated);
                needs_newline = !terminated;
            }
            Err(_) if !terminated => {
                return Ok(Scan { events, good_len: pos, torn_bytes: rest.len(), needs_newline: false });
            }
            Err(e) => {
                return Err(Fault::invalid(format!("{}: line {line_no} is not a valid event: {e}", source.display())));
            }
        }
    }
    Ok(Scan { events, good_len: pos, torn_bytes: 0, needs_newline })
}

/// Checks that `event` follows `previous` exactly: next `seq`, same run.
pub(crate) fn check_next(previous: Option<&Event>, event: &Event, line_no: usize, source: &Path) -> Outcome<()> {
    let expected = previous.map_or(1, |p| p.seq + 1);
    if event.seq != expected {
        return Err(Fault::invalid(format!(
            "{}: line {line_no} has seq {} but {expected} was expected (the log has a gap or is out of order)",
            source.display(),
            event.seq
        )));
    }
    if let Some(p) = previous
        && p.run != event.run
    {
        return Err(Fault::invalid(format!(
            "{}: line {line_no} belongs to run {} but earlier lines belong to run {}",
            source.display(),
            event.run,
            p.run
        )));
    }
    Ok(())
}

fn acquire_lock(dir: &Path) -> Outcome<File> {
    let lock_path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| io_fault("open the lock file", &lock_path, &e))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(Fault::invalid(format!("the run log in {} already has a writer", dir.display())))
        }
        Err(TryLockError::Error(e)) => Err(io_fault("lock", &lock_path, &e)),
    }
}

/// A run id becomes a folder name, so it must not be able to name anything else.
fn check_run_id(run: &RunId) -> Outcome<()> {
    let id = run.as_str();
    let plain = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if plain { Ok(()) } else { Err(Fault::invalid(format!("run id {id:?} is not a plain folder name"))) }
}

fn io_fault(what: &str, path: &Path, error: &io::Error) -> Fault {
    Fault::io(format!("cannot {what} {}: {error}", path.display()))
}

/// Locks a mutex, carrying on if another thread panicked while holding it. Our state is
/// only updated after a write succeeds, so it is consistent even then.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod release_tests;
#[cfg(test)]
mod take_up_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::Level;

    fn rid() -> RunId {
        RunId::new(1_700_000_000_000, 1)
    }

    fn note(i: usize) -> EventKind {
        EventKind::Note { level: Level::Info, message: format!("n{i}") }
    }

    fn emit_notes(log: &RunLog, count: usize) {
        for i in 0..count {
            log.emit(None, None, note(i)).unwrap();
        }
    }

    fn append_raw(path: &Path, text: &str) {
        let mut f = OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    /// A log with three events, closed, and the path to it.
    fn three_event_log(dir: &Path) -> PathBuf {
        let log = RunLog::create(dir, &rid()).unwrap();
        emit_notes(&log, 3);
        log.path().to_path_buf()
    }

    #[test]
    fn emit_writes_one_json_line_per_event_with_gapless_seq() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        let phase = PhaseId::from("build");
        let first = log.emit(Some(&phase), Some(1), note(0)).unwrap();
        let second = log.emit(None, None, note(1)).unwrap();
        assert_eq!((first.seq, second.seq), (1, 2));
        assert_eq!(first.phase, Some(phase));
        assert_eq!(first.attempt, Some(1));
        assert_eq!(first.run, rid());
        let expected = dir.path().join(rid().as_str()).join(EVENTS_FILE);
        assert_eq!(log.path(), expected);
        let text = fs::read_to_string(&expected).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.ends_with('\n'));
        assert_eq!(read_events(&expected).unwrap(), vec![first, second]);
    }

    #[test]
    fn timestamps_never_go_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        emit_notes(&log, 200);
        let events = read_events(log.path()).unwrap();
        assert!(events.windows(2).all(|w| w[0].at_ms <= w[1].at_ms));
    }

    #[test]
    fn concurrent_emits_keep_seq_gapless() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| emit_notes(&log, 50));
            }
        });
        let events = read_events(log.path()).unwrap();
        assert_eq!(events.len(), 400);
        let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=400).collect::<Vec<u64>>());
    }

    #[test]
    fn reopen_continues_the_sequence_after_the_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        let log = RunLog::open(&path).unwrap();
        assert_eq!(log.run_id(), &rid());
        assert_eq!(log.torn_bytes_dropped(), 0);
        let next = log.emit(None, None, note(9)).unwrap();
        assert_eq!(next.seq, 4);
        let events = read_events(&path).unwrap();
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn reopening_a_log_with_no_events_starts_at_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = RunLog::create(dir.path(), &rid()).unwrap().path().to_path_buf();
        let log = RunLog::open(&path).unwrap();
        assert_eq!(log.run_id(), &rid());
        assert_eq!(log.emit(None, None, note(0)).unwrap().seq, 1);
    }

    #[test]
    fn a_second_writer_on_the_same_run_is_refused_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        let path = log.path().to_path_buf();
        let refused = RunLog::open(&path).err().unwrap();
        assert_eq!(refused.kind, nk_core::FaultKind::Invalid);
        assert!(refused.message.contains("already has a writer"), "{refused}");
        // The refused open must not have damaged anything.
        log.emit(None, None, note(0)).unwrap();
        drop(log);
        assert!(RunLog::open(&path).is_ok());
    }

    #[test]
    fn creating_a_run_that_already_exists_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let first = RunLog::create(dir.path(), &rid()).unwrap();
        emit_notes(&first, 1);
        drop(first);
        let refused = RunLog::create(dir.path(), &rid()).err().unwrap();
        assert_eq!(refused.kind, nk_core::FaultKind::Invalid);
        assert_eq!(read_events(dir.path().join(rid().as_str()).join(EVENTS_FILE)).unwrap().len(), 1);
    }

    #[test]
    fn run_ids_that_could_escape_the_runs_folder_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["", "..", "a/b", "../x", "a b", "x\\y"] {
            let refused = RunLog::create(dir.path(), &RunId::from(bad)).err().unwrap();
            assert_eq!(refused.kind, nk_core::FaultKind::Invalid, "{bad:?}");
        }
    }

    #[test]
    fn opening_a_missing_log_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let refused = RunLog::open(dir.path().join("nope").join(EVENTS_FILE)).err().unwrap();
        assert_eq!(refused.kind, nk_core::FaultKind::Invalid);
    }

    #[test]
    fn a_torn_final_line_is_ignored_when_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        append_raw(&path, "{\"seq\":4,\"at_ms\":1,\"run\":\"run_x\",\"ph");
        let events = read_events(&path).unwrap();
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn a_torn_final_line_is_cut_off_when_reopening_for_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        let torn = "{\"seq\":4,\"at_ms\":1,\"run\":\"run_x\",\"ph";
        append_raw(&path, torn);
        let log = RunLog::open(&path).unwrap();
        assert_eq!(log.torn_bytes_dropped(), torn.len());
        assert_eq!(log.emit(None, None, note(3)).unwrap().seq, 4);
        drop(log);
        // The file is clean: strict reading finds four whole events and no torn tail.
        let bytes = fs::read(&path).unwrap();
        let strict = scan(&bytes, &path).unwrap();
        assert_eq!((strict.events.len(), strict.torn_bytes), (4, 0));
    }

    #[test]
    fn a_whole_final_event_missing_only_its_newline_is_kept_and_finished() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        let mut text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        text.pop();
        fs::write(&path, &text).unwrap();
        assert_eq!(read_events(&path).unwrap().len(), 3);
        let log = RunLog::open(&path).unwrap();
        assert_eq!(log.torn_bytes_dropped(), 0);
        assert_eq!(log.emit(None, None, note(3)).unwrap().seq, 4);
        drop(log);
        assert_eq!(read_events(&path).unwrap().len(), 4);
    }

    #[test]
    fn a_bad_line_in_the_middle_fails_loudly_and_names_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        let text = fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines[1] = "this is not json";
        fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        let err = read_events(&path).err().unwrap();
        assert_eq!(err.kind, nk_core::FaultKind::Invalid);
        assert!(err.message.contains("line 2"), "{err}");
        assert!(RunLog::open(&path).is_err());
    }

    #[test]
    fn a_bad_final_line_that_has_its_newline_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        append_raw(&path, "garbage\n");
        let err = read_events(&path).err().unwrap();
        assert!(err.message.contains("line 4"), "{err}");
    }

    #[test]
    fn a_blank_line_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        append_raw(&path, "\n");
        assert!(read_events(&path).is_err());
    }

    #[test]
    fn a_gap_in_seq_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        let text = fs::read_to_string(&path).unwrap();
        let without_second: Vec<&str> = text.lines().enumerate().filter(|(i, _)| *i != 1).map(|(_, l)| l).collect();
        fs::write(&path, format!("{}\n", without_second.join("\n"))).unwrap();
        let err = read_events(&path).err().unwrap();
        assert!(err.message.contains("seq 3 but 2 was expected"), "{err}");
    }

    #[test]
    fn a_log_that_does_not_start_at_one_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        let text = fs::read_to_string(&path).unwrap();
        let tail: Vec<&str> = text.lines().skip(1).collect();
        fs::write(&path, format!("{}\n", tail.join("\n"))).unwrap();
        let err = read_events(&path).err().unwrap();
        assert!(err.message.contains("seq 2 but 1 was expected"), "{err}");
    }

    #[test]
    fn an_event_from_another_run_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let path = three_event_log(dir.path());
        let other = Event {
            seq: 4,
            at_ms: 1,
            run: RunId::from("run_other"),
            phase: None,
            attempt: None,
            kind: note(4),
        };
        append_raw(&path, &format!("{}\n", serde_json::to_string(&other).unwrap()));
        let err = read_events(&path).err().unwrap();
        assert!(err.message.contains("belongs to run run_other"), "{err}");
    }

    struct Recording {
        tag: &'static str,
        seen: Arc<Mutex<Vec<(&'static str, u64, usize)>>>,
        path: PathBuf,
    }

    impl Reporter for Recording {
        fn on_event(&self, event: &Event) {
            // What the reporter can already read from disk at the moment it is told.
            let on_disk = read_events(&self.path).map(|e| e.len()).unwrap_or(0);
            lock(&self.seen).push((self.tag, event.seq, on_disk));
        }
    }

    struct Panicking;

    impl Reporter for Panicking {
        fn on_event(&self, _event: &Event) {
            panic!("reporter bug");
        }
    }

    #[test]
    fn reporters_are_told_after_the_event_is_on_disk_and_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        for tag in ["a", "b"] {
            log.add_reporter(Arc::new(Recording { tag, seen: Arc::clone(&seen), path: log.path().to_path_buf() }));
        }
        emit_notes(&log, 2);
        assert_eq!(*lock(&seen), vec![("a", 1, 1), ("b", 1, 1), ("a", 2, 2), ("b", 2, 2)]);
    }

    #[test]
    fn a_panicking_reporter_does_not_break_the_run_or_the_other_reporters() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        log.add_reporter(Arc::new(Panicking));
        log.add_reporter(Arc::new(Recording { tag: "after", seen: Arc::clone(&seen), path: log.path().to_path_buf() }));
        let first = log.emit(None, None, note(0));
        let second = log.emit(None, None, note(1));
        assert_eq!((first.unwrap().seq, second.unwrap().seq), (1, 2));
        assert_eq!(lock(&seen).len(), 2);
        assert_eq!(read_events(log.path()).unwrap().len(), 2);
    }
}

/// Round 7: what the log cleans where it writes (see `door_tests.rs`).
#[cfg(test)]
#[path = "door_tests.rs"]
mod door_tests;

/// Round 8: a mission the cleaner altered says so in the run's first line (see `altered_tests.rs`).
#[cfg(test)]
#[path = "altered_tests.rs"]
mod altered_tests;
