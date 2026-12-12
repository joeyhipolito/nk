//! Shows a run in Nanika, the team chat app, and asks people through it.
//!
//! [`NikaLink`] is a [`Reporter`]: it turns run events into a thread of short messages and
//! keeps the agent's state current. It also sends the run's whole event trace to the Nanika
//! server (`nika run create` and `nika run append`), so a teammate on another machine can
//! see the timeline, and, when it is given a [`PatchSource`], the run's change as one
//! unified diff (`nika run patch`). When the run records its place, that goes to the server
//! too (`nika run place`), and while a run works the agent's state says which folder,
//! repository and branch it is working in. A run that is resumed joins part-way:
//! [`NikaLink::catch_up`] gives the link the run's whole log, so the place is sent whole, the
//! agent's first state after the restart says where it works, and the uploader asks Nanika what it
//! holds and sends what the dead process never got confirmed. It is also a
//! [`HumanGate`]: it asks a person with
//! `nika ask --wait` and returns the answer. [`NikaLink::say`] puts one more line of the
//! caller's own in the run's thread, in order with the run's messages. [`NikaCli`] is the plain
//! way to run any other `nika` command, and to put a [`Question`] to a person. Everything goes
//! through the `nika` program; nothing here talks to the network itself.
//!
//! **Stopping a run from Nanika.** [`NikaCli::control`] asks what this agent is asked to do about
//! its runs (`nika run control --json`) and [`NikaCli::stop_seen`] says a request to stop is
//! received (`nika run stop-seen`); both have a short limit of their own, and a `nika` or a
//! server that does not know them is [`ControlError::NotAvailable`], told apart from a failed
//! question. For a stop that came with no names (the run's agent can no longer see it),
//! [`NikaLink::run_unseen`] makes the link send the run's end as one batch, once. A question that
//! is withdrawn because its run was stopped is withdrawn with the same short limit.
//!
//! **Words are a type.** Every argument of a `nika` command is an [`Arg`]: exact (an id, a
//! channel, a folder, a branch, a commit, a number: never altered) or words, which are
//! [`Clean`] text, text that has been through the engine's one cleaner (`nk_core::env`) and that
//! only the cleaner can make. A function that shortens text takes cleaned text and gives cleaned
//! text back. So a dropped value, the password of an address or a secret query value cannot reach
//! a thread, a state note, a title, an action, an address or the run's trace by being forgotten,
//! and text that comes from a failed program is cleaned whole and only then cut. The events the
//! uploader sends are cleaned event by event as well.
#![forbid(unsafe_code)]

mod ask_run;
mod command;
mod control;
mod message;
mod patch;
mod place;
mod presenter;
pub mod titles;
mod upload;
pub mod words;

pub use ask_run::{AskFlags, help_names_choices_on_ask, help_names_run_on_ask};
pub use command::{Arg, Question};
pub use control::{AgentControl, CONTROL_LIMIT, ControlError, HoldAsked, HoldError, RunEnd, StopAsked};
pub use nk_core::env::Clean;
pub use patch::{DeliveryHow, PatchDiff, PatchRequest, PatchSource};

use command::{Launcher, approval_id_from, cleaner, literals, option_label, question_args, question_for, send_args, state_args, withdraw_args};
use nk_core::{CancelToken, Event, EventKind, Fault, FaultKind, HumanAnswer, HumanAsk, HumanGate, Outcome, Reporter, RunId};
use presenter::{Action, Presenter};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use upload::Uploader;

/// How long a `send` or `state` command may run before it is killed. Questions wait
/// without a limit.
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// How long uploading waits after a failed try before the next one (and the pause grows
/// when it keeps failing).
const DEFAULT_UPLOAD_PAUSE: Duration = Duration::from_secs(2);

/// How many times [`NikaLink::flush`] tries to send what is left before it gives up.
const DEFAULT_UPLOAD_TRIES: u32 = 5;

/// The longest message we post, in characters. A real Nanika server refuses a message over
/// 20,000 characters, and a refused root post would lose the run's thread, so a longer
/// text is cut instead.
const POST_MAX: usize = 19_000;

