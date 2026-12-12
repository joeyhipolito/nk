//! Before a task is planned: what kind of message is it? A greeting is answered and closed, a
//! question is answered by one read-only worker and closed, a request about the Nanika app the
//! person is using (its theme, notifications, layout, settings) is answered with a button and
//! closed, and only work goes on to a plan.
//!
//! Without a triage function in the config none of this runs and every task is work.
//!
//! What a model wrote (a chat reply, an answer, the JSON of a button) is cleaned before it is said
//! and before it is cut, and goes out as [`Clean`] words.

use super::Server;
use crate::nika::{Earlier, Member, Task, parse_earlier, send_args, thread_args};
use crate::state::Carry;
use crate::text::MESSAGE_MAX;
use crate::{AnswerRequest, Size};
use nk_core::env::{Clean, clean};
use nk_core::{FaultKind, Outcome, cleaned};
use nk_nika::Arg;
use nk_triage::{AppAction, Kind, TriageRequest};
use std::path::Path;

/// The result text of a task that was answered in its thread, a chat reply, a question or a
/// request about the app.
pub(super) const ANSWERED_RESULT: &str = "Answered in the thread.";

/// [`ANSWERED_RESULT`] as the cleaned text a task's result is.
pub(super) fn answered_result() -> Clean {
    clean(ANSWERED_RESULT)
}

/// How many earlier thread messages are kept for the sorting, the question answerer and the planner (triage
/// itself looks at the last six of them).
const THREAD_KEPT: usize = 10;
/// The longest an earlier thread message is kept, in characters.
const THREAD_LINE_MAX: usize = 1_000;
/// An answer is cut this far below the message limit, to leave room for the line that says so.
const ANSWER_ROOM: usize = 200;
/// The longest one of the asker's own earlier messages is kept when it is taken as the request, in characters.
const OWN_WORDS_MAX: usize = 4_000;

/// What was read of a task's thread, kept for the one handling of the task so that Nanika is asked once: the
/// messages before the asking one with who wrote each (the pointing rule reads these), and the lines the sorting,
/// the answerer and the planner are given.
#[derive(Clone, Debug, Default)]
pub(super) struct ThreadRead {
    /// Every message before the asking one, oldest first.
    messages: Vec<Earlier>,
    /// The last [`THREAD_KEPT`] of them as `name: text`, each cut at [`THREAD_LINE_MAX`].
    lines: Vec<String>,
}

/// What the asker wrote after the agent last wrote in the thread (after the thread's first message when the agent
/// has not written in it), oldest first, joined with line breaks. A message with no letter and no digit in it (a
/// stray "^") carries nothing and is left out. `None` when there is nothing.
fn own_words(messages: &[Earlier], agent: &str, asker: &str) -> Option<String> {
    let from = messages.iter().rposition(|message| message.author_id == agent).map_or(0, |at| at + 1);
    let words: Vec<String> = messages[from..]
        .iter()
        .filter(|message| message.author_id == asker && message.text.chars().any(char::is_alphanumeric))
        .map(|message| nk_nika::words::clipped(&message.text, OWN_WORDS_MAX).to_string())
        .collect();
    (!words.is_empty()).then(|| words.join("\n"))
}

/// What to do with a task once its message has been looked at.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Route {
    /// Say this in the thread and close the task. Nothing is planned or asked.
    Chat(String),
    /// Say this in the thread with the button, if there is one, and close the task. Nothing is
    /// planned, run or asked: the person's own app does the rest.
    App(String, Option<AppAction>),
    /// Answer it with the answerer and close the task. Nothing is planned or asked.
    Question,
    /// Plan it, with the size triage gave (`None` when there is none to give).
    Work(Option<Size>),
}

