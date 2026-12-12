//! Keeps secrets out of events. This is the worker's own use of the engine's one cleaner
//! (`nk_core::env::Cleaner` and `Door`, which also stand at the run log's door and in front of the
//! `nika` program): the values of the variables the environment rule drops, the password of any
//! `scheme://user:password@host` a tool printed, and the value of any secret query item of a
//! printed address (`?token=…`) are replaced wherever they would be written.
//!
//! What is taken out, exactly (the words of `nk_core::env`'s cleaner):
//!
//! - the value of a variable the rule drops or lets through **by its name**, when it is eight
//!   characters or longer. A shorter one is too likely to be an ordinary word (a variable that holds
//!   `plan` would change every "plan" the worker writes, and that text goes on to the planner), so it
//!   is left; `nk doctor` and `nk serve check` name the variables concerned;
//! - the value of a variable the rule drops **only because it holds an address**: the whole value,
//!   and its password part (or secret query value) wherever it stands alone in the text, when that
//!   part is eight characters or longer;
//! - in any text: the password of every printed `scheme://user:password@host` (whatever its length:
//!   the pattern says it is a password) and the value of every printed address's query item whose
//!   name says it carries a secret, whether or not a variable held the address;
//! - values of variables whose name merely has a secret-looking word in it (`KEY`, `TOKEN`, …),
//!   when they are eight characters or longer.
//!
//! Text is cleaned **before** anything cuts it short (see `parse.rs`), so a long value cannot
//! survive as a piece of what was kept. A value split across two pieces of what the worker said is
//! taken out too: the redactor is a `Door`, and remembers the end of the last piece.

use nk_core::EventKind;
use nk_core::Runtime;
use nk_core::env::{Cleaner, Door};
use std::ffi::OsString;

/// Replaces known secret values with `[redacted]`.
pub(crate) struct Redactor {
    door: Door,
}

impl Redactor {
    /// Built for a worker that starts with the environment `vars` (this process's own, in
    /// practice): the values of every variable the environment rule drops or lets through, by name
    /// or because its value holds a secret address, and of every variable whose name looks like a
    /// secret (see the module's words for the lengths). A value the child never got cannot come
    /// back through the log. Which values these are does not depend on the runtime or on the names
    /// the person lets through: a sensitive name that is let through is still sensitive.
    pub(crate) fn for_worker(vars: impl IntoIterator<Item = (OsString, OsString)>, _runtime: Runtime, _pass_env: &[String]) -> Self {
        Self { door: Door::new(Cleaner::from_vars(vars)) }
    }