/// Where and how to reach Nanika.
#[derive(Clone)]
pub struct NikaConfig {
    /// The `nika` program: a path, or a bare name found on `PATH`.
    pub program: PathBuf,
    /// The channel run threads are posted in: a `#name` or a channel id.
    pub channel: String,
    /// Passed to the program as `CREW_SERVER` when set. Otherwise its own settings apply.
    pub server: Option<String>,
    /// Passed to the program as `CREW_TOKEN` when set. Never logged or put in an error.
    pub token: Option<String>,
    /// How long a posting command may run before it is killed.
    pub command_timeout: Duration,
    /// A thread that already exists (a message id in `channel`). When set, the run does not
    /// start a thread of its own: everything it says, and every question it asks, goes there.
    pub thread: Option<String>,
    /// The Nanika task this run belongs to (a task id). Sent along when the run is created
    /// on the server, so the run shows with its task.
    pub task: Option<String>,
    /// Whether the run's events are also sent to the Nanika server. On by default; turn it
    /// off to keep only the thread messages. The run's patch and its place go with them, so
    /// this is also the switch for those.
    pub upload: bool,
    /// The pause after a failed upload before the next try. It doubles while failures
    /// continue, up to 16 times this.
    pub upload_pause: Duration,
    /// How many tries [`NikaLink::flush`] makes before it gives up on events Nanika would not
    /// take. The local log always has them.
    pub upload_tries: u32,
    /// Whether the end of the run is announced: the "Run accepted" message in the thread and
    /// the agent's `done`, `error` or `idle` state. On by default. A caller that closes the
    /// run in its own words (`nk serve` does) turns it off. The end event is still uploaded.
    pub announce_end: bool,
    /// Whether the link sets the agent's state (`working`, `blocked`, ...) as the run's events come. On by default. A caller that
    /// keeps more than one run in motion turns it off ([`NikaConfig::without_agent_state`]): the agent has ONE state, and it
    /// is the caller's to work out from all the runs. The thread's messages and the upload are not touched by it.
    pub agent_state: bool,
    /// Where the run's change comes from. `None` (the default) sends no patch. The link
    /// never calls git: the caller gives it this function.
    pub patch_source: Option<PatchSource>,
    /// The name of the work this link's run is for. When set, a question the link puts to a person with
    /// `nika ask --wait` is titled with it in front (`"Add the parser": Out of attempts`), so that a person with five
    /// waiting questions can tell them apart. The thread's own lines keep the engine's title. `None` (the default) sends the
    /// engine's title as it is.
    pub question_name: Option<String>,
}

impl NikaConfig {
    /// A config that uses the program's own server and token settings, starts a new
    /// thread for each run, announces the run's end, and uploads the run's events.
    pub fn new(program: impl Into<PathBuf>, channel: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            channel: channel.into(),
            server: None,
            token: None,
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
            thread: None,
            task: None,
            upload: true,
            upload_pause: DEFAULT_UPLOAD_PAUSE,
            upload_tries: DEFAULT_UPLOAD_TRIES,
            announce_end: true,
            agent_state: true,
            patch_source: None,
            question_name: None,
        }
    }

    /// Reports into the existing thread `root` instead of starting a new one.
    #[must_use]
    pub fn in_thread(mut self, root: impl Into<String>) -> Self {
        self.thread = Some(root.into());
        self
    }

    /// Ties the run to the Nanika task `id`.
    #[must_use]
    pub fn for_task(mut self, id: impl Into<String>) -> Self {
        self.task = Some(id.into());
        self
    }

    /// Turns off sending the run's events (and its patch and place) to the Nanika server.
    #[must_use]
    pub fn without_upload(mut self) -> Self {
        self.upload = false;
        self
    }

    /// Leaves the end of the run to the caller: no "Run accepted" message and no final
    /// agent state. The end event is still uploaded.
    #[must_use]
    pub fn without_end_announcement(mut self) -> Self {
        self.announce_end = false;
        self
    }

    /// Leaves the agent's state to the caller: the link posts and uploads as ever but never sets the agent's state (see
    /// [`NikaConfig::agent_state`]).
    #[must_use]
    pub fn without_agent_state(mut self) -> Self {
        self.agent_state = false;
        self
    }

    /// Also sends the run's change to the Nanika server as one unified diff, taken from
    /// `source`: after each recorded change and once more when the run finishes, only the
    /// newest, and only while uploading is on.
    #[must_use]
    pub fn with_patch_source(mut self, source: PatchSource) -> Self {
        self.patch_source = Some(source);
        self
    }

    /// Titles the questions this link asks with the name of the work (see [`NikaConfig::question_name`]).
    #[must_use]
    pub fn with_question_name(mut self, name: impl Into<String>) -> Self {
        self.question_name = Some(name.into());
        self
    }
}

