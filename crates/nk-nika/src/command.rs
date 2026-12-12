//! Running the `nika` program as a child process, and building its arguments.
//!
//! This is the one door every word that goes to Nanika leaves by (a message in a thread, a closing
//! line, a question, a state note, a title, the JSON of an action, the address of a delivery) and
//! the one door its failure words come back by. An argument is an [`Arg`]: either **exact** (a
//! verb, a flag, an id, a channel, a folder, a branch, a commit, a number: never altered) or
//! **words**, which are [`Clean`] text, text that has been through the engine's one cleaner
//! (`nk_core::env`: the values of the variables the environment rule drops, the password of an
//! address, a secret query value) and can be made nowhere else. So the launcher cannot be given
//! raw text, and a new maker of text that forgets the cleaner does not compile.
//!
//! What a failed program printed is cleaned whole and only then cut (see [`cleaned_stderr`]).

use nk_core::env::{Clean, Cleaner, clean, process};
use nk_core::{CancelToken, Fault, FaultKind, HumanAsk, Outcome};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

/// Most output we keep from one command's standard output. The rest is read and thrown away so
/// the child never blocks on a full pipe.
const OUTPUT_CAP: usize = 64 * 1024;
/// Most of a command's standard error that is read. It is cleaned whole and then cut to
/// [`OUTPUT_CAP`] characters, so a value that crosses the cut is taken out before it is cut.
const STDERR_READ_CAP: usize = 4 * OUTPUT_CAP;
/// When more standard error came than was read, this many characters at the end of what was read
/// are dropped too: the last of them may be the start of a value whose end was not read.
const STDERR_GUARD: usize = 4 * 1024;
/// How often a running command is checked for exit, timeout and cancel.
const POLL: Duration = Duration::from_millis(20);
/// How long we wait for a killed child's last output.
const LAST_OUTPUT_WAIT: Duration = Duration::from_millis(500);

/// The cleaner of this process's own environment, made once: what a person's words and a `nika`
/// failure's words are cleaned with before they are shown or stored.
pub(crate) fn cleaner() -> &'static Cleaner {
    process()
}

// --------------------------------------------------------------------------- arguments

/// One argument of a `nika` command: exact, or words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arg(Kind);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    /// Not words: never altered.
    Exact(String),
    /// Words that people will read, already cleaned.
    Words(Clean),
}

impl Arg {
    /// A verb or a flag written in the program (`"send"`, `"--thread"`). Only text that is in the
    /// source can be given, so it cannot hold anything from outside.
    pub fn literal(text: &'static str) -> Self {
        Self(Kind::Exact(text.to_string()))
    }

    /// An exact value: an id, a channel, a state, a branch, a commit, a name. It is never altered,
    /// so it is for values that are not words.
    pub fn exact(value: impl Into<String>) -> Self {
        Self(Kind::Exact(value.into()))
    }

    /// A folder or a file, exactly as it is.
    pub fn path(path: &Path) -> Self {
        Self(Kind::Exact(path.display().to_string()))
    }

    /// A number.
    pub fn number(value: u64) -> Self {
        Self(Kind::Exact(value.to_string()))
    }

    /// Words that people will read: a message, a title, a note, a result, a question, the JSON of
    /// an action, the address of a delivery. They are already cleaned, because only cleaned text
    /// can be given.
    pub fn words(text: &Clean) -> Self {
        Self(Kind::Words(text.clone()))
    }

    /// The argument as the program receives it.
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Kind::Exact(text) => text,
            Kind::Words(text) => text.as_str(),
        }
    }

    /// Whether the argument is words (cleaned) and not an exact value.
    pub fn is_words(&self) -> bool {
        matches!(self.0, Kind::Words(_))
    }
}

