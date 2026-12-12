//! The one cleaner of the engine: what takes a secret out of text where the text is **written**.
//!
//! Everything a run writes to its log, uploads to Nanika or says in a task's thread passes a cleaner
//! at the place where it is written (the run log's `emit`, the `nika` program's launcher), so a new
//! maker of text is not a new hole. The cleaner changes only what it is for:
//!
//! - the value of a variable the environment rule drops (by its name, or because its value is an
//!   address that carries a secret), when it has [`MIN_VALUE_LEN`] characters or more. A shorter
//!   value is too likely to be an ordinary word (a variable that holds `plan` would change every
//!   "plan"), so it is left, and the doctor names the variables concerned ([`short_value_names`]);
//! - the password of every `scheme://user:password@host` in the text, and the value of every secret
//!   query item (`?token=…`) of an address in it, **whatever their length**: the shape says what
//!   they are;
//! - nothing else. A path, a branch, a commit or an id is never altered: [`Cleaner::kind`] does not
//!   even look at the fields that hold them.
//!
//! [`Cleaner::kind`] has no catch-all arm: a new kind of event does not compile until someone has
//! said which of its fields are text.
//!
//! **Cleaned text is a type.** [`Clean`] holds text that has been through the cleaner, and only the
//! cleaner can make one ([`Cleaner::clean`], [`clean`], [`cleaned!`](crate::cleaned)). Everything
//! that sends words out (a text argument to the `nika` program, the picture of the agent's screen,
//! the loop's own notes) takes a `Clean` and nothing else, and a function that shortens text takes
//! one and gives one back, so text cannot be cut before it is cleaned and a new place that sends
//! raw text does not compile. A thing that is exact (an id, a path, a branch, a commit, a number)
//! is not text and never goes through the cleaner.
//!
//! A value can also be split across two pieces of what a worker said (two text blocks). A [`Door`]
//! remembers the end of the earlier piece, no more than the longest value is long, so a dropped
//! value that starts at the end of one piece and ends in the next does not stay in the log: the end
//! of a piece that is the start of a dropped value (four of its characters or more) is taken out,
//! and so is the start of the next piece that completes one.

use super::{Why, passwords_in, secret_query_items_in, sensitive_vars};
use crate::{
    AttemptResult, CheckSpec, Event, EventKind, FailReason, HumanAnswer, HumanAsk, MissionSpec, Named, PhaseId, PhaseOutcome,
    PhaseSpec, RunOutcome, Runtime, WorkerExit,
};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::ops::Deref;
use std::sync::{Mutex, OnceLock, PoisonError};

/// What a taken-out value is replaced with.
pub const MASK: &str = "[redacted]";
/// Fewest characters a dropped value has to be taken out of text. Shorter ones are left.
pub const MIN_VALUE_LEN: usize = 8;
/// Fewest characters of the start of a value, at the end of a piece, that are taken out.
const MIN_PARTIAL_CHARS: usize = 4;
/// Name fragments that mark a variable as holding a secret under the older, looser rule: the value
/// is taken out when it is long enough, whether or not the environment rule drops the variable.
const LOOSE_NAME_PARTS: [&str; 6] = ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"];

// ------------------------------------------------------------------- cleaned text

/// Text that has been through the cleaner.
///
/// Only the cleaner makes one: [`Cleaner::clean`], [`clean`] (for this process's own environment)
/// and the [`cleaned!`](crate::cleaned) macro, which formats and then cleans. There is no way to
/// build one from a `String`:
///
/// ```compile_fail
/// let forged = nk_core::env::Clean("a secret".to_string());
/// ```
///
/// ```compile_fail
/// let forged: nk_core::env::Clean = "a secret".into();
/// ```
///
/// It reads like the text it holds (it dereferences to `str`, and compares with `&str` and
/// `String`). The functions that shorten it ([`Clean::clip`], [`Clean::tail`], [`Clean::trimmed`],
/// [`Clean::first_line`], [`Clean::last_lines`]) take cleaned text and give cleaned text: a piece
/// of text that holds no secret holds no piece of one either, wherever it is cut. Putting pieces
/// together ([`Clean::join`]) cleans the whole again, because two clean pieces can make a secret
/// between them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Clean(String);