impl fmt::Debug for NikaConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NikaConfig")
            .field("program", &self.program)
            .field("channel", &self.channel)
            .field("server", &self.server)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("command_timeout", &self.command_timeout)
            .field("thread", &self.thread)
            .field("task", &self.task)
            .field("upload", &self.upload)
            .field("upload_pause", &self.upload_pause)
            .field("upload_tries", &self.upload_tries)
            .field("announce_end", &self.announce_end)
            .field("agent_state", &self.agent_state)
            .field("patch_source", &self.patch_source.as_ref().map(|_| "<function>"))
            .field("question_name", &self.question_name)
            .finish()
    }
}

// ------------------------------------------------------------------- NikaCli

/// What a person answered to a [`Question`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// One of the offered options, or free text.
    pub answer: String,
    /// The username of whoever answered (the member id when it cannot be looked up).
    pub by: String,
}

/// Runs `nika` commands. The same program, server and token handling as [`NikaLink`],
/// for callers that need other commands (listing tasks, updating one, posting).
#[derive(Clone)]
pub struct NikaCli {
    launcher: Launcher,
    command_timeout: Duration,
}

impl NikaCli {
    /// `program` is the `nika` program; `server` and `token` are passed to it as
    /// `CREW_SERVER` and `CREW_TOKEN` when set. `command_timeout` bounds [`NikaCli::run`].
    pub fn new(program: impl Into<PathBuf>, server: Option<String>, token: Option<String>, command_timeout: Duration) -> Self {
        Self { launcher: Launcher { program: program.into(), server, token }, command_timeout }
    }

    /// Runs `nika <args>` and returns what it printed on standard output. A command that
    /// runs longer than the command timeout is killed (`FaultKind::Timeout`); a cancel kills it
    /// too (`FaultKind::Cancelled`). The token never appears in an error, and what a failed
    /// command printed is cleaned whole before any of it is quoted. The arguments are
    /// [`Arg`]s: exact values, or words that are already cleaned text.
    pub fn run(&self, args: &[Arg], cancel: Option<&CancelToken>) -> Outcome<String> {
        self.launcher.run(args, Some(self.command_timeout), cancel).map(|output| output.stdout)
    }

    /// Puts `question` to a person and waits for the answer. A cancel kills the waiting
    /// `nika` program and then withdraws the question in Nanika (with a limit of
    /// [`CONTROL_LIMIT`] at most, so a Nanika that does not answer cannot hold a stopped run up),
    /// so it cannot be answered afterwards; if it cannot be withdrawn it stays open.
    pub fn ask(&self, question: &Question, cancel: &CancelToken) -> Outcome<Reply> {
        ask_inner(&self.launcher, self.command_timeout, question, cancel).0
    }

    /// Removes the token, and then whatever the engine's one cleaner knows (a dropped value, the
    /// password of an address, a secret query value), from text that may be shown or stored. The
    /// result is [`Clean`] text, the type every outgoing word takes.
    pub fn redact(&self, text: &str) -> Clean {
        self.launcher.redact(text)
    }
}

/// What `nika ask --wait` prints when it ends.
#[derive(Deserialize)]
struct Approval {
    status: String,
    answer: Option<String>,
    answered_by: Option<String>,
}

/// Asks, waits, and turns the printed approval into a [`Reply`]. The second value tells
/// whether a question left open by a cancel was successfully withdrawn.
fn ask_inner(launcher: &Launcher, command_timeout: Duration, question: &Question, cancel: &CancelToken) -> (Outcome<Reply>, bool) {
    let (result, stderr) = launcher.run_keeping_stderr(&question_args(question), None, Some(cancel));
    let output = match result {
        Ok(output) => output,
        Err(fault) => {
            let withdrawn = fault.kind == FaultKind::Cancelled && withdraw(launcher, command_timeout, &stderr);
            return (Err(fault), withdrawn);
        }
    };
    let line = output.stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    let approval: Approval = match serde_json::from_str(line) {
        Ok(approval) => approval,
        Err(e) => return (Err(Fault::new(FaultKind::Io, format!("nika ask printed something unreadable: {e}"))), false),
    };
    let reply = match (approval.status.as_str(), approval.answer) {
        ("answered", Some(answer)) => {
            let by = approval.answered_by.map_or_else(|| "unknown".to_string(), |id| who_is(launcher, command_timeout, &id));
            // Options were sent with commas turned to semicolons; give back the original wording.
            let answer = question.options.iter().find(|o| option_label(o) == answer).map(|o| o.as_str().to_string()).unwrap_or(answer);
            Ok(Reply { answer, by })
        }
        ("answered", None) => Err(Fault::io("nika ask reported an answer but it was empty")),
        (other, _) => Err(Fault::io(format!("the question was not answered: it is {other} in Nanika"))),
    };
    (reply, false)
}

