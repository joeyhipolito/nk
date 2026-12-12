//! What an agent is asked to do about its own runs: stop one. Two questions for Nanika, and the
//! one thing a link can be told about a run whose agent can no longer see it.
//!
//! `nika run control --json` answers with [`AgentControl`]: every run of this agent that is still
//! going and that a person asked to stop. `nika run stop-seen <id>` says "I have the request".
//! Both have a short limit of their own ([`CONTROL_LIMIT`]), never the long one a posting command
//! has, because the loop asks them while a run goes on.
//!
//! Two kinds of failure are told apart. A `nika` program or a server that does not know the
//! command is [`ControlError::NotAvailable`]: the caller says so once and stops asking. Anything
//! else (no answer in time, a refused connection, any other exit status) is
//! [`ControlError::Failed`]: it means nothing about whether anyone asked for a stop.

use crate::NikaCli;
use crate::command::Arg;
use nk_core::{Fault, RunId};
use serde::Deserialize;
use std::time::Duration;

/// How long `control` and `stop_seen` may run before they are killed.
pub const CONTROL_LIMIT: Duration = Duration::from_secs(5);

/// One run a person asked to stop, as `nika run control` lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct StopAsked {
    pub run_id: String,
    /// The task the run belongs to. Absent for a run this agent can no longer see.
    #[serde(default)]
    pub task_id: Option<String>,
    /// Who asked. Absent for a run this agent can no longer see.
    #[serde(default)]
    pub by: Option<String>,
    /// That person's username when the answer was made. Absent for a run this agent can no longer see.
    #[serde(default)]
    pub by_username: Option<String>,
    /// When it was asked, in milliseconds.
    #[serde(default)]
    pub at: u64,
    /// When this agent said it has the request, if it has.
    #[serde(default)]
    pub seen_at: Option<u64>,
}

impl StopAsked {
    /// The username to say, when the answer has one. A stop for a run the agent can no longer see
    /// (its owner left the private channel, and the agent went with them) has none.
    pub fn username(&self) -> Option<&str> {
        self.by_username.as_deref().map(str::trim).filter(|name| !name.is_empty())
    }
}

/// The hold on managed work as this agent must obey it: the `hold` of `nika run control --json`.
/// An owner or an admin turns it on in Nanika; the server then gives no agent a new task, and a
/// runner (`nk serve` is one) starts no step of work for a run that is not let carry on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct HoldAsked {
    /// The number of the last change of the switch. 0 when it was never changed. Required: a `hold`
    /// with no number is a failed read, never "number 0".
    pub seq: u64,
    /// Whether managed work is held now. Required: a `hold` with no `on` is a failed read, never "off".
    pub on: bool,
    /// Who made the last change, as a member id. Absent while `seq` is 0.
    #[serde(default)]
    pub by: Option<String>,
    /// That person's username, when the answer has one.
    #[serde(default)]
    pub by_username: Option<String>,
    /// When it was changed, in milliseconds.
    #[serde(default)]
    pub at: Option<u64>,
    /// Paused runs of this agent that someone let carry on under THIS number (`Run this one`).
    #[serde(default)]
    pub carry_on: Vec<String>,
}

impl HoldAsked {
    /// The username to say, without `@`, when the answer has one.
    pub fn username(&self) -> Option<&str> {
        self.by_username.as_deref().map(|name| name.trim().trim_start_matches('@')).filter(|name| !name.is_empty())
    }
}

/// What `nika run control --json` printed: `{}` when nothing is asked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct AgentControl {
    /// Every run of this agent that is still going and has been asked to stop, oldest first.
    #[serde(default)]
    pub stops: Vec<StopAsked>,
    /// The hold on managed work. Absent when the server or the `nika` program is older than the
    /// hold (an older `nika` drops what it does not know): the caller then has no gate of its own.
    #[serde(default, deserialize_with = "hold_that_is_there")]
    pub hold: Option<HoldAsked>,
}

/// A `hold` that is present must be a whole hold: `null` is a failed read. Only a missing field (which
/// `default` gives `None`) is an older Nanika.
fn hold_that_is_there<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<HoldAsked>, D::Error> {
    HoldAsked::deserialize(from).map(Some)
}

/// Why a question about stopping did not get an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlError {
    /// This `nika` program, or the server it talks to, does not know `run control`. The caller
    /// should say so once and not ask again.
    NotAvailable(String),
    /// The question failed (no answer in time, a refused connection, any other exit status). It
    /// is not a stop and not a release.
    Failed(Fault),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAvailable(why) => write!(f, "not available: {why}"),
            Self::Failed(fault) => f.write_str(&fault.message),
        }
    }
}

/// Whether a failed call says that this `nika`, or its server, does not know the command: the
/// exit status 4 `nika` ends with when the server has no such route, or the usage error an older
/// `nika` ends with when it does not name the command.
fn says_not_available(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("exited with code 4:")
        || message.contains("unknown run command")
        || message.contains("unknown command")
        || message.contains("unrecognized subcommand")
        || message.contains("unrecognised subcommand")
        || message.contains("does not know \"run ")
}

