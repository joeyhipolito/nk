//! Putting a question to a person without waiting for the answer, and looking for the
//! answer later. `nk-crew` only has the waiting kind (`nika ask --wait`), which holds a
//! process until somebody answers. A delivery question can stay open for hours, and the loop
//! has other tasks to serve, so it asks without `--wait`, keeps the question's id, and looks
//! at `nika approvals` on later polls.

use crate::choices::Card;
use nk_core::env::{Clean, clean};
use nk_core::{Fault, Outcome};
use nk_nika::Arg;
use serde::Deserialize;

/// A question as `nika ask` and `nika approvals` print it. Only what this loop reads.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Approval {
    pub id: String,
    /// `pending`, `answered`, `cancelled` or `withdrawn`.
    pub status: String,
    #[serde(default)]
    pub answer: Option<String>,
    /// The member id of whoever answered.
    #[serde(default)]
    pub answered_by: Option<String>,
    /// When it was answered, in milliseconds, as Nanika gives it.
    #[serde(default)]
    pub answered_at: Option<u64>,
}

/// `nika ask <title> --kind question --detail <d> --options a,b [--choices <json> [--summary <s>] --about <word>] --channel C --thread T`:
/// no `--wait` and no free text. Option labels must not contain commas. The title and the detail
/// are words (cleaned text), and so are the labels, which are cleaned as a list. With a `card` the question also says what each
/// answer does; the caller gives one only when this `nika` takes the flags (`Server::takes_choices`), so an older `nika` is never sent them.
pub(crate) fn ask_args(title: &Clean, detail: &Clean, options: &[&str], card: Option<&Card>, channel: &str, thread: &str) -> Vec<Arg> {
    ask_args_text(title, detail, options, false, card, channel, thread)
}

/// [`ask_args`], and with `allow_text` the question also takes a free-text answer (`--text`), as the
/// question about a plan does while feedback is invited.
pub(crate) fn ask_args_text(title: &Clean, detail: &Clean, options: &[&str], allow_text: bool, card: Option<&Card>, channel: &str, thread: &str) -> Vec<Arg> {
    let mut args = vec![Arg::literal("ask"), Arg::words(title), Arg::literal("--kind"), Arg::literal("question")];
    if !detail.is_empty() {
        args.push(Arg::literal("--detail"));
        args.push(Arg::words(detail));
    }
    args.push(Arg::literal("--options"));
    args.push(Arg::words(&clean(&options.join(","))));
    if allow_text {
        args.push(Arg::literal("--text"));
    }
    if let Some(card) = card {
        args.extend(card.flags());
    }
    args.push(Arg::literal("--channel"));
    args.push(Arg::exact(channel));
    args.push(Arg::literal("--thread"));
    args.push(Arg::exact(thread));
    args
}

/// `nika approvals`: every question this agent asked, whatever its status.
pub(crate) fn approvals_args() -> Vec<Arg> {
    vec![Arg::literal("approvals")]
}

/// `nika approvals --id <id>`: the one question. A `nika` that has no `--id` refuses it, and
/// the loop falls back to [`approvals_args`].
pub(crate) fn approvals_one_args(id: &str) -> Vec<Arg> {
    vec![Arg::literal("approvals"), Arg::literal("--id"), Arg::exact(id)]
}

/// `nika approvals withdraw <id>`.
pub(crate) fn withdraw_args(id: &str) -> Vec<Arg> {
    vec![Arg::literal("approvals"), Arg::literal("withdraw"), Arg::exact(id)]
}

/// Reads what `nika ask` printed: one JSON object, the last non-empty line.
pub(crate) fn parse_asked(output: &str) -> Outcome<Approval> {
    let line = output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    serde_json::from_str(line).map_err(|e| Fault::io(format!("nika ask printed something unreadable: {e}")))
}

/// Reads what `nika approvals` printed: a JSON list.
pub(crate) fn parse_approvals(output: &str) -> Outcome<Vec<Approval>> {
    serde_json::from_str(output).map_err(|e| Fault::io(format!("nika approvals printed something unreadable: {e}")))
}

/// A question as the loop looks for it after a restart, when it does not know the question's
/// id: the fields that say which question it is, with the ones [`Approval`] has.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Listed {
    pub id: String,
    pub status: String,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub answered_by: Option<String>,
    #[serde(default)]
    pub answered_at: Option<u64>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub thread_root: Option<String>,
}


/// Reads what `nika approvals` printed as a list with the fields [`Listed`] has.
pub(crate) fn parse_listed(output: &str) -> Outcome<Vec<Listed>> {
    serde_json::from_str(output).map_err(|e| Fault::io(format!("nika approvals printed something unreadable: {e}")))
}