/// Takes back the question whose id `nika ask` printed on standard error. True when Nanika
/// accepted it. A question is only taken back when its wait was cancelled (the run was stopped,
/// or the loop is going down), and the person who stopped it is waiting for the run to end, so the
/// ordinary command limit is cut to [`CONTROL_LIMIT`]: a Nanika that does not answer leaves the
/// question open (which the caller says) instead of holding the end up.
fn withdraw(launcher: &Launcher, command_timeout: Duration, stderr: &str) -> bool {
    let Some(id) = approval_id_from(stderr) else { return false };
    launcher.run(&withdraw_args(&id), Some(command_timeout.min(CONTROL_LIMIT)), None).is_ok()
}

/// Resolves a member id to a username with `nika members`, falling back to the id.
fn who_is(launcher: &Launcher, command_timeout: Duration, member: &str) -> String {
    #[derive(Deserialize)]
    struct Member {
        id: String,
        username: String,
    }
    let Ok(listing) = launcher.run(&literals(&["members"]), Some(command_timeout), None) else { return member.to_string() };
    serde_json::from_str::<Vec<Member>>(&listing.stdout)
        .ok()
        .and_then(|members| members.into_iter().find(|m| m.id == member))
        .map_or_else(|| member.to_string(), |m| m.username)
}

// ------------------------------------------------------------------ NikaLink

/// Work for the background thread.
enum Job {
    Event(Box<Event>),
    /// What a resumed run's log already holds, so the uploader can send what Nanika lacks, the
    /// uploader knows the run's place whole and the agent's state knows where it works.
    CatchUp(Vec<Event>),
    /// A line of the caller's own, posted in the run's thread in its place in the queue.
    Say(Clean),
    /// The next question with this title is one the thread already shows (see [`NikaLink::quiet_repeat`]).
    QuietRepeat(String, bool),
    /// The question that was expected again will not come (see [`NikaLink::forget_repeat`]).
    ForgetRepeat,
    /// The run's open question was withdrawn in Nanika.
    Withdrawn(RunId),
    /// The run's agent can no longer see it in Nanika: only its end is sent, as one batch.
    Unseen(RunId),
    /// Answered once every earlier job is done. When the flag is set, the answer also waits
    /// until every event has been uploaded (or the tries ran out).
    Flush(Sender<()>, bool),
}

/// State shared between the caller's threads and the background thread.
struct Shared {
    launcher: Launcher,
    channel: String,
    /// A thread that exists already; the run reports into it instead of starting one.
    existing_thread: Option<String>,
    command_timeout: Duration,
    task: Option<String>,
    upload: bool,
    upload_pause: Duration,
    upload_tries: u32,
    announce_end: bool,
    /// Whether this link sets the agent's state.
    agent_state: bool,
    /// Where the run's change comes from. Only set when uploading is on.
    patch_source: Option<PatchSource>,
    /// The name of the work, put in front of the title of a question that is asked and waited for.
    question_name: Option<String>,
    last_error: Mutex<Option<String>>,
    /// Things a person should know that did not stop the run (uploading switched off, events
    /// that could not be sent).
    warnings: Mutex<Vec<String>>,
    /// The thread each running run reports into.
    threads: Mutex<HashMap<RunId, String>>,
    /// Where the agent is working while a run works: told to Nanika with each state.
    work: place::WorkTracker,
    /// Posts in a thread that could not be made because Nanika was not reached: made again, in order, before
    /// anything newer is posted. A line Nanika refused is not kept (a refusal is an answer).
    owed: Mutex<std::collections::VecDeque<Vec<Arg>>>,
}

/// How many posts are kept for a Nanika that is away. Beyond it the oldest is left out, and a warning says so.
const OWED_MAX: usize = 200;

/// Whether a failed `nika` command is Nanika's answer (a refusal, a conflict, no such thing) and not a Nanika that
/// could not be reached.
fn answered_by_nika(message: &str) -> bool {
    let message = message.to_lowercase();
    ["exited with code 4:", "exited with code 5:", "exited with code 6:", "forbidden", "conflict", "not found", "invalid"].iter().any(|word| message.contains(word))
}

impl Shared {
    fn remember(&self, fault: &Fault) {
        if let Ok(mut slot) = self.last_error.lock() {
            *slot = Some(self.launcher.redact(&fault.message).into_string());
        }
    }