impl PartialEq<&str> for Arg {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<str> for Arg {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

/// The exact arguments for a list of fixed words: a short way to write a command that has no
/// text in it.
pub(crate) fn literals(items: &[&'static str]) -> Vec<Arg> {
    items.iter().map(|item| Arg::literal(item)).collect()
}

// ------------------------------------------------------------------------- the launcher

/// What a finished `nika` command printed.
#[derive(Debug)]
pub(crate) struct Output {
    pub stdout: String,
}

/// How to start `nika`: the program, and the environment that points it at a server.
#[derive(Clone)]
pub(crate) struct Launcher {
    pub program: PathBuf,
    pub server: Option<String>,
    pub token: Option<String>,
}

impl Launcher {
    /// Runs `nika <args>` and waits for it. `timeout` of `None` waits as long as it
    /// takes (used for `ask --wait`). A cancel or timeout kills the child.
    pub(crate) fn run(&self, args: &[Arg], timeout: Option<Duration>, cancel: Option<&CancelToken>) -> Outcome<Output> {
        self.run_keeping_stderr(args, timeout, cancel).0
    }

    /// Like [`Launcher::run`], and also gives back what the program printed on standard
    /// error, cleaned, even when it was killed or failed. A killed child's pipes close at once, so
    /// waiting for its last output is short and bounded.
    pub(crate) fn run_keeping_stderr(&self, args: &[Arg], timeout: Option<Duration>, cancel: Option<&CancelToken>) -> (Outcome<Output>, Clean) {
        self.run_with_input(args, None, timeout, cancel)
    }

    /// Like [`Launcher::run_keeping_stderr`], and feeds `input` to the program's standard
    /// input (closed straight away when `None`). The input is written on its own thread so a
    /// program that prints before it has read everything cannot stall us. `input` is the run's
    /// events, which the uploader has already cleaned event by event, or a run's patch, which is
    /// the worker's work and is not text to clean.
    pub(crate) fn run_with_input(
        &self,
        args: &[Arg],
        input: Option<Vec<u8>>,
        timeout: Option<Duration>,
        cancel: Option<&CancelToken>,
    ) -> (Outcome<Output>, Clean) {
        let verb = args.first().map(Arg::as_str).unwrap_or("");
        let mut command = Command::new(&self.program);
        command
            .args(args.iter().map(Arg::as_str))
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The new names, and for this release the old two with the same values, so that an old
        // `nika` and a new `nika` both find them.
        if let Some(server) = &self.server {
            command.env("NIKA_SERVER", server).env("CREW_SERVER", server);
        }
        if let Some(token) = &self.token {
            command.env("NIKA_TOKEN", token).env("CREW_TOKEN", token);
        }
        let mut child = match spawn_with_retry(&mut command) {
            Ok(child) => child,
            Err(e) => {
                let fault = Fault::io(self.redact(&format!("cannot start {}: {e}", self.program.display())).into_string());
                return (Err(fault), Clean::empty());
            }
        };
        if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
            // A program that exits early closes the pipe; the write error is then expected.
            thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            });
        }
        let out = child.stdout.take().map(|pipe| reader(pipe, OUTPUT_CAP));
        let err = child.stderr.take().map(|pipe| reader(pipe, STDERR_READ_CAP));

        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(e) => return (Err(Fault::io(format!("nika {verb}: cannot wait for the program: {e}"))), Clean::empty()),
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                stop(&mut child);
                let stderr = collect_briefly(err);
                return (Err(Fault::new(FaultKind::Cancelled, format!("nika {verb} cancelled"))), stderr);
            }
            if timeout.is_some_and(|t| started.elapsed() >= t) {
                stop(&mut child);
                let stderr = collect_briefly(err);
                return (Err(Fault::new(FaultKind::Timeout, format!("nika {verb} timed out"))), stderr);
            }
            thread::sleep(POLL);
        };

        let stdout = out.and_then(|rx| rx.recv().ok()).unwrap_or_default();
        let stderr = err.and_then(|rx| rx.recv().ok()).map(|captured| cleaned_stderr(&captured)).unwrap_or_default();
        if status.success() {
            return (Ok(Output { stdout: String::from_utf8_lossy(&stdout.bytes).into_owned() }), stderr);
        }
        let code = status.code().map_or_else(|| "a signal".to_string(), |c| format!("code {c}"));
        let tail = stderr.last_lines(3, " / ");
        (Err(Fault::io(self.redact(&format!("nika {verb} exited with {code}: {tail}")).into_string())), stderr)
    }

    /// Removes the token from text that may be shown or stored, and then whatever the engine's one
    /// cleaner knows: a dropped value, the password of an address, a secret query value. Every
    /// failure of a `nika` command comes back through here, so a credentialed address in its words
    /// is cleaned whoever shows it. What comes back is [`Clean`], the type everything that sends
    /// words out takes.
    pub(crate) fn redact(&self, text: &str) -> Clean {
        self.redact_with(text, cleaner())
    }

    /// [`Launcher::redact`] with the cleaner given.
    pub(crate) fn redact_with(&self, text: &str, cleaner: &Cleaner) -> Clean {
        let without_token = match self.token.as_deref() {
            Some(token) if !token.is_empty() => text.replace(token, "***"),
            _ => text.to_string(),
        };
        cleaner.clean(&without_token)
    }
}

