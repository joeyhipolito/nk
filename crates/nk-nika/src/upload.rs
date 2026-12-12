//! Sending a run's events to the Nanika server, so the whole trace is stored there and a
//! teammate on another machine can see the timeline.
//!
//! The link's background thread owns one [`Uploader`]. It creates the run on the server
//! when it sees `RunStarted`, then sends every event in `seq` order with `nika run append`.
//! Nothing here blocks the run: the caller only queues events.
//!
//! **No event is lost, doubled or reordered.** Every event stays in memory, keyed by its
//! `seq`, until the run is done. Only the unbroken stretch that starts right after what
//! the server holds is ever sent. After any failure the uploader asks the server what it
//! holds (`nika run show`) and starts again from there, so a batch that was half stored,
//! or stored without the reply getting back, is neither lost nor sent twice, and a server
//! that holds fewer events than we thought (or more) is simply caught up with.
//!
//! **A link that joins a run part-way** (a restart: [`Uploader::catch_up`]) is given the run's
//! whole log. It does not know what Nanika holds: the process that wrote the log may have died with
//! events unsent, or with the run's end written and never sent. So the history is queued like any
//! other events and the uploader's first step is to ask the server (`nika run show`) and send from
//! there. A log that already ends is sent to its end the same way.
//!
//! **A run Nanika never heard of.** The process that wrote the log may have died before its
//! `nika run create` got through, so the server answers the first `run show` "run not found". When
//! that run is not marked unseen and the history has its `RunStarted`, the run is made once from that
//! logged start (as a new run is) and the history is then sent from its first event. If the create
//! is refused (the run exists, and this agent cannot see it) nothing is changed from before: it is
//! not tried again, and the events stay queued, retried as ever.
//!
//! When the link has a patch source, the run's change (one unified diff) is sent too, after
//! the run exists on the server: see `patch`. So is the run's place (`nika run place`): see
//! `place`.
//!
//! The events are cleaned (by the link, event by event) before they are serialised and before any
//! text is cut to fit the server's limit, so a value that crosses a cut is already gone. The
//! run's title, the one text that is an argument, is cleaned before it is cut as well.
//!
//! **A run its agent can no longer see** (a stop came for it with no names: [`Uploader::unseen`])
//! is the one exception to all of the above. Nanika takes one append for such a run, and only when
//! it newly stores the run's `run_finished`; anything else, a second sending included, is "run
//! not found", and so is `nika run show`. So nothing is sent for it until its end is queued, the
//! uploader never asks what the server holds, and it sends one batch, from the event after the
//! last one the server confirmed (the first event of the log for a run joined part-way: Nanika
//! skips what it holds) through the end, once. Exit 0 ends the upload, and so does "run not
//! found" (the run is ended or gone there; it is noted once). A stretch that does not fit one
//! batch is not sent: the notes say how many events were left, and the upload ends.

use crate::command::{Arg, run_append_args, run_create_args, run_show_args};
use crate::patch::PatchState;
use crate::place::PlaceState;
use crate::{Shared, message};
use nk_core::{Event, EventKind, Fault, RunId};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

/// The most one event may take on the wire. The server allows 128 KiB; this leaves room.
pub(crate) const EVENT_LIMIT: usize = 120_000;
/// The server takes at most 500 events and 1 MiB in one append.
const BATCH_EVENTS: usize = 500;
const BATCH_BYTES: usize = 900_000;
/// The server refuses a run title over 200 characters.
const TITLE_MAX: usize = 200;
/// How much of the title the advice in a warning repeats.
const TITLE_IN_ADVICE: usize = 40;
/// A string is never cut below this many bytes: short strings carry the event's meaning.
const CUT_FLOOR: usize = 200;
/// What the cut mark takes, so a cut string still ends up under the target.
const MARK_ROOM: usize = 80;
/// A pause grows with each failure in a row, up to this many doublings.
pub(crate) const BACKOFF_DOUBLINGS: u32 = 4;

// ------------------------------------------------------------------ event lines

/// One event as the line sent to the server. An event over [`EVENT_LIMIT`] has its longest
/// texts cut, each ending in a mark that says how much was left out. The event itself, and
/// the local log, are never changed.
pub(crate) fn event_line(event: &Event) -> String {
    event_line_within(event, EVENT_LIMIT)
}