    fn last_error_text(&self) -> String {
        self.last_error.lock().ok().and_then(|slot| slot.clone()).unwrap_or_else(|| "no reason was given".to_string())
    }

    fn warn(&self, text: String) {
        if let Ok(mut warnings) = self.warnings.lock() {
            warnings.push(self.launcher.redact(&text).into_string());
        }
    }

    /// Runs a posting command, remembering a failure instead of raising it.
    fn run_quietly(&self, args: &[Arg]) -> Option<String> {
        match self.call(args, None) {
            Ok(stdout) => Some(stdout),
            Err(fault) => {
                self.remember(&fault);
                None
            }
        }
    }

    /// Whether any post is owed.
    fn has_owed(&self) -> bool {
        self.owed.lock().is_ok_and(|owed| !owed.is_empty())
    }

    /// Makes the owed posts again, oldest first. False while one still cannot be made (Nanika not reached); a
    /// post Nanika refuses is dropped with a warning.
    fn try_owed(&self) -> bool {
        loop {
            let Some(args) = self.owed.lock().ok().and_then(|owed| owed.front().cloned()) else { return true };
            match self.call(&args, None) {
                Ok(_) => {}
                Err(fault) if answered_by_nika(&fault.message) => {
                    self.remember(&fault);
                    self.warn("a line owed to the thread was refused by Nanika and is left out".to_string());
                }
                Err(fault) => {
                    self.remember(&fault);
                    return false;
                }
            }
            if let Ok(mut owed) = self.owed.lock() {
                owed.pop_front();
            }
        }
    }

    /// Posts in a thread that already exists: first what is owed, then this. When Nanika cannot be reached it is
    /// owed, to be made again in order, so a line is never lost without a word.
    fn post_owed(&self, args: Vec<Arg>) {
        if self.try_owed() {
            match self.call(&args, None) {
                Ok(_) => return,
                Err(fault) => {
                    self.remember(&fault);
                    if answered_by_nika(&fault.message) {
                        return;
                    }
                }
            }
        }
        let Ok(mut owed) = self.owed.lock() else { return };
        owed.push_back(args);
        if owed.len() > OWED_MAX {
            owed.pop_front();
            drop(owed);
            self.warn(format!("more than {OWED_MAX} lines are owed to the thread: the oldest is left out because Nanika cannot be reached"));
        }
    }

    /// Runs `nika <args>` with the command timeout, giving it `input` on standard input.
    fn call(&self, args: &[Arg], input: Option<Vec<u8>>) -> Outcome<String> {
        self.launcher.run_with_input(args, input, Some(self.command_timeout), None).0.map(|output| output.stdout)
    }

    /// The thread a run's lines and questions go to: the one its first message made (or went into), else, for a
    /// link made in a thread, that thread. A run that is carried on after a restart never posts a first message,
    /// so its thread is the one the link was made in.
    fn thread_of(&self, run: &RunId) -> Option<String> {
        self.threads.lock().ok().and_then(|threads| threads.get(run).cloned()).or_else(|| self.existing_thread.clone())
    }

    fn set_thread(&self, run: &RunId, thread: String) {
        if let Ok(mut threads) = self.threads.lock() {
            threads.insert(run.clone(), thread);
        }
    }

    fn forget(&self, run: &RunId) {
        if let Ok(mut threads) = self.threads.lock() {
            threads.remove(run);
        }
    }
}

/// The link to Nanika. Share it as an `Arc` and hand it out as both a [`Reporter`] and a
/// [`HumanGate`].
///
/// Reporting never blocks the run: events are queued and a single background thread
/// runs the `nika` commands in order. That thread also uploads every event to the Nanika
/// server; it never drops or reorders one, and it picks up again from what the server says
/// it holds after any failure. Dropping the link finishes the queue first.
pub struct NikaLink {
    shared: Arc<Shared>,
    queue: Mutex<Option<Sender<Job>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl NikaLink {
    /// Starts the background thread. Fails only if the thread cannot be started.
    pub fn new(config: NikaConfig) -> Outcome<Self> {
        let shared = Arc::new(Shared {
            launcher: Launcher { program: config.program, server: config.server, token: config.token },
            channel: config.channel,
            existing_thread: config.thread,
            command_timeout: config.command_timeout,
            task: config.task,
            upload: config.upload,
            upload_pause: config.upload_pause,
            upload_tries: config.upload_tries.max(1),
            announce_end: config.announce_end,
            agent_state: config.agent_state,
            patch_source: config.patch_source.filter(|_| config.upload),
            question_name: config.question_name,
            last_error: Mutex::new(None),
            warnings: Mutex::new(Vec::new()),
            threads: Mutex::new(HashMap::new()),
            work: place::WorkTracker::default(),
            owed: Mutex::default(),
        });
        let (tx, rx) = channel::<Job>();
        let background = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("nk-crew".into())
            .spawn(move || background_loop(&background, &rx))
            .map_err(|e| Fault::io(format!("cannot start the nika reporting thread: {e}")))?;
        Ok(Self { shared, queue: Mutex::new(Some(tx)), worker: Mutex::new(Some(handle)) })
    }

    /// The most recent failure of a `nika` command made for reporting, if any. The token
    /// is replaced by `***`. Failures never stop a run; this is how they are noticed.
    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.lock().ok().and_then(|slot| slot.clone())
    }

