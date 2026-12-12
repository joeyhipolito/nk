//! A worker that could not start is the runtime's fault, not the model's.
//!
//! Run `run_01a1e72c72b7-00b0bf00`: every attempt of a Codex phase died within seconds with no
//! tokens spent, and the ladder climbed work, think, apex on the same dead runtime. A stronger model
//! cannot start a program that does not start. When an attempt ends before the worker produced
//! anything (no text, no tool call, no tokens), the phase stops there and asks once, and the answers
//! are: move the rest of the run to the other runtime (when that one is there), try the same worker
//! once more on the same tier, or stop. Without a person to ask the phase fails at once.

use super::{Chosen, Run};
use crate::ask::{STOP, TRY_AGAIN, not_started_title, runtime_name, runtime_of_answer, use_workers};
use nk_core::{AttemptResult, EventKind, EventSink, FailReason, Level, Outcome, PhaseId, Runtime, WorkerExit};
use std::sync::atomic::{AtomicBool, Ordering};

/// The longest first line of a reason, in characters.
const LINE_LIMIT: usize = 300;

/// The sink a worker is given: it passes everything on and remembers whether the worker said or did
/// anything (text, a tool call, a tool's result). A worker that did none of these and spent nothing
/// did not start.
pub(super) struct Watched<'a> {
    pub inner: &'a dyn EventSink,
    pub spoke: AtomicBool,
}

impl EventSink for Watched<'_> {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<nk_core::Event> {
        if matches!(kind, EventKind::WorkerText { .. } | EventKind::ToolCall { .. } | EventKind::ToolResult { .. }) {
            self.spoke.store(true, Ordering::SeqCst);
        }
        self.inner.emit(phase, attempt, kind)
    }
}

/// What a person's answer (or the lack of one) means for a phase whose worker could not start.
pub(super) enum NotStartedAnswer {
    /// Start a worker again, on the same tier (the runtime may have been switched).
    Go,
    /// No gate, or the gate failed: nobody can be asked.
    NoGate,
    /// The phase ends with this reason.
    End(FailReason),
}

/// The first line of `text` that says something, cut to what a question can carry.
pub(super) fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("the worker ended with no message");
    if line.chars().count() <= LINE_LIMIT {
        return line.to_string();
    }
    let kept: String = line.chars().take(LINE_LIMIT).collect();
    format!("{kept}…")
}

/// Whether the program's own words say the session it was asked to resume was not found. Claude Code 2.1.328 prints
/// `No conversation found with session ID: <id>` (in its result's `errors` and on stderr), which the worker keeps in the
/// crash's detail.
pub(super) fn session_is_gone(detail: &str) -> bool {
    detail.to_lowercase().contains("no conversation found")
}

/// What a crashed worker said about why, or nothing.
pub(super) fn crash_detail(exit: &WorkerExit) -> &str {
    match exit {
        WorkerExit::Crashed { detail, .. } => detail,
        _ => "",
    }
}

/// The question's detail: why, what it means, and what each answer does.
fn detail(line: &str, phase: &PhaseId, runtime: Runtime, options: &[String]) -> String {
    let name = runtime_name(runtime);
    let mut answers: Vec<String> = Vec::new();
    for option in options {
        answers.push(match runtime_of_answer(option) {
            Some(to) => format!(
                "`{option}` moves this phase and every phase after it to {} workers, whatever the plan said",
                runtime_name(to)
            ),
            None if option == TRY_AGAIN => format!("`{TRY_AGAIN}` starts the {name} worker once more on the same tier"),
            None => format!("`{option}` ends the phase"),
        });
    }
    format!(
        "{line}\n\nThe worker produced nothing (no text, no tool call, no tokens), so a stronger model could not do better: \
         phase `{phase}` waits here, and no tier was climbed. {}.",
        answers.join("; ")
    )
}