impl Clean {
    /// No text. Nothing to hide in it.
    pub fn empty() -> Self {
        Self(String::new())
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The text as a plain `String`. It is no longer known to be clean once it is one.
    pub fn into_string(self) -> String {
        self.0
    }

    /// At most `max` characters from the start, ending in `…` when it was cut. Whole characters.
    #[must_use]
    pub fn clip(&self, max: usize) -> Clean {
        if self.0.chars().count() <= max {
            return self.clone();
        }
        let mut cut: String = self.0.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        Clean(cut)
    }

    /// At most `max` characters from the end, starting with `…` when it was cut. Whole characters.
    #[must_use]
    pub fn tail(&self, max: usize) -> Clean {
        let count = self.0.chars().count();
        if count <= max {
            return self.clone();
        }
        let mut cut = String::from('…');
        cut.extend(self.0.chars().skip(count - max.saturating_sub(1)));
        Clean(cut)
    }

    /// The text without white space at either end.
    #[must_use]
    pub fn trimmed(&self) -> Clean {
        Clean(self.0.trim().to_string())
    }

    /// The first line, without white space at either end.
    #[must_use]
    pub fn first_line(&self) -> Clean {
        Clean(self.0.lines().next().unwrap_or("").trim().to_string())
    }

    /// The last `n` lines that are not blank, each without white space at either end, joined with
    /// `separator`. Cleaned again as a whole, because lines that were apart now meet.
    #[must_use]
    pub fn last_lines(&self, n: usize, separator: &str) -> Clean {
        let lines: Vec<&str> = self.0.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        process().clean(&lines[lines.len().saturating_sub(n)..].join(separator))
    }

    /// The parts put one after another with `separator` between them, cleaned again as a whole.
    #[must_use]
    pub fn join(parts: &[Clean], separator: &str) -> Clean {
        let strs: Vec<&str> = parts.iter().map(Clean::as_str).collect();
        process().clean(&strs.join(separator))
    }
}

impl Deref for Clean {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for Clean {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Clean {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for Clean {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for Clean {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for Clean {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl PartialEq<Clean> for &str {
    fn eq(&self, other: &Clean) -> bool {
        *self == other.0
    }
}

impl PartialEq<Clean> for String {
    fn eq(&self, other: &Clean) -> bool {
        self == &other.0
    }
}

/// The cleaner of this process's own environment, made once.
pub fn process() -> &'static Cleaner {
    static CLEANER: OnceLock<Cleaner> = OnceLock::new();
    CLEANER.get_or_init(Cleaner::for_this_process)
}

/// `text` cleaned by the cleaner of this process's own environment.
pub fn clean(text: &str) -> Clean {
    process().clean(text)
}

/// Formats like `format!` and then cleans what it made, with the cleaner of this process's own
/// environment: `cleaned!("could not post in the thread of {}: {}", task.id, fault.message)`.
#[macro_export]
macro_rules! cleaned {
    ($($arg:tt)*) => {
        $crate::env::clean(&::std::format!($($arg)*))
    };
}

// ------------------------------------------------------------------------ the cleaner

/// Takes known secret values out of text. Cheap to clone; holds only values.
#[derive(Clone, Debug, Default)]
pub struct Cleaner {
    /// Longest first, each once. Every one is a whole value to take out of text.
    values: Vec<String>,
}

impl Cleaner {
    /// A cleaner that knows the values of the variables in `vars` (name and value): every one the
    /// environment rule drops or lets through (by name, or because it holds a secret address) and
    /// every one whose name has a secret-looking word in it (`KEY`, `TOKEN`, …).
    pub fn from_vars(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        let vars: Vec<(OsString, OsString)> = vars.into_iter().collect();
        let mut values: Vec<String> = Vec::new();
        for (name, value) in &vars {
            let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else { continue };
            let upper = name.to_ascii_uppercase();
            if value.chars().count() >= MIN_VALUE_LEN && LOOSE_NAME_PARTS.iter().any(|part| upper.contains(part)) {
                values.push(value.to_string());
            }
        }
        for found in sensitive_vars(vars, Some(Runtime::Claude), &[]) {
            match found.why {
                Why::Name => {
                    if found.value.chars().count() >= MIN_VALUE_LEN {
                        values.push(found.value);
                    }
                }
                Why::Address => {
                    // The parts that can stand alone: the password, and the value of a secret query item.
                    let parts = passwords_in(&found.value).into_iter().chain(secret_query_items_in(&found.value).into_iter().map(|(_, value)| value));
                    values.extend(parts.filter(|part| part.chars().count() >= MIN_VALUE_LEN));
                    values.push(found.value);
                }
            }
        }
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        values.dedup();
        Self { values }
    }

    /// A cleaner for this process's own environment.
    pub fn for_this_process() -> Self {
        Self::from_vars(std::env::vars_os())
    }