impl Server<'_> {
    /// Decides what to do with the task's message. `goal` is the message with its `repo:`
    /// word taken off, and `insisted` is what `do:`, `plan:` or `ask:` said, if the person
    /// used one. Without a triage function everything is work.
    pub(super) fn route(&self, task: &Task, members: &[Member], goal: &str, insisted: Option<Kind>, has_repo: bool, thread: &mut Option<ThreadRead>) -> Route {
        let Some(triage) = &self.config.triage else { return Route::Work(None) };
        match insisted {
            Some(Kind::Work) => {
                self.note(&cleaned!("{} is work, as asked with do: or plan:", task.id));
                return Route::Work(None);
            }
            Some(Kind::Question) if self.config.answer.is_some() => {
                self.note(&cleaned!("{} is a question, as asked with ask:", task.id));
                return Route::Question;
            }
            Some(_) => {
                self.note(&cleaned!("{} was asked about with ask:, but there is nothing to answer with; planning it as work", task.id));
                return Route::Work(None);
            }
            None => {}
        }
        let mut request = TriageRequest::new(goal);
        request.has_repo = has_repo;
        request.thread = self.thread_context(task, members, thread);
        let decided = triage(&request, &self.nika.cancel);
        self.note(&cleaned!("{} is {}", task.id, decided.describe()));
        match decided.kind {
            Kind::Chat => match decided.reply.filter(|reply| !reply.trim().is_empty()) {
                Some(reply) => Route::Chat(reply),
                None => Route::Work(Some(Size::Normal)),
            },
            Kind::App => match decided.reply.filter(|reply| !reply.trim().is_empty()) {
                Some(reply) => Route::App(reply, decided.action),
                None => Route::Work(Some(Size::Normal)),
            },
            Kind::Question if self.config.answer.is_some() => Route::Question,
            Kind::Question => {
                self.note(&cleaned!("{} is a question, but there is nothing to answer with; planning it as work", task.id));
                Route::Work(None)
            }
            Kind::Work => Route::Work(decided.size),
        }
    }

    /// The messages of the task's thread before the one that asked, oldest first, for
    /// triage, the answerer and the planner: the last ten, as `name: text`. Looked up once
    /// (the result is kept in `cache`), only when the asking message is a reply inside an
    /// existing thread (a new thread has nothing before it), and in one try: context is a
    /// help, so a `nika` that does not answer just means none.
    pub(super) fn thread_context(&self, task: &Task, members: &[Member], cache: &mut Option<ThreadRead>) -> Vec<String> {
        self.thread_read(task, members, cache).lines.clone()
    }

    /// What was read of the task's thread (see [`Server::thread_context`]), read once.
    fn thread_read<'c>(&self, task: &Task, members: &[Member], cache: &'c mut Option<ThreadRead>) -> &'c ThreadRead {
        cache.get_or_insert_with(|| match task.source_message_id.as_deref() {
            Some(source) if !source.is_empty() && source != task.thread_root => {
                match self.nika.once(&thread_args(&task.thread_root)).and_then(|out| parse_earlier(&out, source, members)) {
                    Ok(messages) => {
                        let kept = messages.len().saturating_sub(THREAD_KEPT);
                        let lines = messages[kept..].iter().map(|message| message.line(THREAD_LINE_MAX)).collect();
                        ThreadRead { messages, lines }
                    }
                    Err(fault) => {
                        if fault.kind != FaultKind::Cancelled {
                            self.note(&cleaned!("could not read the thread of {}: {}", task.id, self.nika.cli.redact(&fault.message)));
                        }
                        ThreadRead::default()
                    }
                }
            }
            _ => ThreadRead::default(),
        })
    }

    /// A message that only points ("^", "?", an emoji, a bare mention) is the request the same person
    /// wrote in the thread after the agent last wrote there, which is what it points at. `source` is
    /// the asking message as written; `Some(words)` when it has no letter and no digit after its mention is
    /// taken off and the asker wrote something to take, `None` otherwise (a message with words in it is
    /// sorted by its words, and the thread comes with it as context). `me` is the agent's own member.
    pub(super) fn pointed_words(&self, task: &Task, members: &[Member], me: &Member, source: &str, cache: &mut Option<ThreadRead>) -> Option<String> {
        if nk_triage::strip_mention(source).chars().any(char::is_alphanumeric) {
            return None;
        }
        let taken = own_words(&self.thread_read(task, members, cache).messages, &me.id, &task.requested_by)?;
        let who = members.iter().find(|member| member.id == task.requested_by).map_or("the asker", |member| member.username.as_str());
        self.note(&cleaned!("{} only points at the thread; the request is what {who} wrote there after the agent last spoke", task.id));
        Some(taken)
    }

    /// Answers a request about the Nanika app itself: the reply is posted in the thread with its
    /// button, and the task is closed `done` with "Answered in the thread." Nothing is
    /// planned, run or asked, and the agent is never `working`: the person's own app does the
    /// rest when they press the button. `Ok(false)` when Nanika would not take the closing, so
    /// it is retried on the next poll, as for any closing.
    pub(super) fn answer_app(&self, task: &Task, reply: &str, action: Option<&AppAction>) -> Outcome<bool> {
        self.note(&cleaned!("answering {} about the app{}", task.id, action.map_or(" (no button for it)".to_string(), |a| format!(" with the button \"{}\"", a.label))));
        self.close_with(task, "done", &answered_result(), &|| self.say_with_action(task, &clean(reply), action))
    }

    /// Posts `text` in the task's thread with `action` as a button under it
    /// (`nika send … --action '<json>'`). A failure is logged, never raised. A `nika` that
    /// refuses `--action` (an older build) gets the reply alone: the reply already says how to
    /// do it by hand, and one line is logged about it. The button's JSON is words too, and is
    /// cleaned like the text beside it.
    fn say_with_action(&self, task: &Task, text: &Clean, action: Option<&AppAction>) {
        let Some(action) = action else { return self.say(task, text) };
        let mut args = send_args(&task.channel_id, &text.clip(MESSAGE_MAX), &task.thread_root);
        args.push(Arg::literal("--action"));
        args.push(Arg::words(&clean(&action.to_json())));
        // One try first: an older `nika` refuses the flag at once, and trying that again is no use.
        let first = if self.nika.cancel.is_cancelled() { self.nika.once_ignoring_cancel(&args) } else { self.nika.once(&args) };
        match first {
            Ok(_) => {}
            Err(fault) if action_flag_refused(&fault.message) => {
                self.note(&cleaned!("this `nika` program does not take `send --action`, so the reply of {} goes without a button", task.id));
                self.say(task, text);
            }
            Err(_) => {
                // Anything else (Nanika not answering) is retried like any other post.
                if let Err(fault) = self.send_command(&args) {
                    self.note(&cleaned!("could not post in the thread of {}: {}", task.id, self.nika.cli.redact(&fault.message)));
                }
            }
        }
    }

    /// Answers a question: the task is `working` with the note "answering" while the
    /// answerer runs, then its final text is posted in the thread and the task is closed
    /// `done`. A failure says so in the thread and closes the task `error`. `Ok(false)` when
    /// Nanika would not take the task, so it is looked at again on the next poll.
    pub(super) fn answer_question(&self, task: &Task, goal: &str, repo: Option<&Path>, members: &[Member], thread: &mut Option<ThreadRead>) -> Outcome<bool> {
        let Some(answer) = &self.config.answer else { return Ok(false) };
        // The direct answer is a step. Held: a task that was not started stays as it is (created, no
        // entry); one that was carried on keeps its entry and waits.
        if !self.gate_quiet(None) {
            if self.state.get(&task.id)?.is_some() {
                self.hold_here(task)?;
                return Ok(true);
            }
            return Ok(false);
        }
        if !self.mark(&task.id, "working", None) {
            return Ok(false);
        }
        if self.carry() {
            let carry = Carry { goal: goal.to_string(), repo: repo.map(Path::to_path_buf), answering: true, ..Carry::default() };
            self.state.update(&task.id, |entry| entry.carry = Some(carry))?;
        }
        self.agent("working", &clean("answering"), Some(&task.id));
        // The gate again right before the answerer starts (the mark and the carried state took time).
        if !self.gate_quiet(None) {
            self.hold_here(task)?;
            return Ok(true);
        }
        self.note(&cleaned!("answering {}: {}", task.id, task.title));
        let request = AnswerRequest {
            text: goal.to_string(),
            repo: repo.map(Path::to_path_buf),
            channel: task.channel_id.clone(),
            thread: self.thread_context(task, members, thread),
        };
        // The gate once more, right before the answerer starts: the context above was read from Nanika and can
        // have taken longer than the control period.
        if !self.gate_quiet(None) {
            self.hold_here(task)?;
            return Ok(true);
        }
        match answer(&request, &self.nika.cancel) {
            Ok(text) if text.trim().is_empty() => {
                let say = answer_empty_text();
                self.close(task, "error", Some(&say), &say)?;
            }
            Ok(text) => {
                self.close(task, "done", Some(&answer_post(&text)), &answered_result())?;
            }
            Err(fault) if (fault.kind == FaultKind::Cancelled || self.nika.cancel.is_cancelled()) && self.carry() => {
                // Nothing was posted: the answer is made again at the next start.
                self.leave_for_restart(task, "its answer");
            }
            Err(fault) if fault.kind == FaultKind::Cancelled || self.nika.cancel.is_cancelled() => {
                let say = answer_stopped_text();
                self.close(task, "cancelled", Some(&say), &say)?;
            }
            Err(fault) => {
                let say = answer_failed_text(&self.nika.cli.redact(&fault.message));
                self.close(task, "error", Some(&say), &say)?;
            }
        }
        Ok(true)
    }
}