/// Starts the command. A program file that was only just written can be briefly busy
/// ("text file busy"); that is retried a few times.
fn spawn_with_retry(command: &mut Command) -> std::io::Result<Child> {
    let mut tries = 0;
    loop {
        match command.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 10 => {
                tries += 1;
                thread::sleep(Duration::from_millis(20));
            }
            other => return other,
        }
    }
}

/// Kills the child and reaps it. The output readers are left to end on their own.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// What a pipe held, and whether there was more than was kept.
#[derive(Default)]
pub(crate) struct Captured {
    bytes: Vec<u8>,
    /// More came than was kept.
    cut: bool,
}

/// Reads a pipe on its own thread, keeping at most `cap` bytes; what it held arrives on the
/// returned channel.
fn reader(source: impl Read + Send + 'static, cap: usize) -> Receiver<Captured> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let _ = tx.send(read_capped(source, cap));
    });
    rx
}

/// What a killed child's standard error held, cleaned, waiting a short while for it.
fn collect_briefly(pipe: Option<Receiver<Captured>>) -> Clean {
    pipe.and_then(|rx| rx.recv_timeout(LAST_OUTPUT_WAIT).ok()).map(|captured| cleaned_stderr(&captured)).unwrap_or_default()
}

/// Reads to the end, keeping at most `cap` bytes.
fn read_capped(mut source: impl Read, cap: usize) -> Captured {
    let mut kept = Captured::default();
    let mut buf = [0u8; 4096];
    loop {
        match source.read(&mut buf) {
            Ok(0) | Err(_) => return kept,
            Ok(n) => {
                let room = cap.saturating_sub(kept.bytes.len());
                kept.bytes.extend_from_slice(&buf[..n.min(room)]);
                kept.cut |= n > room;
            }
        }
    }
}

/// What a failed program printed on standard error, **cleaned whole, and only then cut**: a value
/// that crosses the cut would otherwise leave a piece of itself behind. When more came than was
/// read, the end of what was read is dropped as well, since it may be the start of a value whose
/// end was never read.
pub(crate) fn cleaned_stderr(captured: &Captured) -> Clean {
    let whole = clean(&String::from_utf8_lossy(&captured.bytes));
    let room = if captured.cut { whole.chars().count().saturating_sub(STDERR_GUARD) } else { usize::MAX };
    whole.clip(room.min(OUTPUT_CAP))
}

impl Captured {
    /// What was kept, for a reader that wants the bytes (standard output).
    #[cfg(test)]
    pub(crate) fn from_bytes(bytes: &[u8], cut: bool) -> Self {
        Self { bytes: bytes.to_vec(), cut }
    }
}

// ------------------------------------------------------------ argument builders

/// `nika send <channel> <text> [--thread <id>]`.
pub(crate) fn send_args(channel: &str, text: &Clean, thread: Option<&str>) -> Vec<Arg> {
    let mut args = vec![Arg::literal("send"), Arg::exact(channel), Arg::words(text)];
    if let Some(thread) = thread {
        args.push(Arg::literal("--thread"));
        args.push(Arg::exact(thread));
    }
    args
}

/// `nika state <state> [--reason R] --note N`.
pub(crate) fn state_args(state: &str, reason: Option<&str>, note: &Clean) -> Vec<Arg> {
    let mut args = vec![Arg::literal("state"), Arg::exact(state)];
    if let Some(reason) = reason {
        args.push(Arg::literal("--reason"));
        args.push(Arg::exact(reason));
    }
    args.push(Arg::literal("--note"));
    args.push(Arg::words(note));
    args
}