fn event_line_within(event: &Event, limit: usize) -> String {
    let text = match serde_json::to_string(event) {
        Ok(text) => text,
        Err(e) => return stub(event, &format!("could not be written as JSON ({e})")),
    };
    if text.len() <= limit {
        return text;
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
        return stub(event, "could not be read back as JSON");
    };
    for _ in 0..64 {
        let current = value.to_string();
        if current.len() <= limit {
            return current;
        }
        if !cut_longest(&mut value, current.len() - limit) {
            break;
        }
    }
    stub(event, &format!("is {} bytes, over the server's limit", text.len()))
}

/// The length in bytes of the longest string anywhere in `value`.
fn longest(value: &Value) -> usize {
    match value {
        Value::String(s) => s.len(),
        Value::Array(items) => items.iter().map(longest).max().unwrap_or(0),
        Value::Object(fields) => fields.values().map(longest).max().unwrap_or(0),
        _ => 0,
    }
}

/// Cuts about `excess` bytes out of the longest string in `value`. False when that string
/// is already too short to be worth cutting.
fn cut_longest(value: &mut Value, excess: usize) -> bool {
    let target = longest(value);
    if target <= CUT_FLOOR + MARK_ROOM {
        return false;
    }
    cut_first_of_length(value, target, excess)
}

fn cut_first_of_length(value: &mut Value, length: usize, excess: usize) -> bool {
    match value {
        Value::String(s) if s.len() == length => {
            cut_string(s, excess);
            true
        }
        Value::Array(items) => items.iter_mut().any(|item| cut_first_of_length(item, length, excess)),
        Value::Object(fields) => fields.values_mut().any(|item| cut_first_of_length(item, length, excess)),
        _ => false,
    }
}

/// Keeps the start of `text`, drops about `excess` bytes from its end, and adds a mark.
fn cut_string(text: &mut String, excess: usize) {
    let mut keep = text.len().saturating_sub(excess + MARK_ROOM).max(CUT_FLOOR).min(text.len());
    while !text.is_char_boundary(keep) {
        keep -= 1;
    }
    let removed = text[keep..].chars().count();
    text.truncate(keep);
    text.push_str(&format!("… [cut {removed} characters to fit the server's limit]"));
}

/// What stands in for an event that cannot be sent at all: a note with the same `seq`, so
/// the numbers stay in unbroken order and the server accepts the rest.
fn stub(event: &Event, why: &str) -> String {
    let kind = serde_json::to_value(&event.kind)
        .ok()
        .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "event".to_string());
    let message = format!("event {} ({kind}) {why}, so it is not stored in Nanika; the local log has it", event.seq);
    json!({
        "seq": event.seq, "at_ms": event.at_ms, "run": event.run, "phase": event.phase,
        "attempt": event.attempt, "type": "note", "level": "warn", "message": message,
    })
    .to_string()
}

// ---------------------------------------------------------------------- uploader

/// What one try at sending ended in.
pub(crate) enum Step {
    /// Everything that can be sent has been.
    Done,
    /// Something failed; try again after the pause.
    Retry,
}

/// What is known about one run's upload.
struct RunUpload {
    title: String,
    started_ms: u64,
    thread: Option<String>,
    /// `RunStarted` was seen and the run has not been made on the server yet.
    needs_create: bool,
    /// Uploading this run is switched off (the program is too old, and so on).
    off: bool,
    /// Every event not yet known to be stored, by `seq`. Events already stored are kept too,
    /// so that a server that later turns out to hold fewer can be caught up.
    lines: BTreeMap<u64, String>,
    /// The server holds every event up to and including this `seq`.
    confirmed: u64,
    /// The lowest `seq` this process holds, minus one. Above 0 when the link joined a run
    /// part-way without being given its history.
    base: u64,
    /// The link joined this run part-way and was given its history: what Nanika holds is not
    /// known, so the first step is to ask.
    ask_first: bool,
    /// The history given to a link that joined part-way has the run's `RunStarted`, so the run can be
    /// made from it when Nanika has never heard of it.
    can_create: bool,
    /// The run was already tried once as a run Nanika never heard of: it is not tried again.
    tried_create: bool,
    /// Failed tries in a row.
    failures: u32,
    retry_at: Option<Instant>,
    finished: bool,
    /// The `seq` of the run's `RunFinished`, once it is queued.
    end_seq: Option<u64>,
    /// The run's agent can no longer see it in Nanika: only its end is sent, as one batch.
    unseen: bool,
    /// The run's change, sent as a patch when the link has a patch source.
    patch: PatchState,
    /// Where the run works, sent as `nika run place` when the run records it.
    place: PlaceState,
}

