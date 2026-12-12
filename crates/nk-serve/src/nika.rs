//! Talking to Nanika through the `nika` program: the commands this loop needs, the JSON it
//! reads back, and retrying when the program fails.
//!
//! Every argument is an [`Arg`]: exact (a verb, a flag, an id, a channel) or words, which are
//! [`Clean`] text. A builder that takes text takes cleaned text, so a thread message, a task's
//! result or an agent's note cannot be sent raw.

use nk_core::env::Clean;
use nk_core::{CancelToken, Fault, FaultKind, Outcome};
use nk_nika::{Arg, NikaCli};
use serde::Deserialize;
use std::time::{Duration, Instant};

/// A task as `nika tasks` lists it. Only what this loop reads.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Task {
    pub id: String,
    pub channel_id: String,
    /// The message the task's thread hangs from.
    pub thread_root: String,
    /// The message that asked for the task. It is the thread root for a new thread, and a
    /// reply when the mention was written inside an existing thread.
    #[serde(default)]
    pub source_message_id: Option<String>,
    pub requested_by: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub request: String,
    pub state: String,
    #[serde(default)]
    pub created_at: u64,
}

/// A member as `nika members` lists it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Member {
    pub id: String,
    pub username: String,
    pub owner_id: Option<String>,
}

/// A channel's id and name, from `nika channels`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Channel {
    pub id: String,
    pub name: String,
}

/// Reads `nika channels` output. Each item may be the channel itself or wrap it as
/// `{"channel": {...}, "unread": ...}`; both are accepted.
pub(crate) fn parse_channels(json: &str) -> Outcome<Vec<Channel>> {
    let items: Vec<serde_json::Value> = serde_json::from_str(json).map_err(|e| Fault::io(format!("nika channels printed something unreadable: {e}")))?;
    Ok(items
        .iter()
        .filter_map(|item| {
            let channel = item.get("channel").unwrap_or(item);
            Some(Channel { id: channel.get("id")?.as_str()?.to_string(), name: channel.get("name")?.as_str()?.to_string() })
        })
        .collect())
}

/// Reads `nika tasks` output.
pub(crate) fn parse_tasks(json: &str) -> Outcome<Vec<Task>> {
    serde_json::from_str(json).map_err(|e| Fault::io(format!("nika tasks printed something unreadable: {e}")))
}

/// Reads `nika members` output.
pub(crate) fn parse_members(json: &str) -> Outcome<Vec<Member>> {
    serde_json::from_str(json).map_err(|e| Fault::io(format!("nika members printed something unreadable: {e}")))
}

/// One message of a thread, as `nika thread` prints it. Only what is read here.
#[derive(Deserialize)]
struct ThreadMessage {
    id: String,
    #[serde(default)]
    author_id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    deleted: bool,
}

/// What `nika thread <root>` prints: the root message and its replies, oldest first.
#[derive(Deserialize)]
struct ThreadView {
    root: ThreadMessage,
    #[serde(default)]
    replies: Vec<ThreadMessage>,
}

/// One message of a thread that came before another, as read: who wrote it (the member's id, and the name
/// it is shown under) and what it said, trimmed and not cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Earlier {
    pub author_id: String,
    pub who: String,
    pub text: String,
}

impl Earlier {
    /// The message as one line for a prompt: `name: text`, the text cut to `max_chars`.
    pub(crate) fn line(&self, max_chars: usize) -> String {
        format!("{}: {}", self.who, nk_nika::words::clipped(&self.text, max_chars))
    }
}

/// The messages of a thread that came before `source_id`, oldest first, with who wrote each. Deleted and
/// empty messages are left out. A message the thread does not contain gives an empty list: with no way to
/// tell what came before it, no context is better than the wrong context.
pub(crate) fn parse_earlier(json: &str, source_id: &str, members: &[Member]) -> Outcome<Vec<Earlier>> {
    let view: ThreadView = serde_json::from_str(json).map_err(|e| Fault::io(format!("nika thread printed something unreadable: {e}")))?;
    let mut all = vec![view.root];
    all.extend(view.replies);
    let Some(at) = all.iter().position(|m| m.id == source_id) else { return Ok(Vec::new()) };
    Ok(all
        .into_iter()
        .take(at)
        .filter(|m| !m.deleted && !m.text.trim().is_empty())
        .map(|m| {
            let who = members.iter().find(|member| member.id == m.author_id).map_or("someone", |member| member.username.as_str());
            Earlier { who: who.to_string(), author_id: m.author_id, text: m.text.trim().to_string() }
        })
        .collect())
}