    /// Built from explicit `(name, value)` pairs.
    #[cfg(test)]
    pub(crate) fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self::for_worker(pairs.into_iter().map(|(n, v)| (OsString::from(n), OsString::from(v))), Runtime::Claude, &[])
    }

    /// The text with every secret value replaced, the password of every address in it that holds one
    /// (whatever its length: the pattern says it is a password), and the value of every secret query
    /// item of an address in it.
    pub(crate) fn text(&self, text: &str) -> String {
        self.door.cleaner().text(text)
    }

    /// A worker's end with the words in it cleaned: a crash's message holds what the provider said
    /// (and what the program's stderr said), and the parts were cleaned before they were joined and
    /// cut; this pass catches a value that the join itself made whole.
    pub(crate) fn exit(&self, exit: nk_core::WorkerExit) -> nk_core::WorkerExit {
        match exit {
            nk_core::WorkerExit::Crashed { exit_code, detail } => nk_core::WorkerExit::Crashed { exit_code, detail: self.text(&detail) },
            other => other,
        }
    }

    /// The event with its free-text fields cleaned. What the worker said and what a tool printed are
    /// pieces of a stream: the end of the last piece is remembered, so a value split across two
    /// pieces is taken out of both.
    pub(crate) fn kind(&self, kind: EventKind) -> EventKind {
        self.door.kind(None, None, kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    fn os(items: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        items.iter().map(|(a, b)| (OsString::from(a), OsString::from(b))).collect()
    }

    #[test]
    fn secret_values_are_replaced_and_ordinary_variables_are_not() {
        let r = Redactor::from_pairs(pairs(&[
            ("ANTHROPIC_API_KEY", "sk-live-abcdef123456"),
            ("HOME", "/Users/example"),
            ("SHORT_TOKEN", "abc"),
        ]));
        assert_eq!(r.text("key sk-live-abcdef123456 in /Users/example abc"), "key [redacted] in /Users/example abc");
    }

    #[test]
    fn a_secret_inside_a_tool_call_summary_is_hidden() {
        let r = Redactor::from_pairs(pairs(&[("GH_TOKEN", "ghp_0123456789")]));
        let kind = EventKind::ToolCall {
            call_id: "1".into(),
            tool: "Bash".into(),
            summary: "curl -H ghp_0123456789 x".into(),
        };
        match r.kind(kind) {
            EventKind::ToolCall { summary, .. } => assert_eq!(summary, "curl -H [redacted] x"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn the_value_of_a_variable_the_rule_dropped_by_value_is_taken_out_of_what_a_tool_printed() {
        let vars = os(&[("PATH", "/bin"), ("DATABASE_URL", "postgres://app:hunter2pw@db.internal/app"), ("FEED", "https://h.example/x?token=abc123def456")]);
        let r = Redactor::for_worker(vars, Runtime::Claude, &[]);
        let printed = "$ cat .env\nDATABASE_URL=postgres://app:hunter2pw@db.internal/app\nFEED=https://h.example/x?token=abc123def456\nPATH=/bin";
        let shown = r.text(printed);
        assert!(!shown.contains("hunter2pw") && !shown.contains("abc123def456"), "{shown}");
        assert!(shown.contains("PATH=/bin") && shown.contains("DATABASE_URL=[redacted]"), "{shown}");
    }

    #[test]
    fn the_value_of_a_variable_the_rule_dropped_by_name_is_taken_out_even_when_its_name_has_no_secret_word() {
        let vars = os(&[("CREW_SERVER", "https://crew.internal.example"), ("AWS_REGION", "eu-central-1"), ("NK_NOTE", "xyz"), ("GREETING", "hello world")]);
        let r = Redactor::for_worker(vars, Runtime::Claude, &[]);
        let shown = r.text("server https://crew.internal.example region eu-central-1 note xyz hello world");
        assert!(!shown.contains("crew.internal") && !shown.contains("eu-central-1"), "{shown}");
        assert!(shown.contains("note xyz hello world"), "a value shorter than eight characters and an ordinary variable stay: {shown}");
    }

    #[test]
    fn a_short_value_is_left_so_the_workers_own_words_are_not_changed() {
        // A parent variable that holds `plan` must not turn every "plan" of a worker's reply (which
        // goes on to the planner) into `[redacted]`.
        let r = Redactor::for_worker(os(&[("NK_NOTE", "plan")]), Runtime::Claude, &[]);
        let said = EventKind::WorkerText { text: "the plan has a plan step".into() };
        assert_eq!(r.kind(said.clone()), said);
        assert_eq!(r.text("the plan"), "the plan");
    }

    #[test]
    fn a_value_split_across_two_pieces_the_worker_said_is_taken_out_of_both() {
        let r = Redactor::for_worker(os(&[("DEPLOY_TOKEN", "tok-0123456789abcdef")]), Runtime::Claude, &[]);
        let say = |text: &str| match r.kind(EventKind::WorkerText { text: text.to_string() }) {
            EventKind::WorkerText { text } => text,
            other => panic!("unexpected {other:?}"),
        };
        let one = say("the token is tok-01234");
        let two = say("56789abcdef, thanks");
        assert!(!format!("{one}{two}").contains("56789abcdef") && !one.contains("tok-0123"), "{one} | {two}");
        assert!(two.ends_with(", thanks"), "{two}");
    }

    #[test]
    fn the_password_of_any_address_a_tool_printed_is_taken_out_even_when_no_variable_held_it() {
        let r = Redactor::for_worker(os(&[("PATH", "/bin")]), Runtime::Codex, &[]);
        let shown = r.text("git clone https://deploy:pw9@git.example/x.git\nand ssh://git@git.example/y.git, pw9 alone stays");
        assert_eq!(shown, "git clone https://deploy:[redacted]@git.example/x.git\nand ssh://git@git.example/y.git, pw9 alone stays");
        let kind = r.kind(EventKind::Note { level: nk_core::Level::Warn, message: "see redis://:s3cr3t@cache/0".into() });
        match kind {
            EventKind::Note { message, .. } => assert_eq!(message, "see redis://:[redacted]@cache/0"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_value_let_through_by_name_is_still_taken_out_of_the_log() {
        let vars = os(&[("DEPLOY_TOKEN", "tok-0123456789")]);
        let r = Redactor::for_worker(vars, Runtime::Claude, &["DEPLOY_TOKEN".to_string()]);
        assert_eq!(r.text("sent tok-0123456789"), "sent [redacted]");
    }

    #[test]
    fn a_crashs_words_are_cleaned_and_another_end_is_left_alone() {
        let r = Redactor::from_pairs(pairs(&[("DEPLOY_TOKEN", "tok-0123456789")]));
        match r.exit(nk_core::WorkerExit::Crashed { exit_code: Some(1), detail: "refused tok-0123456789".into() }) {
            nk_core::WorkerExit::Crashed { exit_code, detail } => assert_eq!((exit_code, detail.as_str()), (Some(1), "refused [redacted]")),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(r.exit(nk_core::WorkerExit::TimedOut), nk_core::WorkerExit::TimedOut);
    }
}