fn answer(result: Result<String, Fault>) -> Result<String, ControlError> {
    result.map_err(|fault| if says_not_available(&fault.message) { ControlError::NotAvailable(fault.message) } else { ControlError::Failed(fault) })
}

/// Why a report about the hold did not go through. Each has the exit status `nika` ends with for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HoldError {
    /// This `nika` program, or the server it talks to, does not know the command (exit status 4,
    /// or the usage error of an older `nika`).
    NotAvailable(String),
    /// A `conflict` (exit status 6): the number moved on, the run is not running, or it is not
    /// paused. For `hold seen` it means "read the hold again".
    Conflict(String),
    /// A refusal (exit status 5): this caller may not.
    Refused(String),
    /// Anything else: no answer in time, a refused connection, any other exit status.
    Failed(Fault),
}

impl std::fmt::Display for HoldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAvailable(why) => write!(f, "not available: {why}"),
            Self::Conflict(why) | Self::Refused(why) => f.write_str(why),
            Self::Failed(fault) => f.write_str(&fault.message),
        }
    }
}

/// Sorts a failed hold command by how `nika` ended: 6 a conflict, 5 a refusal, 4 or the words of an
/// older program "not available", anything else a failure.
fn hold_answer(result: Result<String, Fault>) -> Result<String, HoldError> {
    result.map_err(|fault| {
        let message = fault.message.to_lowercase();
        if message.contains("exited with code 6:") {
            HoldError::Conflict(fault.message)
        } else if message.contains("exited with code 5:") {
            HoldError::Refused(fault.message)
        } else if says_not_available(&fault.message) || message.contains("unknown hold command") {
            HoldError::NotAvailable(fault.message)
        } else {
            HoldError::Failed(fault)
        }
    })
}

/// What [`NikaCli::end_run`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunEnd {
    /// The run was running in Nanika and is now finished there, as failed, with the reason.
    Ended,
    /// Nanika has the run as not running (or does not have it): nothing was changed.
    AlreadyOver,
}

impl NikaCli {
    /// Ends a run in Nanika as failed, with `why`, for a run whose process cannot carry it on: its events are
    /// appended with one `run_finished` right after what Nanika holds (`nika run show`, then `nika run append`),
    /// the way the link closes a run that ended, so nothing says "running" for ever and no stop stays listed.
    /// A run Nanika says is not running, or does not know, is left alone. Both calls have the control limit.
    pub fn end_run(&self, run: &RunId, why: &str) -> Result<RunEnd, Fault> {
        #[derive(Deserialize)]
        struct Shown {
            event_count: u64,
            #[serde(default)]
            state: String,
        }
        let shown = match self.launcher.run(&crate::command::run_show_args(run.as_str()), Some(CONTROL_LIMIT), None) {
            Ok(output) => output.stdout,
            Err(fault) if fault.message.to_lowercase().contains("not found") => return Ok(RunEnd::AlreadyOver),
            Err(fault) => return Err(fault),
        };
        let shown: Shown = serde_json::from_str(shown.trim()).map_err(|e| Fault::io(format!("nika run show printed something unreadable: {e}")))?;
        if shown.state != "running" {
            return Ok(RunEnd::AlreadyOver);
        }
        let outcome = nk_core::RunOutcome::Failed { phase: None, why: nk_core::FailReason::Internal { detail: why.to_string() } };
        let event = nk_core::Event { seq: shown.event_count + 1, at_ms: nk_core::now_ms(), run: run.clone(), phase: None, attempt: None, kind: nk_core::EventKind::RunFinished { outcome } };
        let line = format!("{}\n", crate::upload::event_line(&event));
        self.launcher.run_with_input(&crate::command::run_append_args(run.as_str()), Some(line.into_bytes()), Some(CONTROL_LIMIT), None).0?;
        Ok(RunEnd::Ended)
    }

    /// Says what this runner has of the hold (`nika hold seen <number> --runner NAME [--machine NAME]
    /// --active N`), with a limit of [`CONTROL_LIMIT`]: `seq` is the number it holds, `runner` its own
    /// name (made once and kept), `machine` this computer's name, `active` how many steps of the agent's
    /// work are still in progress here. A [`HoldError::Conflict`] means the number is not the current
    /// one: read the hold again.
    pub fn hold_seen(&self, seq: u64, runner: &str, machine: Option<&str>, active: u32) -> Result<(), HoldError> {
        let mut args = vec![Arg::literal("hold"), Arg::literal("seen"), Arg::number(seq), Arg::literal("--runner"), Arg::exact(runner)];
        if let Some(machine) = machine.filter(|name| !name.trim().is_empty()) {
            args.push(Arg::literal("--machine"));
            args.push(Arg::exact(machine));
        }
        args.push(Arg::literal("--active"));
        args.push(Arg::number(u64::from(active)));
        hold_answer(self.launcher.run(&args, Some(CONTROL_LIMIT), None).map(|output| output.stdout)).map(|_| ())
    }

