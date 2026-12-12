//! Ending what an engine that died left running.
//!
//! Every program the engine starts for a run (an agent, a check's command) is written down in
//! the run's log twice: with its tag alone before it starts, and with all three numbers
//! (`pid`, `started`, `tag`) right after (`EventKind::ProcessStarted`). The engine that saw the
//! program end writes `AttemptFinished`, `CheckFinished` or `BaselineFinished` after it, and
//! only after it has ended what the program started (see `nk-worker` and `nk-check`). So a
//! `ProcessStarted` with no such end after it is a program that an engine that died left
//! running, or may have: [`end_leftovers`] ends it with everything proven to be its, through
//! `nk_proc::end_owned`, which acts only on a process that is proven to be that program's (its
//! number together with its start, or the tag in its environment, or a parent or session that
//! follows from those). A record whose number names another program by now ends nothing.

use nk_core::{Event, EventKind, EventSink, Level, Outcome, PhaseId, ProcessRole};

/// A program the log wrote down and never wrote an end for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenProgram {
    /// What it was for.
    pub role: ProcessRole,
    /// The phase it ran for.
    pub phase: Option<PhaseId>,
    /// The attempt it ran for; `None` for a baseline check.
    pub attempt: Option<u32>,
    /// Its process id, or 0 when only the tag was written down (it may never have started).
    pub pid: u32,
    /// When it started, as `nk_proc::Owned` has it; 0 with the pid.
    pub started: u64,
    /// The tag that everything it started carries.
    pub tag: u64,
}

/// The programs of `events` that have no end after them, oldest first. The two records of one
/// program (the tag alone, then all three numbers) are one entry that holds the later numbers.
///
/// A worker's program ends with the `AttemptFinished` of its phase and attempt; a check's with
/// the `CheckFinished` of its phase and attempt, or, for a baseline check (no attempt), the
/// `BaselineFinished` of its phase. Checks run one at a time, so a finish closes every open
/// check program of that phase and attempt.
pub fn open_programs(events: &[Event]) -> Vec<OpenProgram> {
    let mut open: Vec<OpenProgram> = Vec::new();
    for event in events {
        match &event.kind {
            EventKind::ProcessStarted { pid, started, tag, role } => {
                if let Some(known) = open.iter_mut().find(|known| known.tag == *tag) {
                    if *pid != 0 {
                        known.pid = *pid;
                        known.started = *started;
                    }
                } else {
                    open.push(OpenProgram {
                        role: *role,
                        phase: event.phase.clone(),
                        attempt: event.attempt,
                        pid: *pid,
                        started: *started,
                        tag: *tag,
                    });
                }
            }
            EventKind::AttemptFinished { .. } => {
                open.retain(|p| !(p.role == ProcessRole::Worker && p.phase == event.phase && p.attempt == event.attempt));
            }
            EventKind::CheckFinished { .. } | EventKind::BaselineFinished { .. } => {
                open.retain(|p| !(p.role == ProcessRole::Check && p.phase == event.phase && p.attempt == event.attempt));
            }
            _ => {}
        }
    }
    open
}

/// What [`end_leftovers`] found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Leftovers {
    /// How many programs the log had written down without an end.
    pub programs: usize,
    /// How many processes were sent the signal that ends them.
    pub ended: usize,
    /// How many still showed as the engine's at the last look. 0 means that nothing that could
    /// be found is left.
    pub left: usize,
    /// Whether the system's list of processes could be read every time. When it could not,
    /// only the programs themselves were ended, each while it was still the one.
    pub looked: bool,
}

impl Leftovers {
    /// What to tell a person, or `None` when the log had no program without an end.
    pub fn note(&self) -> Option<(Level, String)> {
        if self.programs == 0 {
            return None;
        }
        let found = format!("{} program(s) of an earlier start of the engine were written down with no end", self.programs);
        let mut text = if self.ended == 0 {
            format!("{found}; none was found running (it has ended, or its number names another program by now), so nothing was ended")
        } else {
            format!("{found}; ended {} process(es) they had left running", self.ended)
        };
        let mut level = if self.ended == 0 { Level::Info } else { Level::Warn };
        if self.left > 0 {
            text.push_str(&format!("; {} still show as theirs after the end", self.left));
            level = Level::Warn;
        }
        if !self.looked {
            text.push_str("; the system's list of processes could not be read, so only the programs themselves were ended and what they started may still be running");
            level = Level::Warn;
        }
        Some((level, text))
    }
}

/// Ends every program of `events` that has no end after it, with everything proven to be its.
/// Call it before anything else is done with a run that is taken up again.
pub fn end_leftovers(events: &[Event]) -> Leftovers {
    let open = open_programs(events);
    let mut found = Leftovers { programs: open.len(), looked: true, ..Leftovers::default() };
    for program in &open {
        let ended = nk_proc::end_owned(&nk_proc::Owned { pid: program.pid, started: program.started, tag: program.tag });
        found.ended += ended.ended;
        found.left += ended.left;
        found.looked &= ended.looked;
    }
    found
}

/// [`end_leftovers`], and a `Note` in the run's log that says what was found, when anything was.
/// `Err` only when the log cannot be written.
pub fn end_leftovers_and_say(events: &[Event], sink: &dyn EventSink) -> Outcome<Leftovers> {
    let found = end_leftovers(events);
    if let Some((level, message)) = found.note() {
        sink.emit(None, None, EventKind::Note { level, message })?;
    }
    Ok(found)
}