    /// Length in bytes of the longest value this cleaner takes out (0 when it knows none).
    fn longest(&self) -> usize {
        self.values.iter().map(String::len).max().unwrap_or(0)
    }

    /// `text`, cleaned: the one way to make [`Clean`] text.
    pub fn clean(&self, text: &str) -> Clean {
        Clean(self.text(text))
    }

    /// The text with every known value replaced, the password of every address in it that holds
    /// one, and the value of every secret query item of an address in it (the last two whatever
    /// their length). Prefer [`Cleaner::clean`], whose result says it is cleaned.
    pub fn text(&self, text: &str) -> String {
        let mut out = text.to_string();
        for value in &self.values {
            if out.contains(value.as_str()) {
                out = out.replace(value.as_str(), MASK);
            }
        }
        for password in passwords_in(&out) {
            out = out.replace(&format!(":{password}@"), &format!(":{MASK}@"));
        }
        // A token that is not in nk's own environment is known by its shape.
        out = super::shapes::mask_shapes(&out);
        for (name, value) in secret_query_items_in(&out) {
            if value != MASK {
                out = out.replace(&format!("{name}={value}"), &format!("{name}={MASK}"));
            }
        }
        out
    }

    /// `event` with every text in it cleaned (see [`Cleaner::kind`]).
    pub fn event(&self, event: Event) -> Event {
        Event { kind: self.kind(event.kind), ..event }
    }

    /// Whether storing `kind` through this cleaner alters the mission it holds: true only for the
    /// start of a run whose mission text (its title, a phase's objective) or a check's command has
    /// something in it that the cleaner takes out. A run whose stored mission was altered cannot be
    /// carried on faithfully: the log no longer holds the exact words, so the run says so in its
    /// first line and a resume refuses it.
    pub fn alters_mission(&self, kind: &EventKind) -> bool {
        match kind {
            EventKind::RunStarted { spec, .. } => self.spec(spec.clone()) != *spec,
            _ => false,
        }
    }

    fn lines(&self, lines: Vec<String>) -> Vec<String> {
        lines.into_iter().map(|line| self.text(&line)).collect()
    }

    fn named(&self, named: Option<Named>) -> Option<Named> {
        named.map(|n| Named { id: n.id, name: self.text(&n.name) })
    }

    fn check(&self, check: CheckSpec) -> CheckSpec {
        CheckSpec { argv: self.lines(check.argv), ..check }
    }

    fn phase_spec(&self, phase: PhaseSpec) -> PhaseSpec {
        PhaseSpec { objective: self.text(&phase.objective), checks: phase.checks.into_iter().map(|c| self.check(c)).collect(), ..phase }
    }

    fn spec(&self, spec: MissionSpec) -> MissionSpec {
        MissionSpec { title: self.text(&spec.title), phases: spec.phases.into_iter().map(|p| self.phase_spec(p)).collect(), ..spec }
    }

    fn why(&self, why: FailReason) -> FailReason {
        match why {
            FailReason::ReviewBlocked { blockers } => FailReason::ReviewBlocked { blockers: self.lines(blockers) },
            FailReason::WorkerFailed { detail } => FailReason::WorkerFailed { detail: self.text(&detail) },
            FailReason::Rejected { by } => FailReason::Rejected { by: self.text(&by) },
            FailReason::Internal { detail } => FailReason::Internal { detail: self.text(&detail) },
            FailReason::CheckFailed { .. }
            | FailReason::ReviewUnreadable
            | FailReason::TimedOut
            | FailReason::Cancelled
            | FailReason::DependencyFailed { .. }
            | FailReason::Unchecked
            | FailReason::OverBudget { .. }
            | FailReason::NoEvidence { .. } => why,
        }
    }

    fn exit(&self, exit: WorkerExit) -> WorkerExit {
        match exit {
            WorkerExit::Crashed { exit_code, detail } => WorkerExit::Crashed { exit_code, detail: self.text(&detail) },
            WorkerExit::Completed | WorkerExit::TimedOut | WorkerExit::Cancelled => exit,
        }
    }