// ------------------------------------------------------------ argument builders

pub(crate) fn tasks_args() -> Vec<Arg> {
    vec![Arg::literal("tasks"), Arg::literal("--open")]
}

pub(crate) fn members_args() -> Vec<Arg> {
    vec![Arg::literal("members")]
}

pub(crate) fn channels_args() -> Vec<Arg> {
    vec![Arg::literal("channels")]
}

/// `nika thread <root>`.
pub(crate) fn thread_args(root: &str) -> Vec<Arg> {
    vec![Arg::literal("thread"), Arg::exact(root)]
}

/// `nika task <id> --state <state> [--result <text>]`. The result is words: cleaned text.
pub(crate) fn task_args(task: &str, state: &str, result: Option<&Clean>) -> Vec<Arg> {
    let mut args = vec![Arg::literal("task"), Arg::exact(task), Arg::literal("--state"), Arg::exact(state)];
    if let Some(result) = result {
        args.push(Arg::literal("--result"));
        args.push(Arg::words(result));
    }
    args
}

/// `nika send <channel> <text> --thread <root>`. The text is words: cleaned text.
pub(crate) fn send_args(channel: &str, text: &Clean, thread: &str) -> Vec<Arg> {
    vec![Arg::literal("send"), Arg::exact(channel), Arg::words(text), Arg::literal("--thread"), Arg::exact(thread)]
}

/// `nika send <channel> <text> --thread <root> --client-id <id>`: the same id from the same caller posts
/// nothing new and gives back the message that is already there, so a line whose answer was not read can be
/// sent again without being doubled. The id is an exact value, made from the run and a count.
pub(crate) fn send_args_with_id(channel: &str, text: &Clean, thread: &str, client_id: &str) -> Vec<Arg> {
    let mut args = send_args(channel, text, thread);
    args.push(Arg::literal("--client-id"));
    args.push(Arg::exact(client_id));
    args
}

/// `nika state <state> [--reason <reason>] --note <note> [--task <id>]`. The note is words: cleaned text. The
/// reason is what goes with `blocked` (`question`), in the place the Nanika link puts it.
pub(crate) fn agent_state_args(state: &str, reason: Option<&str>, note: &Clean, task: Option<&str>) -> Vec<Arg> {
    let mut args = vec![Arg::literal("state"), Arg::exact(state)];
    if let Some(reason) = reason {
        args.push(Arg::literal("--reason"));
        args.push(Arg::exact(reason));
    }
    args.push(Arg::literal("--note"));
    args.push(Arg::words(note));
    if let Some(task) = task {
        args.push(Arg::literal("--task"));
        args.push(Arg::exact(task));
    }
    args
}

// ------------------------------------------------------------------- the runner

/// Whether a failed `nika` command is Nanika's answer: it ended with 4 (an older server), 5 (refused) or 6
/// (conflict), or said "forbidden", "conflict", "not found" or "invalid". Such a command is never tried again.
pub(crate) fn nika_answered(message: &str) -> bool {
    let message = message.to_lowercase();
    ["exited with code 4:", "exited with code 5:", "exited with code 6:", "forbidden", "conflict", "not found", "invalid"].iter().any(|word| message.contains(word))
}

/// Runs `nika` commands, retrying a failed one after a pause. It never gives up the loop:
/// when retries run out the caller gets the last fault and decides.
pub(crate) struct Nika {
    pub cli: NikaCli,
    pub retries: u32,
    pub pause: Duration,
    pub cancel: CancelToken,
}

impl Nika {
    /// One try, stopped by a cancel.
    pub(crate) fn once(&self, args: &[Arg]) -> Outcome<String> {
        self.cli.run(args, Some(&self.cancel))
    }

    /// One try that a cancel does not stop. Used for the last words said while shutting down.
    pub(crate) fn once_ignoring_cancel(&self, args: &[Arg]) -> Outcome<String> {
        self.cli.run(args, None)
    }