/// A comma cannot appear inside one `--options` value, so it becomes a semicolon.
pub(crate) fn option_label(option: &str) -> String {
    option.replace(',', ";")
}

/// A question to put to a person through Nanika. Its words are cleaned text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub title: Clean,
    pub detail: Clean,
    /// The buttons offered. May be empty when `allow_text` is set.
    pub options: Vec<Clean>,
    /// Whether a free-text answer is accepted. A question with no options always accepts one.
    pub allow_text: bool,
    /// The channel (a `#name` or an id) the question belongs to.
    pub channel: Option<String>,
    /// The thread (a message id) the question belongs to. Clients show it there.
    pub thread: Option<String>,
}

/// `nika ask <title> --kind question [--detail D] [--options a,b] [--text] [--channel C]
/// [--thread T] --wait`.
pub(crate) fn question_args(question: &Question) -> Vec<Arg> {
    let mut args = vec![Arg::literal("ask"), Arg::words(&question.title), Arg::literal("--kind"), Arg::literal("question")];
    if !question.detail.is_empty() {
        args.push(Arg::literal("--detail"));
        args.push(Arg::words(&question.detail));
    }
    if !question.options.is_empty() {
        let labels: Vec<String> = question.options.iter().map(|o| option_label(o)).collect();
        args.push(Arg::literal("--options"));
        // The labels are cleaned text with its commas turned to semicolons: still cleaned, and
        // cleaned again as the whole list.
        args.push(Arg::words(&clean(&labels.join(","))));
    }
    if question.allow_text || question.options.is_empty() {
        args.push(Arg::literal("--text"));
    }
    if let Some(channel) = &question.channel {
        args.push(Arg::literal("--channel"));
        args.push(Arg::exact(channel));
    }
    if let Some(thread) = &question.thread {
        args.push(Arg::literal("--thread"));
        args.push(Arg::exact(thread));
    }
    args.push(Arg::literal("--wait"));
    args
}

/// The question the engine's `HumanAsk` stands for: free text only when it offers no options. Its
/// words are cleaned here, where they become a question.
pub(crate) fn question_for(ask: &HumanAsk, channel: Option<String>, thread: Option<String>) -> Question {
    Question {
        title: clean(&ask.title),
        detail: clean(&ask.detail),
        options: ask.options.iter().map(|option| clean(option)).collect(),
        allow_text: false,
        channel,
        thread,
    }
}

/// `nika approvals withdraw <id>`.
pub(crate) fn withdraw_args(approval: &str) -> Vec<Arg> {
    vec![Arg::literal("approvals"), Arg::literal("withdraw"), Arg::exact(approval)]
}

/// `nika run create --id <run> --title <title> --started-at <ms> [--task T] [--channel C]
/// [--thread M]`.
pub(crate) fn run_create_args(run: &str, title: &Clean, started_ms: u64, task: Option<&str>, channel: Option<&str>, thread: Option<&str>) -> Vec<Arg> {
    let mut args = vec![Arg::literal("run"), Arg::literal("create"), Arg::literal("--id"), Arg::exact(run), Arg::literal("--title"), Arg::words(title)];
    args.push(Arg::literal("--started-at"));
    args.push(Arg::number(started_ms));
    for (flag, value) in [("--task", task), ("--channel", channel), ("--thread", thread)] {
        if let Some(value) = value {
            args.push(Arg::exact(flag));
            args.push(Arg::exact(value));
        }
    }
    args
}

/// `nika run append <run>`: the events are given on standard input, one JSON object per line.
pub(crate) fn run_append_args(run: &str) -> Vec<Arg> {
    vec![Arg::literal("run"), Arg::literal("append"), Arg::exact(run)]
}

/// `nika run show <run>`.
pub(crate) fn run_show_args(run: &str) -> Vec<Arg> {
    vec![Arg::literal("run"), Arg::literal("show"), Arg::exact(run)]
}

