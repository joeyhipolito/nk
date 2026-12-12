//! The answer records: what the loop writes down about every question it asks.
//!
//! One record for each question: its id, task, run, kind, when it was asked, the answer, who gave it and when. What came of
//! the answer is added once it is known (`state.rs`, [`AnswerOutcome`]). The records live in the state file beside the tasks,
//! and are only ever added to; `nk answers` prints them.
//!
//! **Writing them never changes what the loop does.** A write that fails is a line in the loop's log and nothing more: the
//! record is a history, not a stage of a task. **Nothing a person could not be shown goes in:** every piece of text goes through
//! the same cleaner as the words the loop sends (`NikaCli::redact`), which also takes the token out.

use super::Server;
use crate::deliver::Came;
use crate::state::{AnswerOutcome, AnswerRecord, RunEnded, Stop};
use nk_core::{FaultKind, Outcome, RunOutcome, RunSummary, cleaned, now_ms};

/// The longest piece of an answer or a reason an answer record keeps.
const KEPT: usize = 1_000;

impl Server<'_> {
    /// Text as an answer record keeps it: cleaned (the token and anything the cleaner knows are taken out), one piece, cut.
    fn kept(&self, text: &str) -> String {
        self.nika.cli.redact(text).clip(KEPT).to_string()
    }

    /// Notes a record that could not be written. The loop goes on.
    fn answer_note(&self, what: &str, written: Outcome<()>) {
        if let Err(fault) = written {
            self.note(&cleaned!("could not write the answer record ({what}): {}", self.nika.cli.redact(&fault.message)));
        }
    }

    /// A question was put to Nanika, and its id is known: the record is made (once for each question).
    pub(super) fn log_asked(&self, task: &str, run: Option<&str>, kind: &str, question: &str) {
        let record = AnswerRecord {
            question: question.to_string(),
            task: task.to_string(),
            run: run.map(str::to_string),
            kind: kind.to_string(),
            asked_at: now_ms(),
            answer: None,
            by: None,
            answered_at: None,
            outcome: None,
        };
        self.answer_note("asked", self.state.answer_asked(record));
    }

    /// The question was answered (the time Nanika gives, else now) by `by`, a username.
    pub(super) fn log_answer(&self, question: &str, answer: &str, by: &str, at: Option<u64>) {
        let written = self.state.answer_given(question, &self.kept(answer), &self.kept(by), at.unwrap_or_else(now_ms));
        self.answer_note("answered", written);
    }

    /// What came of the answer, set once.
    pub(super) fn log_outcome(&self, question: &str, outcome: AnswerOutcome) {
        self.answer_note("outcome", self.state.answer_outcome(question, outcome));
    }

    /// An answer that was not used: from someone who may not answer, or words that are not an offered answer.
    pub(super) fn log_refused(&self, question: &str, why: &str) {
        self.log_outcome(question, AnswerOutcome { why: Some(self.kept(why)), ..AnswerOutcome::of("refused", now_ms()) });
    }

    /// A question that was taken back, or found cancelled, with no answer.
    pub(super) fn log_unanswered(&self, question: &str) {
        if question.is_empty() {
            return;
        }
        self.answer_note("withdrawn", self.state.answer_withdrawn(question, now_ms()));
    }

    /// What came of a delivery that was carried out.
    pub(super) fn log_came(&self, question: &str, came: &Came) {
        let mut outcome = match came {
            Came::Merged { commit } => AnswerOutcome { commit: commit.clone(), ..AnswerOutcome::of("merged", now_ms()) },
            Came::PullRequest { address } => AnswerOutcome { address: address.as_ref().map(|address| self.kept(address)), ..AnswerOutcome::of("pull_request", now_ms()) },
            Came::Patch { path } => AnswerOutcome { path: path.as_ref().map(|path| self.kept(&path.display().to_string())), ..AnswerOutcome::of("patch", now_ms()) },
            Came::Left => AnswerOutcome::of("left", now_ms()),
            Came::Failed { why } => AnswerOutcome { why: Some(self.kept(why)), ..AnswerOutcome::of("failed", now_ms()) },
        };
        outcome.commit = outcome.commit.map(|commit| self.kept(&commit));
        self.log_outcome(question, outcome);
    }

    /// The plan the person said `run` to could not start its run: why, in one line (cleaned and cut like any text of a record).
    pub(super) fn log_not_started(&self, task: &str, why: &str) {
        let one_line = self.nika.cli.redact(why).first_line().clip(KEPT).to_string();
        self.answer_note("not started", self.state.answer_not_started(task, &one_line, now_ms()));
    }

    /// The plan the person said `run` to has started its run.
    pub(super) fn log_run_started(&self, task: &str, run: &str) {
        self.answer_note("run started", self.state.answer_run_started(task, run, now_ms()));
    }

    /// The run a plan started is over: how it ended (accepted; failed, with the phase; stopped, and by whom). `stop` is the person's
    /// stop written down for this run, when there is one.
    pub(super) fn log_run_end(&self, task: &str, run: Option<&str>, result: &Outcome<RunSummary>, stop: Option<&Stop>) {
        let Some(run) = run else { return };
        let stopped = || RunEnded {
            how: "stopped".to_string(),
            at: now_ms(),
            phase: None,
            why: None,
            by: stop.map(|stop| stop.by_username.clone().unwrap_or_else(|| "someone in Nanika".to_string())),
        };
        let ended = match result {
            Ok(summary) => match &summary.outcome {
                RunOutcome::Accepted => RunEnded { how: "accepted".to_string(), at: now_ms(), phase: None, why: None, by: None },
                RunOutcome::Failed { phase, why } => RunEnded {
                    how: "failed".to_string(),
                    at: now_ms(),
                    phase: phase.as_ref().map(ToString::to_string),
                    why: serde_json::to_string(why).ok().map(|why| self.kept(&why)),
                    by: None,
                },
                RunOutcome::Cancelled => stopped(),
            },
            Err(fault) if fault.kind == FaultKind::Cancelled => stopped(),
            Err(fault) => RunEnded { how: "failed".to_string(), at: now_ms(), phase: None, why: Some(self.kept(&fault.message)), by: None },
        };
        let ended = RunEnded { by: ended.by.map(|by| self.kept(&by)), ..ended };
        self.answer_note("run ended", self.state.answer_run_ended(task, run, ended));
    }
}
