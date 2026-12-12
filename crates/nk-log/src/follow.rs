//! Watching a log while a run writes it.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nk_core::{CancelToken, Event, EventKind, Fault, Outcome};

use crate::log::check_next;

/// How often a follower looks at the file when there is nothing new.
const POLL: Duration = Duration::from_millis(20);

/// Follows a run's log: yields the events already there (those with `seq >= from_seq`; pass
/// 0 or 1 for all of them), then waits for new ones.
///
/// The iterator ends after it has yielded the run's `RunFinished` event, or when `cancel`
/// is cancelled while it is waiting. If the log does not exist yet it waits for it to
/// appear. A bad line or a gap in `seq` is yielded once as an `Err` and the iterator ends.
/// A half-written last line is not yielded until its newline arrives. A log whose writer
/// crashed has no `RunFinished`, so such a follower runs until cancelled.
pub fn follow(path: impl AsRef<Path>, from_seq: u64, cancel: &CancelToken) -> Follow {
    Follow {
        path: path.as_ref().to_path_buf(),
        from_seq,
        cancel: cancel.clone(),
        offset: 0,
        line_no: 0,
        previous: None,
        pending: VecDeque::new(),
        failure: None,
        finished: false,
    }
}

/// The iterator returned by [`follow`].
pub struct Follow {
    path: PathBuf,
    from_seq: u64,
    cancel: CancelToken,
    /// Bytes of the file already consumed, always at the end of a whole line.
    offset: u64,
    line_no: usize,
    /// The last event consumed, for checking the next one follows it.
    previous: Option<Event>,
    pending: VecDeque<Event>,
    failure: Option<Fault>,
    finished: bool,
}

impl Follow {
    /// Reads whatever whole lines have been added since last time into `pending`.
    fn read_new(&mut self) -> io::Result<()> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if file.metadata()?.len() < self.offset {
            self.failure = Some(Fault::invalid(format!("{} became shorter while it was being followed", self.path.display())));
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        let mut start = 0usize;
        while let Some(i) = buf[start..].iter().position(|b| *b == b'\n') {
            let line = &buf[start..start + i];
            start += i + 1;
            self.offset += (i + 1) as u64;
            self.line_no += 1;
            let event = match serde_json::from_slice::<Event>(line) {
                Ok(event) => event,
                Err(e) => {
                    self.failure = Some(Fault::invalid(format!(
                        "{}: line {} is not a valid event: {e}",
                        self.path.display(),
                        self.line_no
                    )));
                    return Ok(());
                }
            };
            if let Err(fault) = check_next(self.previous.as_ref(), &event, self.line_no, &self.path) {
                self.failure = Some(fault);
                return Ok(());
            }
            let last = matches!(event.kind, EventKind::RunFinished { .. });
            self.previous = Some(event.clone());
            if event.seq >= self.from_seq {
                self.pending.push_back(event);
            }
            if last {
                self.finished = true;
                return Ok(());
            }
        }
        Ok(())
    }
}