    /// Says a run is paused: nothing of it runs and nothing of it will start (`nika run pause <id>
    /// --seq N --change N`). `seq` is the hold number it was paused under; `change` the runner's own
    /// count of reports for this run, from 1. A late report never undoes a newer one at the server.
    pub fn run_pause(&self, run: &str, seq: u64, change: u64) -> Result<(), HoldError> {
        self.pause_or_resume("pause", run, seq, change)
    }

    /// Says a run runs again (`nika run resume <id> --seq N --change N`), before anything of it starts.
    pub fn run_resume(&self, run: &str, seq: u64, change: u64) -> Result<(), HoldError> {
        self.pause_or_resume("resume", run, seq, change)
    }

    fn pause_or_resume(&self, verb: &'static str, run: &str, seq: u64, change: u64) -> Result<(), HoldError> {
        let args = [
            Arg::literal("run"),
            Arg::literal(verb),
            Arg::exact(run),
            Arg::literal("--seq"),
            Arg::number(seq),
            Arg::literal("--change"),
            Arg::number(change),
        ];
        hold_answer(self.launcher.run(&args, Some(CONTROL_LIMIT), None).map(|output| output.stdout)).map(|_| ())
    }

    /// Asks Nanika what this agent is asked to do about its runs (`nika run control --json`), with a
    /// limit of [`CONTROL_LIMIT`]. A `nika` or a server that does not know the command is
    /// [`ControlError::NotAvailable`]; every other failure is [`ControlError::Failed`].
    pub fn control(&self) -> Result<AgentControl, ControlError> {
        let args = [Arg::literal("run"), Arg::literal("control"), Arg::literal("--json")];
        let printed = answer(self.launcher.run(&args, Some(CONTROL_LIMIT), None).map(|output| output.stdout))?;
        let text = printed.trim();
        // Nothing printed is no answer: only an answer with no `hold` in it is an older Nanika.
        if text.is_empty() {
            return Err(ControlError::Failed(Fault::io("nika run control printed nothing")));
        }
        serde_json::from_str(text).map_err(|e| ControlError::Failed(Fault::io(format!("nika run control printed something unreadable: {e}"))))
    }

    /// Says that the request to stop `run` is received (`nika run stop-seen <id>`), with a limit of
    /// [`CONTROL_LIMIT`]. Exit 0 is "said", whatever it printed (for a run the agent can no longer
    /// see it prints no run).
    pub fn stop_seen(&self, run: &str) -> Result<(), ControlError> {
        let args = [Arg::literal("run"), Arg::literal("stop-seen"), Arg::exact(run)];
        answer(self.launcher.run(&args, Some(CONTROL_LIMIT), None).map(|output| output.stdout)).map(|_| ())
    }
}

impl crate::NikaLink {
    /// Tells the link that the agent can no longer see `run` in Nanika: a stop came for it with no
    /// names (its owner left the private channel, and the agent went with them). From here the
    /// run's end is sent as one batch, once, and nothing else about it is asked or sent: Nanika takes
    /// only the event that ends such a run, and answers anything else "run not found". Call it
    /// before the run is cancelled. Never blocks.
    pub fn run_unseen(&self, run: &RunId) {
        self.enqueue(crate::Job::Unseen(run.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_of_an_older_nika_and_of_an_older_server_mean_not_available() {
        assert!(says_not_available("nika run exited with code 4: crew: this server does not know \"run control\": it is older than this nika, so it cannot do that yet"));
        assert!(says_not_available("nika run exited with code 1: crew: unknown run command \"control\"; use create, append, show"));
        assert!(says_not_available("nika run exited with code 1: crew: unknown command \"run\"; run `nika help`"));
        assert!(says_not_available("error: unrecognized subcommand 'control'"));
        assert!(!says_not_available("nika run timed out"));
        assert!(!says_not_available("nika run exited with code 1: crew: cannot reach the server"));
        assert!(!says_not_available("nika run exited with code 2: crew: wait timed out"));
    }

    #[test]
    fn a_stop_with_no_names_has_no_username_and_a_named_one_has_it() {
        let nameless: AgentControl = serde_json::from_str(r#"{"stops":[{"run_id":"run_a","at":5}]}"#).unwrap_or_default();
        assert_eq!(nameless.stops[0].username(), None);
        assert_eq!((nameless.stops[0].task_id.as_deref(), nameless.stops[0].by.as_deref()), (None, None));
        let named: AgentControl =
            serde_json::from_str(r#"{"stops":[{"run_id":"run_a","task_id":"task_1","by":"mem_joan","by_username":"joan","at":5,"seen_at":6}]}"#).unwrap_or_default();
        assert_eq!(named.stops[0].username(), Some("joan"));
        assert_eq!(serde_json::from_str::<AgentControl>("{}").unwrap_or_default(), AgentControl::default());
    }
}