impl RunUpload {
    /// A run first seen at `seq`. The server is assumed to hold what came before.
    fn joined_at(seq: u64) -> Self {
        let before = seq.saturating_sub(1);
        Self {
            title: String::new(),
            started_ms: 0,
            thread: None,
            needs_create: false,
            off: false,
            lines: BTreeMap::new(),
            confirmed: before,
            base: before,
            ask_first: false,
            can_create: false,
            tried_create: false,
            failures: 0,
            retry_at: None,
            finished: false,
            end_seq: None,
            unseen: false,
            patch: PatchState::default(),
            place: PlaceState::default(),
        }
    }

    /// The unbroken stretch of events right after what the server holds, within one
    /// append's limits: the lines joined for standard input, how many, and the last `seq`.
    fn next_batch(&self) -> Option<(String, u64, u64)> {
        let mut expected = self.confirmed + 1;
        let (mut text, mut count) = (String::new(), 0u64);
        for (seq, line) in self.lines.range(expected..) {
            if *seq != expected || count as usize >= BATCH_EVENTS || (count > 0 && text.len() + line.len() + 1 > BATCH_BYTES) {
                break;
            }
            text.push_str(line);
            text.push('\n');
            count += 1;
            expected += 1;
        }
        (count > 0).then_some((text, count, expected - 1))
    }

    /// Events held here that the server does not have yet.
    fn unsent(&self) -> usize {
        self.lines.range(self.confirmed + 1..).count()
    }

    fn has_work(&self) -> bool {
        if self.unseen {
            return !self.off && self.end_seq.is_some();
        }
        !self.off && (self.needs_create || self.next_batch().is_some())
    }

    /// When each kind of waiting work (events, then the patch, then the place) wants to be
    /// tried again.
    fn wake_times(&self) -> [Option<Instant>; 3] {
        let events = self.has_work().then_some(self.retry_at).flatten();
        let patch = (!self.off && !self.unseen && !self.needs_create && self.patch.pending()).then(|| self.patch.retry_at()).flatten();
        let place = (!self.off && !self.unseen && !self.needs_create && self.place.pending()).then(|| self.place.retry_at()).flatten();
        [events, patch, place]
    }
}

/// Sends the events of every run the link sees. Lives on the link's background thread.
#[derive(Default)]
pub(crate) struct Uploader {
    runs: HashMap<RunId, RunUpload>,
    /// Runs the agent can no longer see, told before any of their events were pushed here.
    unseen: HashSet<RunId>,
}

impl Uploader {
    /// Takes one event. Call this after the event's messages were posted, so the run's
    /// thread is known when the run is created. Nothing is sent until [`Uploader::pump`].
    pub(crate) fn push(&mut self, shared: &Shared, event: &Event) {
        let unseen = self.unseen.contains(&event.run);
        let up = self.runs.entry(event.run.clone()).or_insert_with(|| RunUpload::joined_at(event.seq));
        up.unseen |= unseen;
        if event.seq <= up.base {
            // Events arrived out of order near the start: lower the floor to match.
            up.base = event.seq.saturating_sub(1);
            up.confirmed = up.confirmed.min(up.base);
        }
        if up.off {
            return;
        }
        if shared.patch_source.is_some() {
            up.patch.observe(event);
        }
        up.place.observe(event);
        match &event.kind {
            EventKind::RunStarted { title, .. } => {
                up.title.clone_from(title);
                up.started_ms = event.at_ms;
                up.thread = shared.thread_of(&event.run);
                up.needs_create = true;
            }
            EventKind::RunFinished { .. } => {
                up.finished = true;
                up.end_seq = Some(event.seq);
            }
            _ => {}
        }
        up.lines.insert(event.seq, event_line(event));
    }