    /// The event's kind with every free-text field cleaned. The fields that hold a path, a branch,
    /// a commit, an id or a name the engine matches on are not touched. There is no catch-all arm:
    /// a new kind of event must say here which of its fields are text.
    pub fn kind(&self, kind: EventKind) -> EventKind {
        match kind {
            EventKind::RunStarted { title, repo, phases, spec, effort_recorded } => {
                EventKind::RunStarted { title: self.text(&title), repo, phases, spec: self.spec(spec), effort_recorded }
            }
            EventKind::RunFinished { outcome } => EventKind::RunFinished {
                outcome: match outcome {
                    RunOutcome::Failed { phase, why } => RunOutcome::Failed { phase, why: self.why(why) },
                    RunOutcome::Accepted | RunOutcome::Cancelled => outcome,
                },
            },
            EventKind::WorkspaceReady { path, branch, base_commit } => EventKind::WorkspaceReady { path, branch, base_commit },
            EventKind::PhaseStarted { kind } => EventKind::PhaseStarted { kind },
            EventKind::PhaseFinished { outcome } => EventKind::PhaseFinished {
                outcome: match outcome {
                    PhaseOutcome::Failed { why } => PhaseOutcome::Failed { why: self.why(why) },
                    PhaseOutcome::Passed => outcome,
                },
            },
            EventKind::PhaseSkipped { why } => EventKind::PhaseSkipped { why: self.why(why) },
            EventKind::AttemptStarted { runtime, model, tier, effort } => EventKind::AttemptStarted { runtime, model, tier, effort },
            EventKind::AttemptFinished { result } => EventKind::AttemptFinished {
                result: AttemptResult { exit: self.exit(result.exit), final_text: self.text(&result.final_text), ..result },
            },
            EventKind::WorkerText { text } => EventKind::WorkerText { text: self.text(&text) },
            EventKind::ToolCall { call_id, tool, summary } => EventKind::ToolCall { call_id, tool, summary: self.text(&summary) },
            EventKind::ToolResult { call_id, ok, summary } => EventKind::ToolResult { call_id, ok, summary: self.text(&summary) },
            EventKind::CheckStarted { check, argv } => EventKind::CheckStarted { check, argv: self.lines(argv) },
            EventKind::CheckFinished { check, passed, exit_code, duration_ms, output_tail, place } => {
                EventKind::CheckFinished { check, passed, exit_code, duration_ms, output_tail: self.text(&output_tail), place }
            }
            EventKind::ReviewFinished { passed, blockers, warnings, earlier, open_in_work, open_elsewhere } => EventKind::ReviewFinished {
                passed,
                blockers: self.lines(blockers),
                warnings: self.lines(warnings),
                earlier: earlier
                    .into_iter()
                    .map(|e| crate::EarlierBlocker { text: self.text(&e.text), fixed: e.fixed, why: self.text(&e.why) })
                    .collect(),
                open_in_work: self.lines(open_in_work),
                open_elsewhere: self.lines(open_elsewhere),
            },
            EventKind::ChangeRecorded { commit, files_changed, insertions, deletions } => {
                EventKind::ChangeRecorded { commit, files_changed, insertions, deletions }
            }
            EventKind::HumanAsked { ask } => EventKind::HumanAsked {
                ask: HumanAsk { ask_id: ask.ask_id, title: self.text(&ask.title), detail: self.text(&ask.detail), options: self.lines(ask.options) },
            },
            EventKind::HumanAnswered { answer } => {
                EventKind::HumanAnswered { answer: HumanAnswer { ask_id: answer.ask_id, answer: self.text(&answer.answer), by: self.text(&answer.by) } }
            }
            EventKind::CancelRequested { by } => EventKind::CancelRequested { by: self.text(&by) },
            EventKind::Note { level, message } => EventKind::Note { level, message: self.text(&message) },
            EventKind::BaselineFinished { check, passed, exit_code, duration_ms, output_tail, place } => {
                EventKind::BaselineFinished { check, passed, exit_code, duration_ms, output_tail: self.text(&output_tail), place }
            }
            EventKind::PlaceRecorded { repository, machine, base_ref, target, target_commit } => {
                EventKind::PlaceRecorded { repository: self.named(repository), machine: self.named(machine), base_ref, target, target_commit }
            }
            // Numbers and a role: no text in it.
            EventKind::ProcessStarted { pid, started, tag, role } => EventKind::ProcessStarted { pid, started, tag, role },
        }
    }
}

/// Which stream of pieces a text belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Channel {
    /// What the worker said.
    Said,
    /// What a tool printed.
    Printed,
}

/// Where a stream of pieces is kept apart from the others: one per phase, attempt and channel.
type Stream = (Option<PhaseId>, Option<u32>, Channel);

/// A [`Cleaner`] that also remembers the end of the last piece of each stream, so a value split
/// across two pieces is taken out. Share it: it is safe to use from several threads.
#[derive(Debug, Default)]
pub struct Door {
    cleaner: Cleaner,
    /// The end of the last piece of each stream, as it was given (before cleaning), at most
    /// the longest value's length minus one byte.
    tails: Mutex<HashMap<Stream, String>>,
}

impl Door {
    /// A door that cleans with `cleaner`.
    pub fn new(cleaner: Cleaner) -> Self {
        Self { cleaner, tails: Mutex::new(HashMap::new()) }
    }