impl Run<'_> {
    /// The runtime a phase runs on now: the one a person moved the run to, else the phase's own, else the default.
    pub(super) fn runtime_of(&self, phase: &nk_core::PhaseSpec) -> Runtime {
        self.runtime_override.unwrap_or_else(|| phase.runtime.unwrap_or(self.parts.policy.default_runtime))
    }

    /// Whether an attempt ended before its worker produced anything: it crashed (a timeout may only have needed more
    /// time, and a cancel is a person's), it said and did nothing, its result holds no text and no tokens, and it
    /// reported no money spent.
    pub(super) fn started_nothing(&self, result: &AttemptResult) -> bool {
        let used = &result.usage;
        matches!(result.exit, WorkerExit::Crashed { .. })
            && !self.spoke
            && result.final_text.trim().is_empty()
            && used.input_tokens == 0
            && used.output_tokens == 0
            && used.cache_read_tokens == 0
            && used.cache_write_tokens == 0
            && used.cost_usd.is_none_or(|cost| cost <= 0.0)
    }

    /// Puts the question for a worker of `runtime` that could not start (`line` is the first line of why) and carries the
    /// answer out.
    pub(super) fn ask_not_started(&mut self, phase: &PhaseId, runtime: Runtime, line: &str) -> Outcome<NotStartedAnswer> {
        let other = match runtime {
            Runtime::Claude => Runtime::Codex,
            Runtime::Codex => Runtime::Claude,
        };
        let mut options: Vec<String> = Vec::new();
        if self.parts.policy.installed.contains(&other) {
            options.push(use_workers(other).to_string());
        }
        options.extend([TRY_AGAIN.to_string(), STOP.to_string()]);
        let detail = detail(line, phase, runtime, &options);
        self.settle_not_started(phase, not_started_title(runtime), detail, options)
    }

    /// Asks the question as it is worded (a run carried on asks it again exactly as it was) and carries the answer out: a
    /// switch is remembered for the rest of the run and written down.
    pub(super) fn settle_not_started(
        &mut self,
        phase: &PhaseId,
        title: String,
        detail: String,
        options: Vec<String>,
    ) -> Outcome<NotStartedAnswer> {
        let words: Vec<&str> = options.iter().map(String::as_str).collect();
        Ok(match self.ask_among(phase, title, detail, &words)? {
            Chosen::NoGate => NotStartedAnswer::NoGate,
            Chosen::Cancelled => NotStartedAnswer::End(FailReason::Cancelled),
            Chosen::Picked { index: Some(at), by } => match words.get(at).copied() {
                Some(word) if word == TRY_AGAIN => NotStartedAnswer::Go,
                Some(word) => match runtime_of_answer(word) {
                    Some(to) => {
                        let message = format!("{by} chose to use {} workers for the rest of this run", runtime_name(to));
                        self.note(phase, Level::Info, message)?;
                        self.runtime_override = Some(to);
                        NotStartedAnswer::Go
                    }
                    None => NotStartedAnswer::End(FailReason::Rejected { by }),
                },
                None => NotStartedAnswer::End(FailReason::Rejected { by }),
            },
            Chosen::Picked { by, .. } => NotStartedAnswer::End(FailReason::Rejected { by }),
        })
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_line_that_says_something_is_kept_and_a_long_one_is_cut() {
        assert_eq!(first_line("\n  \nfirst\nsecond"), "first");
        assert_eq!(first_line(""), "the worker ended with no message");
        let long = "x".repeat(400);
        let cut = first_line(&long);
        assert_eq!(cut.chars().count(), LINE_LIMIT + 1);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn the_detail_names_the_phase_and_what_each_answer_does() {
        let options: Vec<String> = ["use Claude workers for this run", "try again", "stop"].map(String::from).to_vec();
        let text = detail("died", &PhaseId::from("build"), Runtime::Codex, &options);
        assert!(text.starts_with("died\n\n"), "{text}");
        assert!(text.contains("phase `build`") && text.contains("no tier was climbed"), "{text}");
        assert!(text.contains("moves this phase and every phase after it to Claude workers"), "{text}");
        assert!(text.contains("starts the Codex worker once more on the same tier"), "{text}");
        assert!(text.contains("`stop` ends the phase"), "{text}");
    }
}