    /// Learns that `run`'s agent can no longer see it in Nanika (a stop came for it with no names).
    /// From here only the run's end is sent, as one batch, once; see the module's notes. Events
    /// queued before this call are kept, so the batch holds everything the server may lack.
    pub(crate) fn unseen(&mut self, run: &RunId) {
        self.unseen.insert(run.clone());
        if let Some(up) = self.runs.get_mut(run) {
            up.unseen = true;
            up.ask_first = false;
            up.failures = 0;
            up.retry_at = None;
        }
    }

    /// Learns a run's whole log, for a run the link joins part-way (`nk resume`, or a run `nk serve`
    /// carries on): `history` is every event the log has now, cleaned, in order. Nanika is **not**
    /// assumed to hold any of it: the process that wrote the log may have died with events unsent, or
    /// with the run's end written and never sent. The events are queued like any others and the
    /// uploader's first step is to ask the server what it holds and send from there (for a run its
    /// agent can no longer see, which cannot be asked, the one batch starts at the log's first
    /// event). They also tell the run's place what happened before the link came: the workspace's
    /// base commit and the place the run wrote down, so the place is sent once, with all of it, and
    /// again when the run writes it down once more. The run's logged start is kept too: when Nanika
    /// answers that it never heard of the run, the run is made once from it. Call it before the
    /// first event of the resumed run is pushed.
    pub(crate) fn catch_up(&mut self, history: &[Event], patches: bool) {
        let Some(first) = history.first() else { return };
        let unseen = self.unseen.contains(&first.run);
        let up = self.runs.entry(first.run.clone()).or_insert_with(|| RunUpload::joined_at(1));
        up.unseen |= unseen;
        up.ask_first = !up.unseen;
        for event in history {
            if patches {
                up.patch.observe(event);
            }
            up.place.observe(event);
            match &event.kind {
                EventKind::RunStarted { title, .. } if !up.needs_create => {
                    up.title.clone_from(title);
                    up.started_ms = event.at_ms;
                    up.can_create = true;
                }
                EventKind::RunFinished { .. } => {
                    up.finished = true;
                    up.end_seq = Some(event.seq);
                }
                _ => {}
            }
            up.lines.insert(event.seq, event_line(event));
        }
    }

    /// Sends what can be sent now, for every run that is not waiting out a pause.
    pub(crate) fn pump(&mut self, shared: &Shared) {
        let ids: Vec<RunId> = self.runs.keys().cloned().collect();
        for id in ids {
            if let Some(up) = self.runs.get_mut(&id) {
                advance(shared, &id, up, false);
            }
        }
    }

    /// How long until a pause ends and a failed upload should be tried again, if one is
    /// waiting. `None` means nothing is waiting, so the thread can sleep until a job comes.
    pub(crate) fn next_wake(&self) -> Option<Duration> {
        let now = Instant::now();
        self.runs.values().flat_map(RunUpload::wake_times).flatten().map(|at| at.saturating_duration_since(now)).min()
    }

    /// Sends everything that is left, trying again (after the pause) up to the configured
    /// number of times when Nanika cannot be reached. A run that is done and fully stored is
    /// forgotten. What could not be sent is named in a warning.
    pub(crate) fn finish(&mut self, shared: &Shared) {
        let ids: Vec<RunId> = self.runs.keys().cloned().collect();
        for id in ids {
            let Some(up) = self.runs.get_mut(&id) else { continue };
            let mut tries = 0;
            let mut gave_up = false;
            while matches!(advance(shared, &id, up, true), Step::Retry) {
                tries += 1;
                if tries >= shared.upload_tries {
                    gave_up = true;
                    break;
                }
                std::thread::sleep(shared.upload_pause);
            }
            let left = up.unsent();
            if !up.off && left > 0 && !(up.unseen && up.end_seq.is_none()) {
                let reason = if gave_up {
                    format!("Nanika could not be reached ({})", shared.last_error_text())
                } else {
                    "some events never arrived from the run".to_string()
                };
                shared.warn(format!(
                    "uploaded {} of {} events of {id}: {reason}. The local log has them all. {}",
                    up.lines.len() - left,
                    up.lines.len(),
                    how_to_send_later(shared, &id, up)
                ));
            }
            if !up.off && !up.unseen && up.patch.pending() {
                shared.warn(up.patch.unsent_warning(&id));
            }
            if !up.off && !up.unseen && up.place.pending() {
                shared.warn(up.place.unsent_warning(&id));
            }
            if up.off || (up.finished && left == 0 && !up.patch.pending() && !up.place.pending()) {
                self.runs.remove(&id);
            }
        }
    }
}