    /// A door for this process's own environment.
    pub fn for_this_process() -> Self {
        Self::new(Cleaner::for_this_process())
    }

    /// The cleaner behind the door.
    pub fn cleaner(&self) -> &Cleaner {
        &self.cleaner
    }

    /// The text of a kind of event cleaned, remembering the end of what the worker said and of what
    /// a tool printed, in the phase and attempt it belongs to, so the next piece can be judged with
    /// it. Every other text is cleaned on its own (see [`Cleaner::kind`]).
    pub fn kind(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> EventKind {
        match kind {
            EventKind::WorkerText { text } => EventKind::WorkerText { text: self.piece((phase.cloned(), attempt, Channel::Said), &text) },
            EventKind::ToolResult { call_id, ok, summary } => {
                EventKind::ToolResult { call_id, ok, summary: self.piece((phase.cloned(), attempt, Channel::Printed), &summary) }
            }
            other => self.cleaner.kind(other),
        }
    }

    /// Cleans one piece of a stream. The start of the piece that finishes a value begun at the end
    /// of the earlier piece is taken out, and so is the end of this piece when it is the start of a
    /// value (four characters or more of it) that the next piece may finish.
    fn piece(&self, stream: Stream, piece: &str) -> String {
        let longest = self.cleaner.longest();
        if longest == 0 {
            return self.cleaner.text(piece);
        }
        let mut tails = self.tails.lock().unwrap_or_else(PoisonError::into_inner);
        let tail = tails.get(&stream).cloned().unwrap_or_default();
        let joined = format!("{tail}{piece}");
        let mut masked: Vec<(usize, usize)> = Vec::new();
        // A value that starts in the earlier piece and ends in this one: its part in this piece.
        for value in &self.cleaner.values {
            for (start, _) in joined.match_indices(value.as_str()) {
                let end = start + value.len();
                if start < tail.len() && end > tail.len() {
                    masked.push((0, end - tail.len()));
                }
            }
        }
        // The end of what has been said so far that is the start of a value, as far as it goes.
        let mut started = 0usize;
        for value in &self.cleaner.values {
            for (at, _) in value.char_indices().skip(MIN_PARTIAL_CHARS) {
                if joined.ends_with(&value[..at]) {
                    started = started.max(at);
                }
            }
        }
        if started > 0 {
            masked.push((piece.len().saturating_sub(started), piece.len()));
        }
        let shown = replace_ranges(piece, masked);
        let keep_from = ceil_boundary(&joined, joined.len().saturating_sub(longest.saturating_sub(1)));
        tails.insert(stream, joined[keep_from..].to_string());
        drop(tails);
        self.cleaner.text(&shown)
    }
}

/// The first char boundary of `text` at or after `at`.
fn ceil_boundary(text: &str, mut at: usize) -> usize {
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    at.min(text.len())
}

/// `text` with each byte range replaced by [`MASK`], overlapping ranges joined into one.
fn replace_ranges(text: &str, mut ranges: Vec<(usize, usize)>) -> String {
    if ranges.is_empty() {
        return text.to_string();
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (start, end) in merged {
        let (start, end) = (ceil_boundary(text, start), ceil_boundary(text, end));
        if start < at {
            continue;
        }
        out.push_str(&text[at..start]);
        out.push_str(MASK);
        at = end;
    }
    out.push_str(&text[at..]);
    out
}

/// The names of the variables the rule drops by name whose values are shorter than
/// [`MIN_VALUE_LEN`] characters, so the cleaner leaves them in text. Names only: a value is looked
/// at and never kept. Sorted, each once. A variable whose value is an address with a secret in it is
/// not listed: its whole value is taken out whatever its length.
pub fn short_value_names(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (name, value) in vars {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else { continue };
        let length = value.chars().count();
        if length > 0 && length < MIN_VALUE_LEN && super::name_matches_the_rules(name) {
            names.push(name.to_string());
        }
    }
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
#[path = "env_clean_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "env_round8_tests.rs"]
mod round8_tests;