    /// What a person should know that did not stop the run, oldest first: uploading was
    /// switched off for a run (an old `nika` program, say), or some events or the run's
    /// patch or place could not be sent. The token is replaced by `***`.
    pub fn warnings(&self) -> Vec<String> {
        self.shared.warnings.lock().map(|w| w.clone()).unwrap_or_default()
    }

    /// Gives the link a run's whole log, for a run it joins part-way (`nk resume`, or a run `nk
    /// serve` carries on after a restart): `history` is every event the log has now, in order. Call
    /// it before the run's first new event is reported. Nanika is **not** assumed to hold any of these
    /// events: the process that wrote them may have died with some unsent, or with the run's end
    /// written and never sent. They are queued, and the uploader's first step is to ask Nanika what it
    /// holds (`nika run show`) and send from there, so what the dead process never got confirmed is
    /// sent, and a log that already ends is sent to its end (the run is not made again; Nanika has
    /// it). They also tell the uploader what happened before the link came, the workspace's base
    /// commit and the place the run wrote down, so the place is sent to Nanika once, with all of it,
    /// whether the run wrote it down before the crash (and Nanika may not have heard) or writes it
    /// down now (a log from before places existed). With a patch source, the history also tells the
    /// link the run's repository and workspace and that a change was recorded, so the patch of a
    /// change whose patch the dead process never sent is sent now, and the run's end sends the
    /// last one. Nanika's contract says of a run's place that a
    /// later call replaces the earlier one, so telling it the same place twice is harmless. They
    /// also tell the agent's state where the run works (the folder, the repository, the branch), so
    /// the first `working` state the link sends after the restart carries them, as it would have
    /// without one; that part does not depend on uploading. Never blocks.
    pub fn catch_up(&self, history: &[Event]) {
        if !history.is_empty() {
            self.enqueue(Job::CatchUp(history.to_vec()));
        }
    }

    /// Posts `text` in the run's thread, in its place among the run's own messages: it goes out
    /// after every event reported before this call and before every event reported after it,
    /// and [`NikaLink::flush`] waits for it like for any of them. Never blocks the caller. A
    /// failure to post is remembered ([`NikaLink::last_error`]), never raised. The thread is the
    /// one given by [`NikaConfig::in_thread`]; without one the text goes to the channel. The text
    /// is [`Clean`]: only text that has been through the cleaner can be said.
    pub fn say(&self, text: &Clean) {
        self.enqueue(Job::Say(text.clone()));
    }

    /// Tells the link that the next question with this title, asked by the run it reports, is one the run's thread
    /// already shows: a run that rested on a question and was carried on asks it again (the engine writes it as a new
    /// question in the log), and the thread must not be told "Waiting for an answer" a second time. The state of the
    /// agent is still set. `answer_said` says the caller already told the thread who answered it, so the answer line is not
    /// said again either. Taken once, by the first question the run asks (whatever its title), in its place in the queue: call
    /// it before the run's first new event is reported. Never blocks.
    pub fn quiet_repeat(&self, title: &str, answer_said: bool) {
        self.enqueue(Job::QuietRepeat(title.to_string(), answer_said));
    }

    /// Takes back [`NikaLink::quiet_repeat`]: the question it was told to expect will not come (the run began an attempt
    /// without asking it, or ended). Queued like the call it takes back. Never blocks.
    pub fn forget_repeat(&self) {
        self.enqueue(Job::ForgetRepeat);
    }

    /// Waits until every event reported so far has been shown in Nanika and uploaded (or has
    /// failed: uploading tries a few times, with pauses, and then says what it could not
    /// send in [`NikaLink::warnings`]). The run's newest patch is sent too.
    pub fn flush(&self) {
        self.wait_for_queue(true);
    }