/// The advice in a warning about events that were not sent: the commands that finish the
/// job later. A run that was never made on the server has to be made first.
fn how_to_send_later(shared: &Shared, id: &RunId, up: &RunUpload) -> String {
    let append = format!("`nk watch {id} --json | nika run append {id}`");
    if up.needs_create {
        let title = message::clipped(&up.title, TITLE_IN_ADVICE);
        format!("To send them later, make the run with `nika run create --id {id} --title {:?} --channel {}`, then run {append}.", title.as_str(), shared.channel)
    } else {
        format!("To send them later, run {append}.")
    }
}

/// One go at sending a run's pending work: its events, then (once the run exists on the
/// server) its patch and its place. With `force`, a pause that has not ended is ignored. A run its
/// agent can no longer see has neither a patch nor a place sent: Nanika would answer "run not found".
fn advance(shared: &Shared, id: &RunId, up: &mut RunUpload, force: bool) -> Step {
    let events = advance_events(shared, id, up, force);
    if up.off || up.needs_create || up.unseen {
        return events;
    }
    let patch = up.patch.advance(shared, id, force);
    let place = up.place.advance(shared, id, force);
    if [&events, &patch, &place].iter().any(|step| matches!(step, Step::Retry)) { Step::Retry } else { Step::Done }
}

/// Make the run if needed, then send batches of events until nothing is left or something
/// fails.
fn advance_events(shared: &Shared, id: &RunId, up: &mut RunUpload, force: bool) -> Step {
    if up.off {
        return Step::Done;
    }
    if !force && up.retry_at.is_some_and(|at| Instant::now() < at) {
        return Step::Retry;
    }
    up.retry_at = None;
    if up.unseen && !up.needs_create {
        return advance_unseen(shared, id, up);
    }
    if up.ask_first {
        // A run joined part-way: what Nanika holds is not known. Ask, and send from there.
        match held_by_server(shared, id) {
            Ok(held) => {
                up.confirmed = held;
                up.ask_first = false;
                up.failures = 0;
            }
            Err(fault) if up.can_create && !up.tried_create && is_run_not_found(&fault) => match make_unknown_run(shared, id, up, fault) {
                Ok(()) => {}
                Err(step) => return step,
            },
            Err(fault) => return failed(shared, up, fault, false),
        }
    }
    if up.needs_create {
        match shared.call(&create_args(shared, id, up), None) {
            Ok(_) => {
                up.needs_create = false;
                up.failures = 0;
            }
            Err(fault) => return failed(shared, up, fault, true),
        }
    }
    while let Some((text, count, last)) = up.next_batch() {
        match shared.call(&run_append_args(id.as_str()), Some(text.into_bytes())) {
            Ok(printed) => {
                up.failures = 0;
                up.confirmed = last;
                if reply_disagrees(&printed, count)
                    && let Ok(held) = held_by_server(shared, id)
                {
                    // The server's own count of what it stored is not what we sent: ask it,
                    // and if it holds less than we sent, go round again after a pause.
                    up.confirmed = held;
                    if held < last {
                        return failed(shared, up, Fault::io("the server holds fewer events than were just sent to it"), false);
                    }
                }
            }
            Err(fault) => {
                match held_by_server(shared, id) {
                    Ok(held) if held < up.base => {
                        switch_off(shared, up, format!("the server holds only {held} events of {id} and this process only has events from number {}", up.base + 1));
                        return Step::Done;
                    }
                    Ok(held) => up.confirmed = held,
                    Err(_) => {}
                }
                return failed(shared, up, fault, false);
            }
        }
    }
    Step::Done
}

/// The arguments of `nika run create` for a run, from the title and start kept for it.
fn create_args(shared: &Shared, id: &RunId, up: &RunUpload) -> Vec<Arg> {
    // Cleaned before it is cut: the title is words, and the one text here that is an argument.
    let title = message::clipped(&up.title, TITLE_MAX);
    let thread = up.thread.clone().or_else(|| shared.thread_of(id));
    run_create_args(id.as_str(), &title, up.started_ms, shared.task.as_deref(), Some(&shared.channel), thread.as_deref())
}

/// True when a failure is Nanika saying it does not know the run.
fn is_run_not_found(fault: &Fault) -> bool {
    fault.message.to_lowercase().contains("run not found")
}