    /// Runs the command; on failure waits `pause` and tries again, up to `retries` more
    /// times. A cancel ends it at once with `FaultKind::Cancelled`. A program that says it does
    /// not know a flag it was given is not retried: asking again changes nothing, and the
    /// caller can fall back to a command it does know.
    pub(crate) fn call(&self, args: &[Arg]) -> Outcome<String> {
        let mut attempt = 0;
        loop {
            match self.once(args) {
                Ok(out) => return Ok(out),
                Err(fault) if fault.kind == FaultKind::Cancelled => return Err(fault),
                Err(fault) if crate::place::refuses_flags(&fault.message) => return Err(fault),
                // Nanika answered (it refused, or says there is a conflict, or no such thing): asking again
                // changes nothing. Only a Nanika that cannot be reached is tried again.
                Err(fault) if nika_answered(&fault.message) => return Err(fault),
                Err(fault) if attempt >= self.retries => return Err(fault),
                Err(_) => {
                    attempt += 1;
                    if !self.sleep(self.pause) {
                        return Err(Fault::new(FaultKind::Cancelled, "cancelled while waiting to retry a nika command"));
                    }
                }
            }
        }
    }

    /// Sleeps for `total`, waking early on cancel. False when cancelled.
    pub(crate) fn sleep(&self, total: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < total {
            if self.cancel.is_cancelled() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5).min(total));
        }
        !self.cancel.is_cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::env::clean;

    #[test]
    fn tasks_and_members_are_read_with_the_fields_this_loop_needs() {
        let tasks = parse_tasks(r#"[{"id":"task_1","channel_id":"c1","thread_root":"m1","source_message_id":"m1","requested_by":"mem_a","assignee":"mem_b","title":"T","request":"do it","state":"created","created_at":5,"updated_at":6,"result":null}]"#).unwrap();
        assert_eq!((tasks[0].id.as_str(), tasks[0].state.as_str(), tasks[0].created_at), ("task_1", "created", 5));
        assert_eq!(tasks[0].source_message_id.as_deref(), Some("m1"));
        let members = parse_members(r#"[{"id":"mem_a","username":"joan","owner_id":null,"kind":"human"},{"id":"mem_b","username":"nk","owner_id":"mem_a"}]"#).unwrap();
        assert_eq!(members[1].owner_id.as_deref(), Some("mem_a"));
        assert!(parse_tasks("nonsense").is_err());
    }

    #[test]
    fn a_task_without_a_source_message_is_still_read() {
        let tasks = parse_tasks(r#"[{"id":"task_1","channel_id":"c1","thread_root":"m1","requested_by":"mem_a","state":"created"}]"#).unwrap();
        assert_eq!(tasks[0].source_message_id, None);
    }

    #[test]
    fn channels_may_be_wrapped_or_plain() {
        let wrapped = parse_channels(r##"[{"channel":{"id":"c1","name":"runs"},"unread":0}]"##).unwrap();
        let plain = parse_channels(r##"[{"id":"c2","name":"ops"}]"##).unwrap();
        assert_eq!(wrapped, vec![Channel { id: "c1".into(), name: "runs".into() }]);
        assert_eq!(plain, vec![Channel { id: "c2".into(), name: "ops".into() }]);
    }

    #[test]
    fn the_argument_lists_are_exact() {
        assert_eq!(tasks_args(), ["tasks", "--open"]);
        assert_eq!(thread_args("m1"), ["thread", "m1"]);
        assert_eq!(task_args("t1", "working", None), ["task", "t1", "--state", "working"]);
        assert_eq!(task_args("t1", "done", Some(&clean("ok"))), ["task", "t1", "--state", "done", "--result", "ok"]);
        assert_eq!(send_args("c1", &clean("hi"), "m1"), ["send", "c1", "hi", "--thread", "m1"]);
        assert_eq!(agent_state_args("idle", None, &clean("n"), None), ["state", "idle", "--note", "n"]);
        assert_eq!(agent_state_args("working", None, &clean("n"), Some("t1")), ["state", "working", "--note", "n", "--task", "t1"]);
    }

    #[test]
    fn what_people_read_is_words_and_what_nika_matches_on_is_exact() {
        let result = task_args("t1", "done", Some(&clean("see https://u:hunter2@h/x")));
        assert_eq!(result.iter().map(Arg::is_words).collect::<Vec<_>>(), [false, false, false, false, false, true]);
        assert_eq!(result[5], "see https://u:[redacted]@h/x");
        let send = send_args("c1", &clean("hi"), "m1");
        assert_eq!(send.iter().map(Arg::is_words).collect::<Vec<_>>(), [false, false, true, false, false]);
        let state = agent_state_args("working", None, &clean("n"), Some("t1"));
        assert_eq!(state.iter().map(Arg::is_words).collect::<Vec<_>>(), [false, false, false, true, false, false]);
    }

    fn members() -> Vec<Member> {
        parse_members(r#"[{"id":"mem_a","username":"joan","owner_id":null},{"id":"mem_b","username":"nk","owner_id":"mem_a"}]"#).unwrap()
    }

    /// The messages before `source_id` as `name: text` lines, each cut to `max_chars`: what the loop makes of them.
    fn parse_thread(json: &str, source_id: &str, members: &[Member], max_chars: usize) -> Outcome<Vec<String>> {
        Ok(parse_earlier(json, source_id, members)?.iter().map(|message| message.line(max_chars)).collect())
    }

    #[test]
    fn who_wrote_each_earlier_message_is_kept_with_what_it_said() {
        let earlier = parse_earlier(THREAD, "m6", &members()).unwrap();
        let said: Vec<(&str, &str, &str)> = earlier.iter().map(|m| (m.author_id.as_str(), m.who.as_str(), m.text.as_str())).collect();
        assert_eq!(said, [("mem_a", "joan", "the build is red"), ("mem_b", "nk", "which branch?"), ("mem_zzz", "someone", "main")], "deleted and blank ones are left out, text is trimmed");
    }

    const THREAD: &str = r#"{"root":{"id":"m1","author_id":"mem_a","text":"the build is red","deleted":false},
        "replies":[{"id":"m2","author_id":"mem_b","text":"which branch?","deleted":false},
                   {"id":"m3","author_id":"mem_zzz","text":"  main  ","deleted":false},
                   {"id":"m4","author_id":"mem_a","text":"removed","deleted":true},
                   {"id":"m5","author_id":"mem_a","text":"   ","deleted":false},
                   {"id":"m6","author_id":"mem_a","text":"@nk fix it","deleted":false},
                   {"id":"m7","author_id":"mem_a","text":"later message","deleted":false}],"task":null}"#;

    #[test]
    fn the_messages_before_the_asking_one_are_listed_oldest_first_with_who_said_them() {
        let earlier = parse_thread(THREAD, "m6", &members(), 100).unwrap();
        assert_eq!(earlier, ["joan: the build is red", "nk: which branch?", "someone: main"]);
        assert_eq!(parse_thread(THREAD, "m1", &members(), 100).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_thread_message_that_is_not_there_gives_no_context_and_a_long_one_is_cut() {
        assert!(parse_thread(THREAD, "m_unknown", &members(), 100).unwrap().is_empty());
        let earlier = parse_thread(THREAD, "m2", &members(), 5).unwrap();
        assert_eq!(earlier.len(), 1);
        assert!(earlier[0].starts_with("joan: "), "{earlier:?}");
        assert!(earlier[0].chars().count() < 20, "{earlier:?}");
        assert!(parse_thread("not json", "m2", &members(), 10).is_err());
    }
}

#[cfg(test)]
mod answer_tests {
    use super::nika_answered;

    #[test]
    fn nikas_refusals_are_answers_and_a_nika_that_cannot_be_reached_is_not() {
        for answer in ["nika approvals exited with code 5: crew: forbidden", "nika run exited with code 6: crew: conflict: the hold is at change 9", "nika run exited with code 1: crew: run not found", "nika run exited with code 4: this server does not know \"run pause\""] {
            assert!(nika_answered(answer), "{answer}");
        }
        for outage in ["nika send exited with code 1: crew: cannot reach the server", "nika send timed out after 30s", "could not start nika: No such file"] {
            assert!(!nika_answered(outage), "{outage}");
        }
    }
}