/// The approval id `nika ask` prints alone on a line of standard error.
pub(crate) fn approval_id_from(stderr: &str) -> Option<String> {
    stderr.lines().map(str::trim).find(|l| !l.is_empty() && !l.contains(char::is_whitespace)).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn cleaner_for(vars: &[(&str, &str)]) -> Cleaner {
        Cleaner::from_vars(vars.iter().map(|(a, b)| (OsString::from(a), OsString::from(b))))
    }

    #[test]
    fn send_adds_the_thread_only_when_known() {
        assert_eq!(send_args("#ops", &clean("hi"), None), ["send", "#ops", "hi"]);
        assert_eq!(send_args("#ops", &clean("hi"), Some("msg_1")), ["send", "#ops", "hi", "--thread", "msg_1"]);
    }

    #[test]
    fn state_carries_reason_and_note() {
        assert_eq!(state_args("blocked", Some("question"), &clean("n")), ["state", "blocked", "--reason", "question", "--note", "n"]);
        assert_eq!(state_args("done", None, &clean("n")), ["state", "done", "--note", "n"]);
    }

    #[test]
    fn ask_lists_options_without_commas_and_waits() {
        let ask = HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: "d".into(), options: vec!["try again".into(), "stop, now".into()] };
        assert_eq!(
            question_args(&question_for(&ask, None, None)),
            ["ask", "Out of attempts", "--kind", "question", "--detail", "d", "--options", "try again,stop; now", "--wait"]
        );
    }

    #[test]
    fn ask_without_options_accepts_free_text_and_skips_empty_detail() {
        let ask = HumanAsk { ask_id: "a1".into(), title: "t".into(), detail: String::new(), options: vec![] };
        assert_eq!(question_args(&question_for(&ask, None, None)), ["ask", "t", "--kind", "question", "--text", "--wait"]);
    }

    #[test]
    fn a_question_in_a_thread_names_its_channel_and_thread_and_may_allow_text_beside_options() {
        let question = Question {
            title: clean("Run this plan?"),
            detail: Clean::empty(),
            options: vec![clean("run"), clean("stop")],
            allow_text: true,
            channel: Some("chan_1".into()),
            thread: Some("msg_9".into()),
        };
        assert_eq!(
            question_args(&question),
            ["ask", "Run this plan?", "--kind", "question", "--options", "run,stop", "--text", "--channel", "chan_1", "--thread", "msg_9", "--wait"]
        );
    }

    #[test]
    fn the_approval_id_is_the_first_single_word_line_of_standard_error() {
        assert_eq!(approval_id_from("\napr_01ABC\nwarning: slow\n"), Some("apr_01ABC".to_string()));
        assert_eq!(approval_id_from("some words only\n"), None);
        assert_eq!(approval_id_from(""), None);
    }

    #[test]
    fn withdraw_names_the_approval() {
        assert_eq!(withdraw_args("apr_1"), ["approvals", "withdraw", "apr_1"]);
    }

    #[test]
    fn run_commands_name_the_id_title_start_and_every_place_the_link_has() {
        assert_eq!(
            run_create_args("run_1", &clean("T"), 5, None, Some("#runs"), None),
            ["run", "create", "--id", "run_1", "--title", "T", "--started-at", "5", "--channel", "#runs"]
        );
        assert_eq!(
            run_create_args("run_1", &clean("T"), 5, Some("task_1"), Some("chan_1"), Some("msg_1")),
            ["run", "create", "--id", "run_1", "--title", "T", "--started-at", "5", "--task", "task_1", "--channel", "chan_1", "--thread", "msg_1"]
        );
        assert_eq!(run_append_args("run_1"), ["run", "append", "run_1"]);
        assert_eq!(run_show_args("run_1"), ["run", "show", "run_1"]);
    }

    #[test]
    fn redact_hides_the_token() {
        let launcher = Launcher { program: "crew".into(), server: None, token: Some("tok-123".into()) };
        assert_eq!(launcher.redact("bad tok-123 here"), "bad *** here");
    }

    #[test]
    fn last_lines_keeps_the_end() {
        assert_eq!(clean("a\n\nb\nc\nd\n").last_lines(2, " / "), "c / d");
    }

    // ---------------------------------------------------------- round 7: the words are cleaned

    #[test]
    fn a_nika_failures_words_are_cleaned_of_a_dropped_value_and_of_an_address_with_a_password_and_of_the_token() {
        let launcher = Launcher { program: "crew".into(), server: None, token: Some("tok-123".into()) };
        let cleaner = cleaner_for(&[("GH_TOKEN", "ghp_0123456789abcdef")]);
        let shown = launcher.redact_with("nika send exited with code 1: tok-123 refused ghp_0123456789abcdef via https://u:hunter2@proxy.example:8080/", &cleaner);
        assert_eq!(shown, "nika send exited with code 1: *** refused [redacted] via https://u:[redacted]@proxy.example:8080/");
        // And by the plain `redact`, whatever this process's environment holds, a password in an address goes.
        assert_eq!(launcher.redact("via https://u:hunter2@proxy.example/"), "via https://u:[redacted]@proxy.example/");
    }

    // ---------------------------------------------------------- round 8: words are a type

    #[test]
    fn an_argument_is_exact_or_words_and_only_words_hold_cleaned_text() {
        let words = Arg::words(&clean("https://u:hunter2@h/x"));
        assert!(words.is_words());
        assert_eq!(words, "https://u:[redacted]@h/x");
        for exact in [Arg::literal("send"), Arg::exact("chan_1"), Arg::path(Path::new("/Users/example/dev/crew")), Arg::number(5)] {
            assert!(!exact.is_words());
        }
        assert_eq!(Arg::number(5), "5");
        assert_eq!(Arg::path(Path::new("/w/run_1")), "/w/run_1");
        assert_eq!(literals(&["tasks", "--open"]), ["tasks", "--open"]);
    }

    #[test]
    fn the_words_of_a_command_are_cleaned_and_a_channel_an_id_a_folder_or_a_branch_never_is() {
        // What a dropped variable holds can look like a folder or an id: only words are cleaned.
        let cleaner = cleaner_for(&[("NK_RUNS", "/Users/example/.alluka/engine/runs"), ("GH_TOKEN", "ghp_0123456789abcdef")]);
        let secret = "ghp_0123456789abcdef";
        let words = cleaner.clean(&format!("the token {secret} /Users/example/.alluka/engine/runs/run_1"));
        let send = send_args("chan_1", &words, Some("msg_9"));
        assert_eq!(send, ["send", "chan_1", "the token [redacted] [redacted]/run_1", "--thread", "msg_9"]);
        let exact = Arg::exact(secret);
        assert_eq!(exact.as_str(), secret, "an exact value is never altered, whatever it looks like");
        let question = Question {
            title: cleaner.clean(secret),
            detail: cleaner.clean(secret),
            options: vec![cleaner.clean("run"), cleaner.clean(secret)],
            allow_text: false,
            channel: Some("chan_1".into()),
            thread: None,
        };
        let args = question_args(&question);
        assert_eq!((args[1].as_str(), args[5].as_str(), args[7].as_str()), ("[redacted]", "[redacted]", "run,[redacted]"));
    }

    #[test]
    fn the_standard_error_of_a_failed_program_is_cleaned_whole_and_then_cut() {
        // A password that starts just before the cut of what is kept: cut first, "hunte" is left.
        let mut text = "x".repeat(OUTPUT_CAP - 20);
        text.push_str(" https://u:hunter2@host.example/x.git and then some more words after the address");
        let kept = cleaned_stderr(&Captured::from_bytes(text.as_bytes(), false));
        assert!(!kept.contains("hunte"), "no piece of the password is left at the cut");
        assert!(kept.chars().count() <= OUTPUT_CAP);
        // More came than was read: the end of what was read may be the start of a value.
        let mut long = "y".repeat(STDERR_READ_CAP - 12);
        long.push_str(" https://u:hunt");
        let kept = cleaned_stderr(&Captured::from_bytes(long.as_bytes(), true));
        assert!(!kept.contains("hunt") && !kept.contains("https://u:"), "the unfinished end is dropped");
        // Short and complete: kept whole.
        assert_eq!(cleaned_stderr(&Captured::from_bytes(b"one\ntwo\n", false)), "one\ntwo\n");
    }
}