/// A run joined part-way that Nanika answered "run not found" to: make it once, from its logged
/// start, and go on to send its history from the first event. `Ok` when the run was made. `Err`
/// carries what to do instead: a create refused because the run exists (this agent cannot see it) is
/// not tried again and changes nothing from before (`asked`, the "not found" answer, is handled as it
/// always was: the events stay queued and are retried after a pause); an outage on the create is
/// handled as an outage, and it is tried again later.
fn make_unknown_run(shared: &Shared, id: &RunId, up: &mut RunUpload, asked: Fault) -> Result<(), Step> {
    up.tried_create = true;
    match shared.call(&create_args(shared, id, up), None) {
        Ok(_) => {
            // Nanika holds nothing of it: the whole history goes, from its first event.
            up.confirmed = 0;
            up.ask_first = false;
            up.failures = 0;
            Ok(())
        }
        Err(fault) => {
            let text = fault.message.to_lowercase();
            let refused = ["conflict", "exist", "already", "forbidden", "denied"].iter().any(|word| text.contains(word));
            if refused {
                Err(failed(shared, up, asked, false))
            } else {
                // Not an answer about the run: the create itself could not be made. Try it again later.
                up.tried_create = false;
                Err(failed(shared, up, fault, false))
            }
        }
    }
}

/// The end of a run its agent can no longer see: one batch, from the event after the last one the
/// server confirmed through the run's end, sent once. Nothing is sent before the end is queued, and
/// the server is never asked what it holds (it answers "run not found" to that too).
fn advance_unseen(shared: &Shared, id: &RunId, up: &mut RunUpload) -> Step {
    let Some(end) = up.end_seq else { return Step::Done };
    let first = up.confirmed + 1;
    if end < first {
        end_unseen(up);
        return Step::Done;
    }
    let wanted = usize::try_from(end - up.confirmed).unwrap_or(usize::MAX);
    let (mut text, mut count) = (String::new(), 0usize);
    for (seq, line) in up.lines.range(first..=end) {
        if *seq != first + count as u64 {
            break;
        }
        text.push_str(line);
        text.push('\n');
        count += 1;
    }
    if count != wanted || count > BATCH_EVENTS || text.len() > BATCH_BYTES {
        shared.warn(format!(
            "the stop for {id} came with no names, so Nanika takes only the run's end, in one batch (at most {BATCH_EVENTS} events and {} KB): {wanted} events were left unsent. The local log has them all.",
            BATCH_BYTES / 1000
        ));
        end_unseen(up);
        return Step::Done;
    }
    match shared.call(&run_append_args(id.as_str()), Some(text.into_bytes())) {
        Ok(_) => {
            end_unseen(up);
            Step::Done
        }
        Err(fault) if fault.message.to_lowercase().contains("run not found") => {
            shared.warn(format!("Nanika says the run {id} is not found: it is ended or gone there, so the upload of its end stops"));
            end_unseen(up);
            Step::Done
        }
        Err(fault) => failed(shared, up, fault, false),
    }
}

/// The upload of a run its agent can no longer see is over: nothing more is sent for it.
fn end_unseen(up: &mut RunUpload) {
    up.off = true;
    up.lines.clear();
}

/// What `nika run append` prints when it succeeds.
#[derive(Deserialize)]
struct Appended {
    appended: u64,
    skipped: u64,
}

/// True when the printed summary is readable and does not add up to the events sent.
/// An unreadable reply is taken as success: the program exits 0 only after the server took
/// every batch.
fn reply_disagrees(printed: &str, sent: u64) -> bool {
    serde_json::from_str::<Appended>(printed.trim()).is_ok_and(|a| a.appended + a.skipped != sent)
}

/// How many events the server says it holds for the run (`nika run show`).
fn held_by_server(shared: &Shared, id: &RunId) -> Result<u64, Fault> {
    #[derive(Deserialize)]
    struct Shown {
        event_count: u64,
    }
    let printed = shared.call(&run_show_args(id.as_str()), None)?;
    serde_json::from_str::<Shown>(printed.trim()).map(|s| s.event_count).map_err(|e| Fault::io(format!("nika run show printed something unreadable: {e}")))
}

