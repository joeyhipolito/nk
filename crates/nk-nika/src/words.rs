//! Plain-word helpers that other crates (the Nanika front door, `nk-serve`) use to write
//! messages in the same voice as the run thread. They wrap the private message functions.
//!
//! Text that is shortened here is [`Clean`] text and comes back as [`Clean`] text: a function that
//! cuts text takes text that has been through the cleaner, so nothing can be cut before it is
//! cleaned. To shorten text that is not cleaned yet, use [`clipped`], which cleans it first.

use crate::message;
use nk_core::FailReason;
use nk_core::env::Clean;

/// Cuts cleaned `text` to at most `max` characters, ending in `…` when cut.
pub fn clip(text: &Clean, max: usize) -> Clean {
    message::clip(text, max)
}

/// Cleans `text` and then cuts it to at most `max` characters, ending in `…` when cut: the way to
/// shorten text that comes from a program, a person or an event.
pub fn clipped(text: &str, max: usize) -> Clean {
    message::clipped(text, max)
}

/// The line said in the thread when a person answered a question: `Answered by joan: keep going`. The loop says it when it
/// takes the answer of a run at rest, and the run's own link says it when the engine records an answer: one voice.
pub fn answered(by: &str, answer: &str) -> Clean {
    message::answer_text(&nk_core::HumanAnswer { ask_id: String::new(), answer: answer.to_string(), by: by.to_string() })
}

/// The line the run's link says in the thread when a question is put and the run waits for the answer:
/// `Waiting for an answer: <title>` and the options. The loop says it itself when the question is put in a way the link did
/// not see.
pub fn waiting(ask: &nk_core::HumanAsk) -> Clean {
    message::question_text(ask)
}

/// `850ms`, `12.3s`, `4m 05s`, `1h 02m`.
pub fn duration(ms: u64) -> String {
    message::format_duration(ms)
}

/// `$0.42`, or `cost unknown` when the cost is not known.
pub fn cost(cost_usd: Option<f64>) -> String {
    message::format_cost(cost_usd)
}

/// A failure reason in plain words, for example `check tests failed`.
pub fn reason(why: &FailReason) -> Clean {
    message::describe_reason(why)
}

/// Said in the thread when a question was taken back because the run ended before anyone
/// answered it.
pub(crate) fn withdrawn_question_text(title: &str) -> Clean {
    nk_core::cleaned!("The question \"{}\" was withdrawn because the run ended. Nobody needs to answer it.", message::clipped(title, 200))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::env::clean;

    #[test]
    fn the_wrappers_speak_like_the_run_thread() {
        assert_eq!(duration(245_000), "4m 05s");
        assert_eq!(cost(None), "cost unknown");
        assert_eq!(cost(Some(0.5)), "$0.50");
        assert_eq!(reason(&FailReason::TimedOut), "it timed out");
        assert_eq!(clip(&clean("abcdef"), 4), "abc…");
        assert_eq!(clipped("abcdef", 4), "abc…");
    }

    #[test]
    fn a_withdrawn_question_says_nobody_needs_to_answer() {
        assert_eq!(
            withdrawn_question_text("Retry?"),
            "The question \"Retry?\" was withdrawn because the run ended. Nobody needs to answer it."
        );
    }
}