/// Reads what `nika approvals --id <id>` printed: one object, or a list (as the plain
/// listing is), from which the question named `id` is taken. `None` when it is not there.
pub(crate) fn parse_one(output: &str, id: &str) -> Outcome<Option<Approval>> {
    let value: serde_json::Value = serde_json::from_str(output).map_err(|e| Fault::io(format!("nika approvals printed something unreadable: {e}")))?;
    let items = match value {
        serde_json::Value::Array(items) => items,
        other => vec![other],
    };
    for item in items {
        if let Ok(approval) = serde_json::from_value::<Approval>(item)
            && approval.id == id
        {
            return Ok(Some(approval));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_is_aimed_at_the_thread_and_does_not_wait() {
        let args = ask_args(&clean("Deliver this change?"), &clean("details"), &["merge", "leave it"], None, "chan_1", "msg_root");
        assert_eq!(
            args,
            ["ask", "Deliver this change?", "--kind", "question", "--detail", "details", "--options", "merge,leave it", "--channel", "chan_1", "--thread", "msg_root"]
        );
        assert!(!args.iter().any(|a| *a == "--wait" || *a == "--text"));
        assert!(!ask_args(&clean("t"), &Clean::empty(), &["a"], None, "c", "m").iter().any(|a| *a == "--detail"), "an empty detail is left out");
    }

    #[test]
    fn the_title_the_detail_and_the_labels_of_a_question_are_words_and_the_ids_are_exact() {
        let args = ask_args(&clean("t https://u:hunter2@h/x"), &clean("d"), &["merge"], None, "chan_1", "msg_root");
        let words: Vec<bool> = args.iter().map(Arg::is_words).collect();
        assert_eq!(words, [false, true, false, false, false, true, false, true, false, false, false, false]);
        assert_eq!(args[1], "t https://u:[redacted]@h/x");
    }

    #[test]
    fn a_question_and_a_list_of_questions_are_read_with_the_fields_this_loop_needs() {
        let asked = parse_asked("{\"id\":\"apr_1\",\"status\":\"pending\",\"answer\":null,\"answered_by\":null}\n").unwrap();
        assert_eq!(asked, Approval { id: "apr_1".into(), status: "pending".into(), answer: None, answered_by: None, answered_at: None });
        let listed = parse_approvals(
            r#"[{"id":"apr_1","status":"answered","answer":"merge","answered_by":"mem_joan","answered_by_username":"joan","title":"x"},{"id":"apr_2","status":"pending"}]"#,
        )
        .unwrap();
        assert_eq!(listed[0].answer.as_deref(), Some("merge"));
        assert_eq!(listed[0].answered_by.as_deref(), Some("mem_joan"));
        assert_eq!(listed[1].answer, None);
        assert!(parse_asked("nonsense").is_err());
        assert!(parse_approvals("{}").is_err());
    }

    #[test]
    fn one_question_is_read_from_an_object_or_from_a_list() {
        let object = r#"{"id":"apr_2","status":"answered","answer":"run","answered_by":"mem_joan"}"#;
        assert_eq!(parse_one(object, "apr_2").unwrap().map(|a| a.status), Some("answered".to_string()));
        assert_eq!(parse_one(object, "apr_9").unwrap(), None, "an object for another question is not this one");
        let list = r#"[{"id":"apr_1","status":"pending"},{"id":"apr_2","status":"answered","answer":"stop"}]"#;
        assert_eq!(parse_one(list, "apr_2").unwrap().and_then(|a| a.answer), Some("stop".to_string()));
        assert_eq!(parse_one("[]", "apr_2").unwrap(), None);
        assert!(parse_one("nonsense", "apr_2").is_err());
        assert_eq!(approvals_one_args("apr_2"), ["approvals", "--id", "apr_2"]);
    }

    #[test]
    fn a_listing_keeps_the_title_and_the_thread_that_say_which_question_it_is() {
        let listed = parse_listed(r#"[{"id":"apr_1","status":"pending","title":"Run this plan?","thread_root":"msg_root","kind":"question"},{"id":"apr_2","status":"answered"}]"#).unwrap();
        assert_eq!((listed[0].title.as_str(), listed[0].thread_root.as_deref()), ("Run this plan?", Some("msg_root")));
        assert_eq!((listed[1].title.as_str(), listed[1].thread_root.as_deref()), ("", None));
        assert_eq!(listed[0].id, "apr_1");
    }

    #[test]
    fn the_plan_question_takes_free_text_only_while_feedback_is_invited_and_never_waits() {
        let with = ask_args_text(&clean("Run this plan?"), &Clean::empty(), &["run", "stop"], true, None, "chan_1", "msg_root");
        assert_eq!(with, ["ask", "Run this plan?", "--kind", "question", "--options", "run,stop", "--text", "--channel", "chan_1", "--thread", "msg_root"]);
        let without = ask_args_text(&clean("Run this plan?"), &Clean::empty(), &["run", "stop"], false, None, "chan_1", "msg_root");
        assert_eq!(without, ["ask", "Run this plan?", "--kind", "question", "--options", "run,stop", "--channel", "chan_1", "--thread", "msg_root"]);
        assert!(!with.iter().any(|a| *a == "--wait"));
    }

    #[test]
    fn the_time_a_question_was_answered_is_read_when_nika_gives_it() {
        let listed = parse_listed(r#"[{"id":"apr_1","status":"answered","answer":"run","answered_by":"mem_joan","answered_at":1700000000123},{"id":"apr_2","status":"pending"}]"#).unwrap();
        assert_eq!(listed[0].answered_at, Some(1_700_000_000_123));

        assert_eq!(listed[1].answered_at, None);
    }

    #[test]
    fn the_other_commands_are_exact() {
        assert_eq!(approvals_args(), ["approvals"]);
        assert_eq!(withdraw_args("apr_1"), ["approvals", "withdraw", "apr_1"]);
    }
}