impl Iterator for Follow {
    type Item = Outcome<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(Ok(event));
            }
            if let Some(fault) = self.failure.take() {
                self.finished = true;
                return Some(Err(fault));
            }
            if self.finished || self.cancel.is_cancelled() {
                return None;
            }
            if let Err(e) = self.read_new() {
                self.finished = true;
                return Some(Err(Fault::io(format!("cannot read {}: {e}", self.path.display()))));
            }
            if self.pending.is_empty() && self.failure.is_none() && !self.finished {
                std::thread::sleep(POLL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{EVENTS_FILE, RunLog};
    use nk_core::{EventSink, Level, RunId, RunOutcome};
    use std::fs::OpenOptions;
    use std::io::Write as _;

    fn rid() -> RunId {
        RunId::new(1_700_000_000_000, 2)
    }

    fn note(i: usize) -> EventKind {
        EventKind::Note { level: Level::Info, message: format!("n{i}") }
    }

    fn finish() -> EventKind {
        EventKind::RunFinished { outcome: RunOutcome::Accepted }
    }

    fn seqs(items: Vec<Outcome<Event>>) -> Vec<u64> {
        items.into_iter().map(|e| e.unwrap().seq).collect()
    }

    #[test]
    fn follow_yields_existing_events_then_events_appended_by_another_thread() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        for i in 0..3 {
            log.emit(None, None, note(i)).unwrap();
        }
        let path = log.path().to_path_buf();
        let cancel = CancelToken::new();
        let got = std::thread::scope(|scope| {
            let follower = scope.spawn(|| follow(&path, 1, &cancel).collect::<Vec<_>>());
            scope.spawn(|| {
                for i in 3..8 {
                    std::thread::sleep(Duration::from_millis(15));
                    log.emit(None, None, note(i)).unwrap();
                }
                log.emit(None, None, finish()).unwrap();
            });
            follower.join().unwrap()
        });
        assert_eq!(seqs(got), (1..=9).collect::<Vec<u64>>());
    }

    #[test]
    fn follow_from_a_later_seq_skips_the_earlier_events() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        for i in 0..4 {
            log.emit(None, None, note(i)).unwrap();
        }
        log.emit(None, None, finish()).unwrap();
        let got: Vec<_> = follow(log.path(), 4, &CancelToken::new()).collect();
        assert_eq!(seqs(got), vec![4, 5]);
    }

    #[test]
    fn follow_from_beyond_the_end_of_a_finished_run_ends_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        log.emit(None, None, finish()).unwrap();
        assert_eq!(follow(log.path(), 50, &CancelToken::new()).count(), 0);
    }

    #[test]
    fn follow_stops_when_cancelled_while_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        log.emit(None, None, note(0)).unwrap();
        let cancel = CancelToken::new();
        let got = std::thread::scope(|scope| {
            let follower = scope.spawn(|| follow(log.path(), 1, &cancel).collect::<Vec<_>>());
            std::thread::sleep(Duration::from_millis(80));
            cancel.cancel();
            follower.join().unwrap()
        });
        assert_eq!(seqs(got), vec![1]);
    }

    #[test]
    fn follow_waits_for_a_log_that_does_not_exist_yet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(rid().as_str()).join(EVENTS_FILE);
        let cancel = CancelToken::new();
        let got = std::thread::scope(|scope| {
            let follower = scope.spawn(|| follow(&path, 1, &cancel).collect::<Vec<_>>());
            std::thread::sleep(Duration::from_millis(60));
            let log = RunLog::create(dir.path(), &rid()).unwrap();
            log.emit(None, None, note(0)).unwrap();
            log.emit(None, None, finish()).unwrap();
            follower.join().unwrap()
        });
        assert_eq!(seqs(got), vec![1, 2]);
    }

    #[test]
    fn follow_does_not_yield_a_half_written_line_until_it_is_finished() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        let first = log.emit(None, None, note(0)).unwrap();
        let path = log.path().to_path_buf();
        let second = Event { seq: 2, at_ms: first.at_ms, run: rid(), phase: None, attempt: None, kind: finish() };
        let line = format!("{}\n", serde_json::to_string(&second).unwrap());
        let (head, tail) = line.split_at(line.len() / 2);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(head.as_bytes()).unwrap();
        let cancel = CancelToken::new();
        let got = std::thread::scope(|scope| {
            let follower = scope.spawn(|| follow(&path, 1, &cancel).collect::<Vec<_>>());
            std::thread::sleep(Duration::from_millis(80));
            file.write_all(tail.as_bytes()).unwrap();
            follower.join().unwrap()
        });
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].as_ref().unwrap(), &second);
    }

    #[test]
    fn follow_reports_a_corrupt_line_once_after_the_good_events_and_then_ends() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        log.emit(None, None, note(0)).unwrap();
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(b"not json\n").unwrap();
        let got: Vec<_> = follow(log.path(), 1, &CancelToken::new()).collect();
        assert_eq!(got.len(), 2);
        assert!(got[0].is_ok());
        assert!(got[1].as_ref().err().unwrap().message.contains("line 2"));
    }

    #[test]
    fn follow_reports_a_gap_in_seq() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::create(dir.path(), &rid()).unwrap();
        log.emit(None, None, note(0)).unwrap();
        let skipped = Event { seq: 3, at_ms: 1, run: rid(), phase: None, attempt: None, kind: note(1) };
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        writeln!(file, "{}", serde_json::to_string(&skipped).unwrap()).unwrap();
        let got: Vec<_> = follow(log.path(), 1, &CancelToken::new()).collect();
        assert_eq!(got.len(), 2);
        assert!(got[1].as_ref().err().unwrap().message.contains("seq 3 but 2 was expected"));
    }
}