    /// Waits only for the messages and states queued so far, not for the upload, which may
    /// be waiting out an outage.
    fn sync_posts(&self) {
        self.wait_for_queue(false);
    }

    fn wait_for_queue(&self, upload_too: bool) {
        let (done_tx, done_rx) = channel();
        if self.enqueue(Job::Flush(done_tx, upload_too)) {
            let _ = done_rx.recv();
        }
    }

    /// Puts a job on the queue. False when the queue is already closed.
    fn enqueue(&self, job: Job) -> bool {
        match self.queue.lock() {
            Ok(queue) => queue.as_ref().is_some_and(|tx| tx.send(job).is_ok()),
            Err(_) => false,
        }
    }
}

/// The background thread: carries out jobs in order, then sends what the uploader holds.
/// A failed upload waits out its pause without holding up later jobs.
fn background_loop(shared: &Shared, jobs: &Receiver<Job>) {
    let mut presenter = Presenter::default();
    let mut uploader = Uploader::default();
    loop {
        // Owed posts are tried again every couple of seconds while Nanika is away.
        let owed_wait = shared.has_owed().then_some(Duration::from_secs(2));
        let wake = match (uploader.next_wake(), owed_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let first = match wake {
            Some(wait) => match jobs.recv_timeout(wait) {
                Ok(job) => Some(job),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match jobs.recv() {
                Ok(job) => Some(job),
                Err(_) => break,
            },
        };
        // Everything already waiting is handled together, so one upload carries it all.
        let mut batch: Vec<Job> = first.into_iter().collect();
        while let Ok(more) = jobs.try_recv() {
            batch.push(more);
        }
        for job in batch {
            match job {
                Job::Event(event) => {
                    let is_end = matches!(event.kind, EventKind::RunFinished { .. });
                    // Where the agent works is known before the event's own state is set.
                    shared.work.observe(&event);
                    // The presenter always sees the event, so it forgets a run that ended; a
                    // caller that says the end in its own words gets none of its actions.
                    let actions = presenter.handle(&event);
                    if shared.announce_end || !is_end {
                        for action in actions {
                            perform(shared, action);
                        }
                    }
                    if shared.upload {
                        // What goes to the server is cleaned event by event, whatever wrote it.
                        uploader.push(shared, &cleaner().event((*event).clone()));
                    }
                    if is_end {
                        shared.forget(&event.run);
                    }
                }
                Job::CatchUp(history) => {
                    // The agent's state learns where the run works; the uploader is given the log.
                    for event in &history {
                        shared.work.observe(event);
                    }
                    // The presenter learns the open findings already on record, and nothing else: it says nothing for a past event.
                    presenter.seed_open_findings(&history);
                    if shared.upload {
                        let cleaned: Vec<Event> = history.iter().map(|event| cleaner().event(event.clone())).collect();
                        uploader.catch_up(&cleaned, shared.patch_source.is_some());
                    }
                }
                Job::Say(text) => {
                    let text = message::clip(&text, POST_MAX);
                    shared.post_owed(send_args(&shared.channel, &text, shared.existing_thread.as_deref()));
                }
                Job::QuietRepeat(title, answer_said) => presenter.expect_repeat(&title, answer_said),
                Job::ForgetRepeat => presenter.forget_repeat(),
                Job::Withdrawn(run) => {
                    for action in presenter.withdrawn(&run) {
                        perform(shared, action);
                    }
                }
                Job::Unseen(run) => uploader.unseen(&run),
                Job::Flush(done, upload_too) => {
                    if upload_too {
                        uploader.finish(shared);
                    }
                    let _ = done.send(());
                }
            }
        }
        shared.try_owed();
        uploader.pump(shared);
    }
    uploader.finish(shared);
    // The last try before the link goes: what Nanika still cannot take is left out, and said.
    if !shared.try_owed() {
        let left = shared.owed.lock().map_or(0, |owed| owed.len());
        shared.warn(format!("{left} line(s) owed to the thread could not be posted because Nanika could not be reached"));
    }
}

impl Drop for NikaLink {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.take();
        }
        if let Ok(mut worker) = self.worker.lock()
            && let Some(handle) = worker.take()
        {
            let _ = handle.join();
        }
    }
}

