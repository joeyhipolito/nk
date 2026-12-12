//! The fast first look: one question to Jev, the evaluator model, instead of a model call that
//! takes two seconds to start a program.

use crate::model::{THREAD_MAX, THREAD_POINTS};
use crate::{By, Kind, Size, Triage, TriageRequest, strip_mention};
use nk_jev::{Choice, Jev, Question};

/// The least probability Jev must give its choice for the answer to be used. Under it the
/// caller goes on to the model call.
const MIN_PROBABILITY: f64 = 0.6;
/// The least probability for a chat answer. Higher, because a wrong "chat" drops a real
/// request on the floor while a wrong "work" only costs a plan the person can stop.
const MIN_CHAT_PROBABILITY: f64 = 0.85;
/// What is said back when Jev finds a message to be chat that the rules did not: Jev scores,
/// it cannot write a greeting.
const CHAT_REPLY: &str = "I'm here. Tell me what you want done.";
/// How many characters of the message, and of each earlier thread message, Jev reads.
const MESSAGE_MAX: usize = 2000;
const THREAD_LINE_MAX: usize = 300;

const INSTRUCTIONS: &str = "What does this chat message, sent to a software engineering assistant, ask for? Judge what the person wants done, not keywords. When it could be a question or chat but also asks for something to be made, changed, fixed or run, it is work.";
const CHAT: &str = "A greeting, thanks, an acknowledgement or small talk. Nothing to do and nothing to look up.";
const QUESTION: &str = "The person wants to know something: how something works, why it happened, what the state of something is. Nothing is to be changed or run.";
const WORK_SMALL: &str = "The person wants one plain change made, fixed or run that a competent engineer would not need to plan: a typo, a rename, one small fix.";
const WORK_NORMAL: &str = "The person wants an ordinary task done: a feature, a bug fix, tests, a refactor, a defined piece of work.";
const WORK_LARGE: &str = "The person wants something with several parts, or something unclear enough that the plan matters: a redesign, a migration, a vague or sprawling goal.";
/// Jev's word for a request about the chat app itself. It cannot write the reply or the button,
/// so this answer is never used on its own: it sends the message on to the model call, which
/// knows the kind. Its value is that Jev does not call such a request work.
const APP_SETTING: &str = "app setting";
const APP: &str = "The person asks to change the chat app they are using right now: its theme or dark mode, its notifications, its layout, or to open its settings. Not building or fixing anything: adding dark mode to a website or fixing a theme bug is work.";

/// The question about one message: the channel's repository, the last three earlier messages
/// of the thread, and the message itself, marked as data.
pub(crate) fn question(request: &TriageRequest) -> Question {
    let cut = |text: &str, max: usize| -> String { text.trim().replace('\n', " ").chars().take(max).collect() };
    let mut state = String::from(if request.has_repo { "The channel has a repository.\n" } else { "The channel has no repository.\n" });
    let earlier: Vec<&String> = request.thread.iter().rev().take(THREAD_MAX).collect();
    if !earlier.is_empty() {
        state.push_str("Earlier messages in the thread, oldest first:\n");
        for line in earlier.into_iter().rev() {
            state.push_str(&format!("- {}\n", cut(line, THREAD_LINE_MAX)));
        }
        state.push_str(THREAD_POINTS);
        state.push('\n');
    }
    let message: String = strip_mention(&request.text).trim().chars().take(MESSAGE_MAX).collect();
    state.push_str(&format!("The message to judge:\n<<<\n{message}\n>>>"));
    Question {
        state,
        instructions: INSTRUCTIONS.to_string(),
        choices: vec![
            Choice::new("chat", CHAT),
            Choice::new("question", QUESTION),
            Choice::new("small work", WORK_SMALL),
            Choice::new("normal work", WORK_NORMAL),
            Choice::new("large work", WORK_LARGE),
            Choice::new(APP_SETTING, APP),
        ],
    }
}

/// Asks Jev what kind of message this is: chat, a question, or work of a size.
///
/// `None` means "go on to the model call": Jev failed in any way (no answer in time, a
/// refusal, a broken reply) or was not sure (its choice under 0.6, or under 0.85 for chat), or
/// found an app setting (only the model call can write the reply and the button). A chat found
/// this way gets the fixed reply "I'm here. Tell me what you want done." Does not run the
/// rules; run them first, they cost nothing.
pub fn classify_fast(request: &TriageRequest, jev: &Jev) -> Option<Triage> {
    if strip_mention(&request.text).trim().is_empty() {
        return None;
    }
    let answer = jev.ask(&question(request)).ok()?;
    if answer.probability < MIN_PROBABILITY {
        return None;
    }
    let (kind, size, reply) = match answer.option.as_str() {
        "chat" if answer.probability < MIN_CHAT_PROBABILITY => return None,
        "chat" => (Kind::Chat, None, Some(CHAT_REPLY.to_string())),
        "question" => (Kind::Question, None, None),
        "small work" => (Kind::Work, Some(Size::Small), None),
        "normal work" => (Kind::Work, Some(Size::Normal), None),
        "large work" => (Kind::Work, Some(Size::Large), None),
        _ => return None,
    };
    Some(Triage { kind, size, reply, action: None, by: By::Jev, note: None, elapsed: answer.elapsed, usage: None })
}
