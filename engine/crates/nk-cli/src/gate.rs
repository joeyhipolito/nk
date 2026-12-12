//! Asking a person on the terminal.

use nk_core::{CancelToken, Fault, FaultKind, HumanAnswer, HumanAsk, HumanGate, Outcome, RunId};
use std::io::{BufRead, Write};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

/// How often the wait for a typed answer looks at the cancel flag.
const POLL: Duration = Duration::from_millis(100);

/// A [`HumanGate`] that prints the question on stderr and reads the answer from stdin.
///
/// Standard input is read by one background thread, started at the first question, so a
/// cancel (Ctrl-C) can end the wait even though reading a line cannot be interrupted.
pub(crate) struct TerminalGate {
    who: String,
    lines: Mutex<Option<Receiver<std::io::Result<String>>>>,
}

impl TerminalGate {
    /// A gate whose answers are signed `who`.
    pub(crate) fn new(who: impl Into<String>) -> Self {
        Self { who: who.into(), lines: Mutex::new(None) }
    }
}

/// Starts the thread that turns stdin into a stream of lines.
fn read_stdin_lines() -> Receiver<std::io::Result<String>> {
    let (tx, rx) = channel();
    let spawned = std::thread::Builder::new().name("nk-stdin".into()).spawn(move || {
        let stdin = std::io::stdin();
        loop {
            let mut line = String::new();
            let item = match stdin.lock().read_line(&mut line) {
                Ok(0) => Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "standard input closed")),
                Ok(_) => Ok(line),
                Err(e) => Err(e),
            };
            let stop = item.is_err();
            if tx.send(item).is_err() || stop {
                return;
            }
        }
    });
    // If the thread cannot start, `tx` is gone and the first wait reports a closed input.
    drop(spawned);
    rx
}

/// What the person typed, as one of the offered options. A number picks that option (from
/// 1); text matching an option (any case) picks it. `None` when nothing fits. When the
/// ask offers no options, any non-empty text is the answer.
pub(crate) fn interpret_answer(options: &[String], typed: &str) -> Option<String> {
    let typed = typed.trim();
    if typed.is_empty() {
        return None;
    }
    if options.is_empty() {
        return Some(typed.to_string());
    }
    if let Ok(number) = typed.parse::<usize>() {
        return options.get(number.wrapping_sub(1)).cloned();
    }
    options.iter().find(|o| o.eq_ignore_ascii_case(typed)).cloned()
}

/// The text shown for a question.
pub(crate) fn question_text(ask: &HumanAsk) -> String {
    let mut text = format!("\n? {}\n", ask.title);
    if !ask.detail.is_empty() {
        text.push_str(&format!("  {}\n", ask.detail.trim().replace('\n', "\n  ")));
    }
    for (i, option) in ask.options.iter().enumerate() {
        text.push_str(&format!("  {}) {option}\n", i + 1));
    }
    text.push_str(if ask.options.is_empty() { "answer> " } else { "choose> " });
    text
}

fn say(text: &str) {
    let mut err = std::io::stderr();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

fn cancelled() -> Fault {
    Fault::new(FaultKind::Cancelled, "cancelled while waiting for an answer")
}

impl HumanGate for TerminalGate {
    fn ask(&self, _run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let mut slot = self.lines.lock().map_err(|_| Fault::internal("the terminal gate lock was poisoned"))?;
        let lines = slot.get_or_insert_with(read_stdin_lines);
        say(&question_text(ask));
        loop {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            match lines.recv_timeout(POLL) {
                Ok(Ok(line)) => match interpret_answer(&ask.options, &line) {
                    Some(answer) => return Ok(HumanAnswer { ask_id: ask.ask_id.clone(), answer, by: self.who.clone() }),
                    None => say("not one of the options; try again\nchoose> "),
                },
                Ok(Err(e)) => return Err(Fault::io(format!("could not read an answer: {e}"))),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Fault::io("could not read an answer: standard input is not available")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Vec<String> {
        vec!["try again".into(), "stop".into()]
    }

    #[test]
    fn a_number_or_the_option_text_picks_an_option() {
        assert_eq!(interpret_answer(&options(), "1"), Some("try again".into()));
        assert_eq!(interpret_answer(&options(), " 2 \n"), Some("stop".into()));
        assert_eq!(interpret_answer(&options(), "STOP"), Some("stop".into()));
        assert_eq!(interpret_answer(&options(), "Try Again"), Some("try again".into()));
    }

    #[test]
    fn anything_else_is_not_an_answer_when_options_are_offered() {
        assert_eq!(interpret_answer(&options(), ""), None);
        assert_eq!(interpret_answer(&options(), "3"), None);
        assert_eq!(interpret_answer(&options(), "0"), None);
        assert_eq!(interpret_answer(&options(), "maybe"), None);
    }

    #[test]
    fn free_text_is_the_answer_when_no_options_are_offered() {
        assert_eq!(interpret_answer(&[], "  use the blue one "), Some("use the blue one".into()));
        assert_eq!(interpret_answer(&[], "   "), None);
    }

    #[test]
    fn the_question_lists_its_options_by_number() {
        let ask = HumanAsk { ask_id: "ask-1".into(), title: "Try again?".into(), detail: "tests failed\nthree times".into(), options: options() };
        assert_eq!(question_text(&ask), "\n? Try again?\n  tests failed\n  three times\n  1) try again\n  2) stop\nchoose> ");
    }

    #[test]
    fn a_run_that_is_already_cancelled_is_not_asked_anything() {
        let gate = TerminalGate::new("tester");
        let cancel = CancelToken::new();
        cancel.cancel();
        let ask = HumanAsk { ask_id: "a".into(), title: "t".into(), detail: String::new(), options: options() };
        let fault = gate.ask(&"r".into(), &ask, &cancel).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Cancelled);
    }
}