/// Decides what a failure means: something to switch the run's upload off for, or an
/// outage to wait out. Never raises.
fn failed(shared: &Shared, up: &mut RunUpload, fault: Fault, creating: bool) -> Step {
    let text = fault.message.to_lowercase();
    if text.contains("unknown command \"run\"") || text.contains("unknown run command") {
        switch_off(shared, up, "this `nika` program has no `run` commands (it is too old)".to_string());
        return Step::Done;
    }
    if text.starts_with("cannot start") {
        switch_off(shared, up, fault.message);
        return Step::Done;
    }
    if creating && text.contains("conflict") {
        switch_off(shared, up, "Nanika already has a run with this id that belongs to someone else".to_string());
        return Step::Done;
    }
    up.failures += 1;
    let doublings = (up.failures - 1).min(BACKOFF_DOUBLINGS);
    up.retry_at = Some(Instant::now() + shared.upload_pause.saturating_mul(1 << doublings));
    shared.remember(&fault);
    Step::Retry
}

/// Stops uploading this run and says why, once.
fn switch_off(shared: &Shared, up: &mut RunUpload, why: String) {
    up.off = true;
    up.lines.clear();
    shared.warn(format!("the run's events are not uploaded to Nanika: {why}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::PhaseId;

    fn text_event(seq: u64, text: String) -> Event {
        Event { seq, at_ms: 7, run: RunId::from("run_u"), phase: Some(PhaseId::from("build")), attempt: Some(1), kind: EventKind::WorkerText { text } }
    }

    #[test]
    fn a_small_event_is_sent_exactly_as_the_log_writes_it() {
        let event = text_event(4, "hello".into());
        assert_eq!(event_line(&event), serde_json::to_string(&event).unwrap_or_default());
    }

    #[test]
    fn an_oversized_event_has_its_long_text_cut_with_a_mark_and_keeps_its_numbers() {
        let event = text_event(9, "é".repeat(300_000));
        let line = event_line(&event);
        assert!(line.len() <= EVENT_LIMIT, "{} bytes", line.len());
        let value: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        assert_eq!(value["seq"], 9);
        assert_eq!(value["type"], "worker_text");
        assert_eq!(value["run"], "run_u");
        let text = value["text"].as_str().unwrap_or("");
        assert!(text.starts_with("éé"), "the start is kept");
        assert!(text.contains("[cut "), "the cut is marked");
        assert!(text.ends_with("to fit the server's limit]"), "the mark ends the text");
    }

    #[test]
    fn cutting_text_leaves_the_numbers_the_server_reads_untouched() {
        let usage = nk_core::Usage { cost_usd: Some(0.5), ..nk_core::Usage::default() };
        let result = nk_core::AttemptResult { exit: nk_core::WorkerExit::Completed, usage, session: None, final_text: "x".repeat(100_000) };
        let mut event = text_event(2, String::new());
        event.kind = EventKind::AttemptFinished { result };
        let line = event_line_within(&event, 30_000);
        assert!(line.len() <= 30_000, "{}", line.len());
        let value: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        assert_eq!(value["result"]["usage"]["cost_usd"], 0.5, "the cost the server adds up is untouched");
    }

    #[test]
    fn an_event_that_cannot_be_cut_small_enough_becomes_a_note_with_the_same_seq() {
        let spec = nk_core::MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        let phases = (0..400).map(|i| PhaseId::from(format!("p{i}").as_str())).collect();
        let event = Event { seq: 5, at_ms: 1, run: RunId::from("run_u"), phase: None, attempt: None, kind: EventKind::RunStarted { title: "t".into(), repo: None, phases, spec, effort_recorded: false } };
        let line = event_line_within(&event, 500);
        let value: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        assert_eq!(value["seq"], 5);
        assert_eq!(value["type"], "note");
        assert!(value["message"].as_str().unwrap_or("").contains("run_started"), "{line}");
    }

    #[test]
    fn a_batch_is_the_unbroken_stretch_after_what_the_server_holds() {
        let mut up = RunUpload::joined_at(1);
        for seq in [1, 2, 3, 5, 6] {
            up.lines.insert(seq, format!("e{seq}"));
        }
        assert_eq!(up.next_batch(), Some(("e1\ne2\ne3\n".to_string(), 3, 3)));
        up.confirmed = 3;
        assert_eq!(up.next_batch(), None, "4 is missing, so 5 and 6 wait");
        assert_eq!(up.unsent(), 2);
    }

    #[test]
    fn a_batch_stops_at_500_events() {
        let mut up = RunUpload::joined_at(1);
        for seq in 1..=1200u64 {
            up.lines.insert(seq, "x".to_string());
        }
        assert_eq!(up.next_batch().map(|b| (b.1, b.2)), Some((500, 500)));
    }

    #[test]
    fn a_batch_stops_before_one_mebibyte() {
        let mut up = RunUpload::joined_at(1);
        for seq in 1..=20u64 {
            up.lines.insert(seq, "y".repeat(100_000));
        }
        let (text, count, last) = up.next_batch().unwrap_or_default();
        assert!(text.len() <= BATCH_BYTES + 1, "{}", text.len());
        assert_eq!((count, last), (8, 8));
    }

    #[test]
    fn the_reply_is_checked_only_when_it_can_be_read() {
        assert!(!reply_disagrees(r#"{"run":"r","appended":3,"skipped":2,"batches":1}"#, 5));
        assert!(reply_disagrees(r#"{"run":"r","appended":3,"skipped":0,"batches":1}"#, 5));
        assert!(!reply_disagrees("{}", 5));
        assert!(!reply_disagrees("", 5));
    }

    #[test]
    fn catching_up_queues_the_whole_log_and_does_not_assume_nika_holds_any_of_it() {
        let mut uploader = Uploader::default();
        let history: Vec<Event> = (1..=4).map(|seq| text_event(seq, "old".into())).collect();
        uploader.catch_up(&history, false);
        let up = uploader.runs.get(&RunId::from("run_u")).unwrap_or_else(|| panic!("the run is known"));
        assert_eq!((up.base, up.confirmed, up.lines.len(), up.needs_create, up.ask_first), (0, 0, 4, false, true));
        assert!(!up.can_create, "a history with no logged start cannot make the run");
        assert!(up.has_work(), "the first step is to ask Nanika, and to send from there");
        uploader.catch_up(&[], false);
        assert_eq!(uploader.runs.len(), 1, "an empty history changes nothing");
    }

    #[test]
    fn a_history_with_the_logged_start_keeps_its_title_so_the_run_can_be_made_when_nika_never_heard_of_it() {
        let mut uploader = Uploader::default();
        let spec = nk_core::MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        let start = Event { seq: 1, at_ms: 42, run: RunId::from("run_u"), phase: None, attempt: None, kind: EventKind::RunStarted { title: "Add the parser".into(), repo: None, phases: vec![], spec, effort_recorded: false } };
        uploader.catch_up(&[start, text_event(2, "old".into())], false);
        let up = uploader.runs.get(&RunId::from("run_u")).unwrap_or_else(|| panic!("the run is known"));
        assert_eq!((up.can_create, up.tried_create, up.needs_create, up.title.as_str(), up.started_ms), (true, false, false, "Add the parser", 42));
    }

    #[test]
    fn a_history_that_ends_is_a_finished_run_with_its_end_queued() {
        let mut uploader = Uploader::default();
        let mut history: Vec<Event> = (1..=2).map(|seq| text_event(seq, "old".into())).collect();
        history.push(Event {
            seq: 3,
            at_ms: 9,
            run: RunId::from("run_u"),
            phase: None,
            attempt: None,
            kind: EventKind::RunFinished { outcome: nk_core::RunOutcome::Cancelled },
        });
        uploader.catch_up(&history, false);
        let up = uploader.runs.get(&RunId::from("run_u")).unwrap_or_else(|| panic!("the run is known"));
        assert_eq!((up.finished, up.end_seq), (true, Some(3)));
    }

    #[test]
    fn a_run_told_unseen_before_its_events_come_is_unseen_from_its_first_event_and_has_work_only_once_its_end_is_queued() {
        let mut uploader = Uploader::default();
        uploader.unseen(&RunId::from("run_u"));
        assert!(uploader.runs.is_empty(), "nothing is made for a run that has no events yet");
        let up = uploader.runs.entry(RunId::from("run_u")).or_insert_with(|| RunUpload::joined_at(1));
        up.unseen = true;
        up.lines.insert(1, "e1".to_string());
        assert!(!up.has_work(), "nothing is sent while the end is not queued");
        up.end_seq = Some(1);
        assert!(up.has_work());
    }
}