/// Whether what a failed `nika send --action` said is its way of refusing the flag: an older
/// build that does not know it. Matches the usual ways a program says so.
pub(super) fn action_flag_refused(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("--action") || message.contains("unknown flag") || message.contains("unexpected argument") || message.contains("unrecognized option")
}

/// The answer as it is posted: cleaned first, then as written when it fits in one message,
/// otherwise cut on a character boundary with a line saying it was cut.
pub(super) fn answer_post(answer: &str) -> Clean {
    let answer = clean(answer.trim());
    let room = MESSAGE_MAX - ANSWER_ROOM;
    if answer.chars().count() <= room {
        return answer;
    }
    let kept: String = answer.chars().take(room).collect();
    cleaned!("{}\n\n(The answer was cut here because it is longer than one message.)", kept.trim_end())
}

/// Said when the answerer could not answer.
pub(super) fn answer_failed_text(reason: &str) -> Clean {
    cleaned!("I could not answer that: {reason}")
}

/// Said when the answerer ended without any text.
pub(super) fn answer_empty_text() -> Clean {
    cleaned!("I tried to answer, but the answer came back empty. Ask again, or start your message with do: to have it planned as work.")
}

/// Said when the loop is stopped while a question is being answered.
pub(super) fn answer_stopped_text() -> Clean {
    cleaned!("I was stopped before I could answer.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_answer_is_posted_as_it_is() {
        assert_eq!(answer_post("  It is 4.  \n"), "It is 4.");
    }

    #[test]
    fn a_long_answer_is_cut_below_the_message_limit_with_a_line_saying_so() {
        let long = "é".repeat(MESSAGE_MAX * 2);
        let posted = answer_post(&long);
        assert!(posted.chars().count() < MESSAGE_MAX, "{}", posted.chars().count());
        assert!(posted.ends_with("(The answer was cut here because it is longer than one message.)"));
        assert!(posted.starts_with("éééé"));
        let exact = "x".repeat(MESSAGE_MAX - ANSWER_ROOM);
        assert_eq!(answer_post(&exact), exact, "an answer that just fits is not cut");
    }

    #[test]
    fn an_answer_is_cleaned_before_it_is_cut_so_no_piece_of_a_secret_is_left_at_the_cut() {
        let room = MESSAGE_MAX - ANSWER_ROOM;
        for pad in room - 14..room {
            let posted = answer_post(&format!("{} https://u:hunter2@host.example/x.git is refused", "a".repeat(pad)));
            assert!(!posted.contains("hunte"), "pad {pad}");
        }
    }

    #[test]
    fn the_failure_words_say_what_happened() {
        assert_eq!(answer_failed_text("the program crashed"), "I could not answer that: the program crashed");
        assert!(answer_empty_text().contains("do:"));
        assert_eq!(answer_stopped_text(), "I was stopped before I could answer.");
        assert_eq!(answered_result(), ANSWERED_RESULT);
    }

    #[test]
    fn the_ways_a_nika_refuses_an_unknown_flag_are_recognised_and_other_failures_are_not() {
        for message in ["error: unexpected argument '--action' found", "nika send failed: unknown flag --action", "error: unrecognized option '--action'", "Usage: nika send [--thread ID]\n--action is not known"] {
            assert!(action_flag_refused(message), "{message}");
        }
        for message in ["could not connect to the server", "nika timed out after 10s", "401 unauthorized"] {
            assert!(!action_flag_refused(message), "{message}");
        }
    }
}