/// Carries out one action. Posts go in the run's thread when it is known.
fn perform(shared: &Shared, action: Action) {
    match action {
        Action::Post { run, text, root } => {
            let text = message::clip(&text, POST_MAX);
            if root && let Some(existing) = &shared.existing_thread {
                // The thread is already there: the run's first message is a reply in it.
                shared.set_thread(&run, existing.clone());
                shared.post_owed(send_args(&shared.channel, &text, Some(existing)));
                return;
            }
            let thread = if root { None } else { shared.thread_of(&run) };
            // A post in a thread that exists is owed when Nanika cannot be reached; the first post, which makes
            // the thread, has to be answered to be of use.
            if thread.is_some() {
                shared.post_owed(send_args(&shared.channel, &text, thread.as_deref()));
                return;
            }
            let Some(stdout) = shared.run_quietly(&send_args(&shared.channel, &text, thread.as_deref())) else { return };
            if root {
                match message_id(&stdout) {
                    Some(id) => shared.set_thread(&run, id),
                    None => shared.remember(&Fault::io("nika send printed no message id; later posts go to the channel")),
                }
            }
        }
        Action::State { state, reason, note } => {
            if shared.agent_state {
                set_state(shared, state, reason, &note);
            }
        }
    }
}

/// Sets the agent's state, with the folder, repository and branch it works in while a run
/// works, and empty values when it stops. A `nika` that does not know those flags gets the
/// plain command, then and from then on.
fn set_state(shared: &Shared, state: &str, reason: Option<&str>, note: &Clean) {
    let flags = shared.work.flags(state);
    if !flags.is_empty() && !place::state_flags_refused(&shared.launcher.program) {
        let mut args = state_args(state, reason, note);
        args.extend(flags);
        match shared.call(&args, None) {
            Ok(_) => return,
            Err(fault) if place::refuses_flags(&fault.message) => place::refuse_state_flags(&shared.launcher.program),
            Err(fault) => {
                shared.remember(&fault);
                return;
            }
        }
    }
    shared.run_quietly(&state_args(state, reason, note));
}

/// The `id` of the message `nika send` printed.
fn message_id(stdout: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Posted {
        id: String,
    }
    serde_json::from_str::<Posted>(stdout.trim()).ok().map(|p| p.id)
}

impl Reporter for NikaLink {
    /// Queues the event. Without uploading, worker text and tool traffic are dropped here:
    /// they would flood the thread. With uploading they are queued too (the thread messages
    /// still ignore them), because the server keeps the whole trace.
    fn on_event(&self, event: &Event) {
        let chatter = matches!(event.kind, EventKind::WorkerText { .. } | EventKind::ToolCall { .. } | EventKind::ToolResult { .. });
        if chatter && !self.shared.upload {
            return;
        }
        self.enqueue(Job::Event(Box::new(event.clone())));
    }
}

impl HumanGate for NikaLink {
    /// Runs `nika ask --wait` and returns the answer. The question is aimed at the run's
    /// thread when it has one, so clients show it next to the work. A cancel kills the
    /// waiting program and withdraws the question in Nanika; if Nanika cannot withdraw it, the
    /// thread says that answering it now has no effect (the run's end posts that).
    fn ask(&self, run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
        // The thread is learned by the background thread; wait until it has caught up. The
        // upload is not waited for: it may be sitting out an outage.
        self.sync_posts();
        let thread = self.shared.thread_of(run);
        let channel = thread.as_ref().map(|_| self.shared.channel.clone());
        let mut question = question_for(ask, channel, thread);
        // The title Nanika is given says which work it is about; the engine's own title stays in its log and in the thread's lines.
        if let Some(name) = &self.shared.question_name {
            question.title = titles::named_title(name, &ask.title);
        }
        let (result, withdrawn) = ask_inner(&self.shared.launcher, self.shared.command_timeout, &question, cancel);
        if withdrawn {
            self.enqueue(Job::Withdrawn(run.clone()));
        }
        let reply = result?;
        Ok(HumanAnswer { ask_id: ask.ask_id.clone(), answer: reply.answer, by: reply.by })
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod catch_up_tests;
#[cfg(test)]
mod hold_tests;
#[cfg(test)]
mod patch_tests;
#[cfg(test)]
mod place_tests;
#[cfg(test)]
mod post_limit_tests;
#[cfg(test)]
mod round7_tests;
#[cfg(test)]
mod round8_tests;
#[cfg(test)]
mod say_tests;
#[cfg(test)]
mod stop_tests;
#[cfg(test)]
mod thread_tests;
#[cfg(test)]
mod upload_tests;
#[cfg(test)]
mod open_findings_message_tests;
