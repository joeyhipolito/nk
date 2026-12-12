//! The loop: notice a task, plan it, ask, run it, close it, and (after an accepted run)
//! ask how to deliver its change.
//!
//! **Every word the loop sends out is [`Clean`] text.** What it says in a thread, the result and the
//! note it gives Nanika, the lines of its own log and the picture of the agent's screen are all
//! made with `cleaned!` (or by a builder that does), and the functions that send them take
//! `&Clean` and nothing else, so a new place that sends raw text does not compile.

mod answers;
mod delivery;
pub(crate) mod drain;
mod hold;
mod motion;
pub(crate) mod names;
mod places;
mod plans;
pub(crate) mod queue;
mod resume;
pub(crate) mod rest;
mod stop;
mod triage;

use crate::nika::{Nika, Member, Task, agent_state_args, channels_args, members_args, parse_channels, parse_members, parse_tasks, send_args, send_args_with_id, task_args, tasks_args};
use crate::place::{self, TaskPlace, WorkFollower, clear_flags, refuses_flags, start_moved_text, work_flags};
use crate::request::{expand_home, is_git_repo, parse_request};
use crate::screen::Screen;
use crate::state::{Carry, Closing, Sorted, StateFile, WorkSeen};
use triage::ThreadRead;
use crate::text::{self, Workspace};
use crate::{LogFn, PlanFn, RunnerFn, ServeConfig};
use nk_core::env::{Clean, clean};
use nk_core::{Event, EventKind, Fault, FaultKind, HumanGate, MissionRunner, Outcome, PhaseKind, PhaseOutcome, Reporter, RunId, RunOutcome, RunSummary, cleaned};
use nk_nika::{Arg, NikaConfig, NikaLink};
use nk_plan::Plan;
use places::Located;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
pub(crate) use drain::DrainState;
pub(crate) use hold::HoldState;
use motion::{After, What};
pub(crate) use motion::Motion;
pub(crate) use stop::StopState;
use triage::Route;

/// The question put to a person for every plan.
const APPROVAL_TITLE: &str = "Run this plan?";

/// The note on the agent while it waits for a task.
const IDLE_NOTE: &str = "waiting for tasks";
/// The longest note the loop gives the agent's state.
const NOTE_MAX: usize = 200;

/// The loop's working parts.
pub(crate) struct Server<'a> {
    pub config: &'a ServeConfig,
    pub nika: Nika,
    pub plan: &'a PlanFn<'a>,
    pub runner: &'a RunnerFn<'a>,
    pub state: Arc<StateFile>,
    pub log: &'a LogFn<'a>,
    /// The agent's screen on the Nanika server (does nothing unless the config asks for it).
    pub screen: Arc<Screen>,
    /// Set once this `nika` has refused `approvals --id`: the full listing is used instead.
    pub no_approval_id: AtomicBool,
    /// Where each task's work happens (only kept while the config asks for places).
    pub places: Mutex<HashMap<String, TaskPlace>>,
    /// The commit each task's plan said its run would start from.
    pub planned: Mutex<HashMap<String, String>>,
    /// When this `nika` said it has no `mac` command. The loop believes it for
    /// `ServeConfig::place_memory` (ten minutes by default), then asks again, so a `nika` that was
    /// upgraded while the loop stayed up is noticed.
    pub no_mac: Mutex<Option<Instant>>,
    /// The tasks that are waiting for Nanika to say where their channel's code is: since when, and
    /// whether their thread was told.
    pub waiting: Mutex<HashMap<String, places::Waiting>>,
    /// Set once this `nika` has said it has no `mac sync` command.
    pub no_sync: AtomicBool,
    /// A run was worked on since the agent last went idle, so its state still names a folder,
    /// a repository and a branch that going idle must clear.
    pub flagged: AtomicBool,
    /// Set once this `nika` has refused the flags that set and clear them.
    pub no_clear: AtomicBool,
    /// What the loop remembers about asking Nanika whether a run should be stopped.
    pub stop: StopState,
    /// What the loop remembers about the hold on managed work (see `hold.rs`).
    pub hold: HoldState,
    /// The state and note the loop last gave the agent, so that the note about waiting plans is set only
    /// when it is not what the agent already says (see `plans.rs`).
    pub agent_told: Mutex<Option<(String, String)>>,
    /// Tasks between their plan and their run whose restart check (is the place still the one the plan was
    /// made for?) has not been made: Nanika could not say where the channel's code is. They are neither looked
    /// at nor run until it was; the other tasks are.
    pub unchecked: Mutex<HashSet<String>>,
    /// Whether this `nika` takes `--run` on `ask` (its help says so). The program is asked once, the first
    /// time a question about a run is to be put, and the answer is kept for the life of the loop: a flag it
    /// does not know could end up in a question's words. A help that cannot be read counts as "does not take
    /// it". The delivery question and the release question then name their run.
    /// The same single look at the help also says whether it takes `--choices` (with `--summary` and `--about`):
    /// when it does not, no question is given them, and the loop says so once in its log.
    pub ask_run: std::sync::OnceLock<nk_nika::AskFlags>,
    /// The run that goes on beside the loop, and what waits for it (see `motion.rs`).
    pub motion: Motion,
    /// The tasks whose `run` was taken since the loop last decided whether to tell their thread that the yes waits
    /// (`plans.rs`, `tell_waiting`): the line is said at the turn the yes is taken, or not at all. In memory: after a
    /// restart nobody is told about a plan that was approved before it.
    pub fresh_yes: Mutex<HashSet<String>>,
    /// A request to drain: finish what is in motion, start nothing new, leave (see `drain.rs`).
    pub drain: drain::DrainState,
}

/// What showing a plan in its thread came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shown {
    /// Nanika took the post.
    Posted,
    /// The task was closed (the plan's start could not be written down).
    Closed,
    /// Managed work is held: nothing was posted.
    Held,
    /// Nanika did not take the post: it is sent again, with the same identity, at the next turn.
    Failed,
}

/// Held while a task is being worked on: the agent's screen is updated meanwhile, and once
/// more when the guard goes.
struct Active<'a>(&'a Screen);

impl<'a> Active<'a> {
    fn new(screen: &'a Screen) -> Self {
        screen.begin();
        Self(screen)
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// The reporter handed to the runner: remembers the run's id against the task the moment
/// the run's first event arrives (and keeps trying with each event until the write works), then
/// passes every event on to Nanika. While the loop carries tasks over restarts it also remembers
/// which phase the run is in and where the agent works (so a restart can say it in its first
/// state), and it gives the agent's screen one line per meaningful event.
struct Recorder {
    link: Arc<NikaLink>,
    state: Arc<StateFile>,
    screen: Arc<Screen>,
    task: String,
    /// Whether the run's id has been written to the state file. Set only once the write worked, so a
    /// write that failed is tried again with the next event.
    recorded: AtomicBool,
    /// Whether the phase is written to the state file (only when the loop carries tasks on).
    track_phase: bool,
    phases: Mutex<Phases>,
    /// Where the agent works, as the run's own events say it.
    follower: Mutex<WorkFollower>,
    /// A state-file failure, which a reporter cannot raise.
    failure: Mutex<Option<Fault>>,
    /// The commit the plan said the run would start from, until the workspace is ready.
    planned: Mutex<Option<String>>,
    /// A start that is not the planned one, waiting for the name it was taken from.
    moved: Mutex<Option<String>>,
    /// The name the start commit was taken from, from the run's place, once it is known. The place
    /// is written before the workspace is announced, so it is usually known by then.
    start_name: Mutex<Option<String>>,
    /// The line that says the start moved since the plan, once it has been said. The task's
    /// closing message says it again, so the person who approved the plan is told even when the
    /// line sent while the run went on never arrived.
    told: Mutex<Option<Clean>>,
    /// Says a line in the task's thread. It is queued, not sent: the run is never held up by a
    /// slow `nika`, and the line goes out in order with the run's own messages (the link's
    /// queue is one line, and its `flush` waits for it before the task is closed).
    say: Arc<dyn Fn(Clean) + Send + Sync>,
    /// What the run says about itself on the agent, as its events say it (see [`Words`]).
    words: Mutex<Words>,
    /// Lines for the loop's own log that the run's thread owes it (the log is the loop's: the loop writes them at its next
    /// turn, `say_run_notes`).
    notes: Mutex<Vec<String>>,
}

/// What a run says about itself on the agent: the state, the reason that goes with `blocked` (as the link sends
/// it), and the note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Said {
    pub state: &'static str,
    pub reason: Option<&'static str>,
    pub note: String,
}

/// The agent's state and note for a run, worded the way the Nanika link words them (so that the loop, which adds
/// to them how many plans wait while the run is in motion, shows the run's own words first). For a run that is
/// carried on it is taught the history the link is taught, so a review phase reads "reviewing" and the attempt
/// number is the link's own count.
#[derive(Default)]
struct Words {
    /// Whether each phase of the run is a review.
    kinds: HashMap<String, PhaseKind>,
    /// How many attempts of each phase were started (the link counts them as they come).
    attempts: HashMap<String, u32>,
    now: Option<Said>,
}

impl Words {
    fn after(&mut self, event: &Event) {
        let phase = event.phase.as_ref().map(ToString::to_string);
        self.now = match (&event.kind, phase) {
            (EventKind::RunStarted { title, .. }, _) => Some(Said { state: "working", reason: None, note: format!("starting {title}") }),
            (EventKind::PhaseStarted { kind }, Some(id)) => {
                self.kinds.insert(id, *kind);
                return;
            }
            (EventKind::AttemptStarted { model, .. }, Some(id)) => {
                let count = self.attempts.entry(id.clone()).or_insert(0);
                *count += 1;
                let verb = if self.kinds.get(&id) == Some(&PhaseKind::Review) { "reviewing" } else { "working on" };
                Some(Said { state: "working", reason: None, note: format!("{verb} {id}, attempt {count} on {model}") })
            }
            (EventKind::HumanAsked { ask }, _) => Some(Said { state: "blocked", reason: Some("question"), note: format!("waiting for an answer: {}", ask.title) }),
            (EventKind::HumanAnswered { answer }, _) => Some(Said { state: "working", reason: None, note: format!("continuing after an answer from {}", answer.by) }),
            _ => return,
        };
    }

    /// The history of a run that is carried on: every event, in order.
    fn catch_up(&mut self, events: &[Event]) {
        for event in events {
            self.after(event);
        }
    }
}

/// The phases of the run being reported, and which of them are over.
#[derive(Default)]
struct Phases {
    all: Vec<String>,
    over: HashSet<String>,
}

impl Phases {
    /// The phase to say a restart carries on from after `event`, when it changed.
    fn after(&mut self, event: &Event) -> Option<String> {
        let name = event.phase.as_ref().map(ToString::to_string);
        match &event.kind {
            EventKind::RunStarted { phases, .. } => {
                self.all = phases.iter().map(ToString::to_string).collect();
                self.over.clear();
                self.all.first().cloned()
            }
            EventKind::PhaseStarted { .. } => name,
            EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: nk_core::FailReason::Cancelled } } => None,
            EventKind::PhaseFinished { .. } | EventKind::PhaseSkipped { .. } => {
                self.over.insert(name?);
                self.all.iter().find(|phase| !self.over.contains(*phase)).cloned()
            }
            _ => None,
        }
    }
}

impl Recorder {
    /// What the run last said about itself on the agent: its state, reason and note. `None` before its first event.
    fn words(&self) -> Option<Said> {
        self.words.lock().unwrap_or_else(PoisonError::into_inner).now.clone()
    }

    /// Says so in the thread when the workspace starts from another commit than the plan said:
    /// the fetch brought something. The name the start was taken from comes with the run's place:
    /// before the workspace is announced (the order the engine writes them in now), or the event
    /// after it (an older order); a run that does not record one is told without it.
    fn watch_start(&self, event: &Event) {
        let mut moved = self.moved.lock().unwrap_or_else(PoisonError::into_inner);
        match &event.kind {
            EventKind::WorkspaceReady { base_commit, .. } => {
                let planned = self.planned.lock().unwrap_or_else(PoisonError::into_inner).take();
                if planned.is_some_and(|planned| !base_commit.is_empty() && planned != *base_commit) {
                    let name = self.start_name.lock().unwrap_or_else(PoisonError::into_inner).clone();
                    match name {
                        Some(name) => self.tell(start_moved_text(base_commit, Some(&name))),
                        None => *moved = Some(base_commit.clone()),
                    }
                }
            }
            EventKind::PlaceRecorded { base_ref, .. } => {
                *self.start_name.lock().unwrap_or_else(PoisonError::into_inner) = base_ref.clone();
                if let Some(commit) = moved.take() {
                    self.tell(start_moved_text(&commit, base_ref.as_deref()));
                }
            }
            _ => {
                if let Some(commit) = moved.take() {
                    self.tell(start_moved_text(&commit, None));
                }
            }
        }
    }

    /// The answer a run that rested on a question was carried on with is dropped: the run started an attempt without having asked
    /// that question (it never comes: the budget was raised in the settings across a restart, say), or it ended. The loop's log
    /// gets a line, and the thread is no longer told to expect the question again.
    fn drop_given(&self, why: &str) {
        let Ok(Some(entry)) = self.state.get(&self.task) else { return };
        let Some(given) = entry.given else { return };
        if self.state.update_if_present(&self.task, |own| own.given = None).is_ok() {
            if let Ok(mut notes) = self.notes.lock() {
                notes.push(format!("{}: the answer of run {} to \"{}\" was not used because {why}; it is dropped", self.task, given.run, given.title));
            }
            self.link.forget_repeat();
        }
    }

    /// Says the line in the thread and keeps it for the closing message.
    fn tell(&self, line: Clean) {
        *self.told.lock().unwrap_or_else(PoisonError::into_inner) = Some(line.clone());
        (self.say)(line);
    }

    /// The correction the closing message repeats, when the run started from another commit than
    /// the plan said. A start that moved with no later event to say it (the run ended there) is
    /// still told here, without the name.
    fn start_note(&self) -> Option<Clean> {
        if let Some(commit) = self.moved.lock().unwrap_or_else(PoisonError::into_inner).take() {
            return Some(start_moved_text(&commit, None));
        }
        self.told.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// The closing message with the correction in it, right after its first line, when the run
/// started from another commit than the plan said. Left as it is when there is none.
fn with_start_note(say: Clean, note: Option<Clean>) -> Clean {
    let Some(note) = note else { return say };
    match say.split_once('\n') {
        Some((first, rest)) => cleaned!("{first}\n{note}\n{rest}"),
        None => cleaned!("{say}\n{note}"),
    }
}

impl Reporter for Recorder {
    fn on_event(&self, event: &Event) {
        let run = (!self.recorded.load(Ordering::SeqCst)).then(|| event.run.to_string());
        let phase = if self.track_phase { self.phases.lock().ok().and_then(|mut phases| phases.after(event)) } else { None };
        // Where the agent works is kept with the task, so that after a restart the very first state
        // the loop sends says it.
        let work = if self.track_phase { self.follower.lock().ok().and_then(|mut follower| follower.observe(event)) } else { None };
        if run.is_some() || phase.is_some() || work.is_some() {
            let wrote_run = run.is_some();
            let started = run.clone();
            let written = self.state.update(&self.task, |entry| {
                if let Some(run) = run {
                    entry.run = Some(run);
                }
                if phase.is_some() || work.is_some() {
                    let carry = entry.carry.get_or_insert_with(Carry::default);
                    if let Some(phase) = phase {
                        carry.phase = Some(phase);
                    }
                    if let Some(work) = work {
                        carry.work = Some(work);
                    }
                }
            });
            match written {
                // Only now is the run's id known to the state file.
                Ok(()) if wrote_run => {
                    self.recorded.store(true, Ordering::SeqCst);
                    // The plan a person said `run` to has its run: the answer record says which (a runner that names its run
                    // first has said it already, and this finds nothing left to say).
                    if let Some(run) = &started {
                        let _ = self.state.answer_run_started(&self.task, run, nk_core::now_ms());
                    }
                }
                Ok(()) => {}
                Err(fault) => {
                    if let Ok(mut slot) = self.failure.lock() {
                        *slot = Some(fault);
                    }
                }
            }
        }
        // The answer a carried-on run was to be handed is taken by its gate when the engine asks the question again, which comes
        // before any attempt: an attempt that starts first means the question never came; and a run that ends is done with it.
        match &event.kind {
            EventKind::AttemptStarted { .. } => self.drop_given("the run started an attempt without asking that question"),
            EventKind::RunFinished { .. } => self.drop_given("the run ended"),
            _ => {}
        }
        if let Some(line) = text::event_line(event) {
            self.screen.push_run(&self.task, &line);
        }
        self.watch_start(event);
        self.words.lock().unwrap_or_else(PoisonError::into_inner).after(event);
        self.link.on_event(event);
    }
}

/// What a run is given and gives back: the Nanika link that shows it in the task's thread, the
/// recorder that tells the state file about it, and the reporter and gate the runner uses.
#[derive(Clone)]
struct RunParts {
    link: Arc<NikaLink>,
    recorder: Arc<Recorder>,
    reporter: Arc<dyn Reporter>,
    gate: Arc<dyn HumanGate>,
}

/// Why a step could not be finished right now: Nanika did not answer. The task stays as it
/// is and is looked at again on the next poll.
struct Defer;

impl Server<'_> {
    /// One line of the loop's own: to its log and to the agent's screen. It takes cleaned text
    /// and nothing else.
    fn note(&self, line: &Clean) {
        (self.log)(line);
        self.screen.push(line);
    }

    /// Whether a restart carries tasks on: the config gave a way to resume a run.
    fn carry(&self) -> bool {
        self.config.resume.is_some()
    }

    /// Leaves a task exactly as it is for the next start: nothing is said in its thread and
    /// Nanika is not told anything, so a restart finds it as it was.
    fn leave_for_restart(&self, task: &Task, what: &str) {
        self.note(&cleaned!("stopping with {} {what}; it carries on at the next start", task.id));
    }

    /// Runs a command. Normally with retries; once a stop was asked for, once and not
    /// stopped by it, so the last words of a task still get said.
    fn send_command(&self, args: &[Arg]) -> Outcome<String> {
        if self.nika.cancel.is_cancelled() { self.nika.once_ignoring_cancel(args) } else { self.nika.call(args) }
    }

    /// Posts in the task's thread. A failure is logged, never raised.
    fn say(&self, task: &Task, text: &Clean) {
        if let Err(fault) = self.send_command(&send_args(&task.channel_id, &text.clip(text::MESSAGE_MAX), &task.thread_root)) {
            self.note(&cleaned!("could not post in the thread of {}: {}", task.id, self.nika.cli.redact(&fault.message)));
        }
    }

    /// Posts in the task's thread with an identity (`--client-id`): a post that is sent again (the first
    /// answer was not read, or the loop died before it wrote that it went through) is never twice. True when
    /// Nanika took it; a failure is logged.
    fn say_with_id(&self, task: &Task, text: &Clean, id: &str) -> bool {
        match self.send_command(&send_args_with_id(&task.channel_id, &text.clip(text::MESSAGE_MAX), &task.thread_root, id)) {
            Ok(_) => true,
            Err(fault) => {
                self.note(&cleaned!("could not post in the thread of {}: {}", task.id, self.nika.cli.redact(&fault.message)));
                false
            }
        }
    }

    /// Sets the task's state in Nanika. True when it worked.
    fn mark(&self, task: &str, state: &str, result: Option<&Clean>) -> bool {
        match self.send_command(&task_args(task, state, result)) {
            Ok(_) => true,
            Err(fault) => {
                self.note(&cleaned!("could not mark {task} {state}: {}", self.nika.cli.redact(&fault.message)));
                false
            }
        }
    }

    /// Sets the agent's own state. A failure is logged, never raised.
    ///
    /// Going idle after a run also clears the folder, repository and branch the run's state
    /// carried (only while the config asks for places). A `nika` that does not know those flags
    /// gets the plain command, then and from then on.
    fn agent(&self, state: &str, note: &Clean, task: Option<&str>) {
        self.agent_placed(state, note, task, None);
    }

    /// [`Server::agent`], and when `work` says where the agent works, the state carries the
    /// folder, repository and branch too: the first state a restarted loop sends for a run it
    /// carries on says where the agent works, from what the state file kept of the run, without
    /// waiting for the run's log to be read. A `nika` that refuses those flags gets the plain
    /// command, then and from then on.
    fn agent_placed(&self, state: &str, note: &Clean, task: Option<&str>, work: Option<&WorkSeen>) {
        // While a run is in motion the agent's state is the run's: nothing else the loop does (planning another
        // request, closing a greeting, finishing a delivery) takes it over. The loop adds to the run's words how
        // many plans wait (`say_motion_note`) and nothing more.
        if self.in_motion() {
            return;
        }
        self.agent_send(state, None, note, task, work);
    }

    /// Sends the agent's state, whether or not a run is in motion (see [`Server::agent_placed`]).
    pub(super) fn agent_send(&self, state: &str, reason: Option<&str>, note: &Clean, task: Option<&str>, work: Option<&WorkSeen>) {
        // What was told is remembered only after Nanika took it: a command that failed is given again.
        let remember = || *self.agent_told.lock().unwrap_or_else(PoisonError::into_inner) = Some((state.to_string(), note.clip(NOTE_MAX).to_string()));
        let args = agent_state_args(state, reason, &note.clip(NOTE_MAX), task);
        if let Some(seen) = work
            && !self.no_clear.load(Ordering::Relaxed)
        {
            let mut with_place = args.clone();
            with_place.extend(work_flags(seen));
            match self.send_command(&with_place) {
                Ok(_) => {
                    // This state names a folder, a repository and a branch: going idle must clear them.
                    self.flagged.store(true, Ordering::Relaxed);
                    remember();
                    return;
                }
                Err(fault) if refuses_flags(&fault.message) => self.no_clear.store(true, Ordering::Relaxed),
                Err(fault) => {
                    self.note(&cleaned!("could not set the agent state: {}", self.nika.cli.redact(&fault.message)));
                    return;
                }
            }
        }
        let clearing = state == "idle" && self.config.places && !self.no_clear.load(Ordering::Relaxed) && self.flagged.swap(false, Ordering::Relaxed);
        if clearing {
            let mut with_flags = args.clone();
            with_flags.extend(clear_flags());
            match self.send_command(&with_flags) {
                Ok(_) => {
                    remember();
                    return;
                }
                Err(fault) if refuses_flags(&fault.message) => self.no_clear.store(true, Ordering::Relaxed),
                Err(fault) => {
                    self.note(&cleaned!("could not set the agent state: {}", self.nika.cli.redact(&fault.message)));
                    return;
                }
            }
        }
        match self.send_command(&args) {
            Ok(_) => remember(),
            Err(fault) => self.note(&cleaned!("could not set the agent state: {}", self.nika.cli.redact(&fault.message))),
        }
    }

    /// Runs a command and reads its output. `None` (and a log line) when it fails.
    fn fetch<T>(&self, args: &[Arg], parse: impl FnOnce(&str) -> Outcome<T>) -> Option<T> {
        match self.send_command(args).and_then(|out| parse(&out)) {
            Ok(value) => Some(value),
            Err(fault) => {
                if fault.kind != FaultKind::Cancelled {
                    self.note(&cleaned!("nika {} failed: {}", args.first().map_or("", Arg::as_str), self.nika.cli.redact(&fault.message)));
                }
                None
            }
        }
    }

    /// Whether `who` may ask the agent `me` for work. The same people may answer its
    /// delivery questions. The owner may always ask and answer; the allow list adds
    /// people to the owner and never replaces them; with no list only the owner may.
    fn may_ask(&self, me: &Member, who: &Member) -> bool {
        me.owner_id.as_deref() == Some(who.id.as_str()) || self.config.allow.iter().any(|name| name.trim_start_matches('@').eq_ignore_ascii_case(&who.username))
    }

    /// The usernames who may ask the agent `me` for work, for the words said to others: the owner
    /// first, then the allow list without repeating the owner.
    fn allowed_names(&self, members: &[Member], me: &Member) -> Vec<String> {
        let mut names: Vec<String> = members.iter().filter(|m| Some(&m.id) == me.owner_id.as_ref()).map(|m| m.username.clone()).collect();
        for name in &self.config.allow {
            let bare = name.trim_start_matches('@');
            if !names.iter().any(|known| known.eq_ignore_ascii_case(bare)) {
                names.push(name.clone());
            }
        }
        names
    }

    // ------------------------------------------------------------------ one poll

    /// One look at Nanika. True when it handled a task or a delivery answer (so the next look
    /// can come at once). An `Err` is fatal: the state file cannot be trusted or the agent
    /// does not exist.
    pub(crate) fn tick(&self, recovered: &mut bool) -> Outcome<bool> {
        let handled = self.turn(recovered)?;
        // The note on the agent says how many plans wait for an answer: after the run's own words while a run
        // is in motion, on its own when nothing is.
        self.say_plans_wait();
        // The queue on the agent's screen (only when the loop keeps more than one run in motion): rewritten when it changed.
        self.show_queue();
        self.motion.end_turn();
        Ok(handled)
    }

    /// The turn itself: see [`Server::tick`].
    fn turn(&self, recovered: &mut bool) -> Outcome<bool> {
        // The hold (and the stops that come with it) is read first, and written into the state file
        // before anything acts on it; a step that is started this turn asks the gate.
        self.motion.new_turn();
        self.look_for_drain();
        self.read_hold_for_turn();
        self.pay_owed_withdrawals();
        // What the runs' threads owe the loop's log (an answer one dropped).
        for recorder in self.motion_recorders() {
            self.say_run_notes(&recorder);
        }
        // The end of a run is taken on the first turn after it, before anything else: its closing, its
        // delivery question, its pause. (A run goes on a thread of its own; see `motion.rs`.)
        let ended = self.take_ended()?;
        let listing = match self.nika.once(&tasks_args()).and_then(|out| parse_tasks(&out)) {
            Ok(tasks) => tasks,
            Err(fault) => {
                if fault.kind != FaultKind::Cancelled {
                    self.note(&cleaned!("nika tasks failed: {}", self.nika.cli.redact(&fault.message)));
                }
                return Ok(false);
            }
        };
        // The listing is kept for the lines that show the queue (`queue.rs`).
        *self.motion.listing.lock().unwrap_or_else(PoisonError::into_inner) = listing.clone();
        let finished = self.finish_closings(&listing)?;
        // A stop for a paused run is seen before anything is recovered: a recovery that waits on a person
        // (or a run) must not keep a stop waiting.
        let stopped = self.poll_paused(&listing, true)?;
        // What a stop closed is not recovered from the listing that still shows it `working`.
        let finished: HashSet<String> = finished.into_iter().chain(stopped).collect();
        if !*recovered && !self.draining() {
            let _active = Active::new(&self.screen);
            *recovered = self.recover(&listing, &finished)?;
        }
        // Paused runs: a stop is seen before the gate, and the question "Carry on or drop it?" is
        // asked and answered here, never waited for. Tasks whose next step waited for the hold are
        // carried on again (which asks the gate).
        let paused = !self.poll_paused(&listing, false)?.is_empty();
        let resumed = self.take_up_held(&listing)?;
        // Questions about delivery are looked at on every poll, and never held up by, or
        // holding up, a task that is waiting to be planned.
        // A run carried on at a start that waited for the run in motion goes next, before any new run.
        let queued = self.start_queued_runs(&listing)?;
        // The question each run at rest on a question it asked is read once; an answer carries its run on in its turn
        // (before any approved plan: they began earlier).
        let rested = self.poll_rests(&listing)?;
        let delivered = self.poll_deliveries(&listing)? || paused || resumed || queued || ended || rested;
        // Questions about plans are looked at on every turn too, after the delivery questions and before
        // new tasks: one read each, never a wait.
        // A task whose restart check has not been made yet (Nanika could not say where its code is) is left out
        // until it is; the others are looked at every turn.
        let planned = self.poll_plans(&listing)?;
        // The plan whose `run` came first first, while a place is free (one run at a time unless the setting says more).
        if self.run_next_approved(&listing, false)? {
            return Ok(true);
        }
        let mut waiting: Vec<&Task> = listing.iter().filter(|t| t.state == "created").collect();
        waiting.sort_by_key(|t| t.created_at);
        // New tasks are planned while fewer than `plans_ahead` plans wait for an answer; the rest stay as
        // Nanika has them, untouched, and are taken up in order as questions are settled.
        let mut plans = self.plans_waiting()?;
        // The earliest task that can be dealt with is dealt with. One that cannot be yet (Nanika has
        // not said where its channel's code is) is left for the next poll and does not hold back
        // the tasks created after it.
        for task in waiting {
            let at_limit = plans >= self.config.plans_ahead.max(1);
            if let Some(entry) = self.state.get(&task.id)? {
                // Sorted as work while no place was free: planned from what the sorting found when one is.
                let Some(sorted) = entry.sorted.filter(|_| !at_limit && entry.carry.is_none() && !self.draining()) else { continue };
                let Some(_step) = self.gate(None) else { continue };
                let _active = Active::new(&self.screen);
                if self.start_work(task, &sorted.goal, sorted.repo, sorted.size, sorted.thread, &listing)? {
                    return Ok(true);
                }
                plans = self.plans_waiting()?;
                continue;
            }
            let _active = Active::new(&self.screen);
            if self.handle(task, &listing, at_limit)? {
                return Ok(true);
            }
            plans = self.plans_waiting()?;
        }
        Ok(delivered || planned)
    }

    /// Finishes the closing of any listed task whose closing was written down but never
    /// reached Nanika. Returns the ids dealt with.
    fn finish_closings(&self, tasks: &[Task]) -> Outcome<HashSet<String>> {
        let mut dealt_with = HashSet::new();
        for task in tasks {
            if self.is_in_motion(&task.id) {
                continue;
            }
            let Some(closing) = self.state.get(&task.id)?.and_then(|entry| entry.closing) else { continue };
            dealt_with.insert(task.id.clone());
            // What the state file kept is text again: it is cleaned before it is sent.
            if self.mark(&task.id, &closing.state, Some(&clean(&closing.result))) {
                self.agent("idle", &clean(IDLE_NOTE), None);
                self.forget_entry(&task.id, Some(task))?;
            }
        }
        Ok(dealt_with)
    }

    /// At start: a task still `working` was left by an earlier start of this program. Say so
    /// in its thread and mark it `error`. True when every one was dealt with. A task that
    /// waits for a delivery answer is not left over: its question is still open.
    fn recover(&self, tasks: &[Task], skip: &HashSet<String>) -> Outcome<bool> {
        let mut all = true;
        for task in tasks.iter().filter(|t| t.state == "working" && !skip.contains(&t.id) && !self.is_in_motion(&t.id)) {
            let entry = self.state.get(&task.id)?;
            if entry.as_ref().is_some_and(|e| e.delivery.is_some()) {
                continue;
            }
            if self.carry()
                && let Some(entry) = &entry
                && let Some(carried) = self.carry_on(task, entry)?
            {
                all &= carried;
                continue;
            }
            // A loop that cannot carry tasks on, and was killed, closes the task here: its open question about
            // the plan is taken back (owed, if Nanika cannot be reached), so nobody is left to answer it.
            if let Some(question) = entry.as_ref().and_then(|entry| entry.carry.as_ref()).and_then(plans::open_question).map(str::to_string) {
                self.withdraw(&question);
            }
            let (say, result) = match entry.and_then(|entry| entry.run) {
                Some(run) => (text::interrupted_text(&run), text::interrupted_result(&run)),
                None => (text::interrupted_before_run_text(), cleaned!("interrupted before the run started")),
            };
            self.note(&cleaned!("{} was left working by an earlier start; marking it error", task.id));
            all &= self.close(task, "error", Some(&say), &result)?;
        }
        Ok(all)
    }

    // ------------------------------------------------------------------ one task

    /// Takes one new task all the way. `Ok(false)` when Nanika did not answer and the task
    /// must wait for the next poll.
    ///
    /// The order matters. Who asked is checked first, so only people who may ask are ever
    /// triaged. Then the message is looked at (a greeting is answered and closed even when
    /// the repo named is wrong, and so is a request about the Nanika app itself, which is
    /// answered with a button), then the repo is checked, and then a question is answered or
    /// a plan is made.
    fn handle(&self, task: &Task, listing: &[Task], at_limit: bool) -> Outcome<bool> {
        // The first step of a new task is its sorting. Held: the task is left as it is (it is not
        // marked working and has no entry), and is looked at again at the next turn.
        // A loop that drains starts nothing new: the task stays as Nanika has it, for the next start.
        if self.draining() {
            return Ok(false);
        }
        let Some(_step) = self.gate(None) else { return Ok(false) };
        let Some(members) = self.fetch(&members_args(), parse_members) else { return Ok(false) };
        let agent = self.config.agent.trim_start_matches('@');
        let Some(me) = members.iter().find(|m| m.username == agent) else {
            return Err(Fault::invalid(format!("Nanika has no member named {agent}, so there is no one to serve for")));
        };
        let requester = members.iter().find(|m| m.id == task.requested_by);

        let allowed_names = self.allowed_names(&members, me);
        let may_ask = requester.is_some_and(|who| self.may_ask(me, who));
        if !may_ask {
            self.note(&cleaned!("{} was asked for by someone who may not ask; cancelling it", task.id));
            let say = text::not_allowed_text(&allowed_names);
            return self.close(task, "cancelled", Some(&say), &say).map(|_| true);
        }

        let written = if task.request.trim().is_empty() { &task.title } else { &task.request };
        // A message that only points ("^", a bare mention) is the words the same person wrote in the thread
        // after the agent last spoke there, read from then on as if they had carried the mention.
        let mut thread: Option<ThreadRead> = None;
        let pointed = self.pointed_words(task, &members, me, written, &mut thread);
        let source = pointed.as_ref().unwrap_or(written);
        // A person can always insist: `do:` or `plan:` is work and `ask:` is a question,
        // whatever the triage would say. That only means something while triage is on.
        let insisted = self.config.triage.as_ref().and_then(|_| nk_triage::insist(source));
        let parsed = parse_request(insisted.map_or(source.as_str(), |(_, rest)| rest));
        if parsed.goal.is_empty() {
            let say = text::empty_request_text();
            return self.close(task, "error", Some(&say), &say).map(|_| true);
        }
        // The folder, in this order: a `repo:` word in the request, Nanika's answer for the
        // task's channel, the settings map, none.
        let repo = match &parsed.repo {
            Some(raw) if raw.is_empty() => {
                let say = text::bad_repo_text("(none given)", "repo: needs a path after it");
                return self.close(task, "error", Some(&say), &say).map(|_| true);
            }
            Some(raw) => {
                let path = expand_home(raw);
                self.remember_requested(task, &path);
                Some((raw.clone(), path))
            }
            None => match self.locate(task) {
                Ok(Located::Folder(path)) => Some((path.display().to_string(), path)),
                Ok(Located::NoFolder(name)) => {
                    let say = place::no_folder_text(&name);
                    return self.close(task, "error", Some(&say), &say).map(|_| true);
                }
                Ok(Located::Nothing) => None,
                Err(Defer) => {
                    // Said once, in the task's thread, when the wait has been long.
                    self.say_if_waited_long(task);
                    return Ok(false);
                }
            },
        };

        let route = self.route(task, &members, &parsed.goal, insisted.map(|(kind, _)| kind), repo.is_some(), &mut thread);
        if let Route::Chat(reply) = &route {
            return self.close(task, "done", Some(&clean(reply)), &triage::answered_result()).map(|_| true);
        }
        if let Route::App(reply, action) = &route {
            return self.answer_app(task, reply, action.as_ref());
        }

        if let Some((written, path)) = &repo
            && !is_git_repo(path)
        {
            let say = text::bad_repo_text(written, "it is not the top folder of a git repository");
            return self.close(task, "error", Some(&say), &say).map(|_| true);
        }
        let repo: Option<PathBuf> = repo.map(|(_, path)| path);

        let size = match route {
            Route::Question => return self.answer_question(task, &parsed.goal, repo.as_deref(), &members, &mut thread),
            Route::Work(size) => size.map(|size| size.as_str().to_string()),
            Route::Chat(_) | Route::App(..) => return Ok(true),
        };
        // The thread's lines go with the goal, read once (the sorting may have read them already): what the
        // planner is given now, after feedback, after a wait for a place and after a restart.
        let lines = self.thread_context(task, &members, &mut thread);
        // Only work waits for a place among the plans: what it is is written down (so it is not sorted again
        // every turn) and the task stays as Nanika has it until a place is free.
        if at_limit {
            let sorted = Sorted { goal: parsed.goal.clone(), repo: repo.clone(), size, thread: lines };
            self.state.update(&task.id, |entry| entry.sorted = Some(sorted))?;
            self.note(&cleaned!("{} is work, and {} plans already wait for an answer; it waits for a place", task.id, self.config.plans_ahead.max(1)));
            return Ok(false);
        }
        self.start_work(task, &parsed.goal, repo, size, lines, listing)
    }

    /// A request that was sorted as work and has a place among the plans: marked working, its first state
    /// written down (so a restart knows what it was, and the plan's stages have a place to be kept), planned,
    /// said and asked about. Called with a counted step held.
    fn start_work(&self, task: &Task, goal: &str, repo: Option<PathBuf>, size: Option<String>, thread: Vec<String>, listing: &[Task]) -> Outcome<bool> {
        if !self.mark(&task.id, "working", None) {
            return Ok(false);
        }
        // Written down before anything else is done, so a restart knows what this task was and the plan's
        // stages (planned, said, asked, approved) have a place to be kept: asking is not waited for.
        let carry = Carry { goal: goal.to_string(), repo, size, thread, ..Carry::default() };
        self.state.update(&task.id, |entry| {
            entry.sorted = None;
            entry.carry = Some(carry);
        })?;
        self.agent("working", &cleaned!("planning: {}", task.title), Some(&task.id));
        self.note(&cleaned!("planning {}: {}", task.id, task.title));

        // Plan it, say it, and put the question: the step ends there. An answer that is already in (a
        // fake `nika` gives one) goes on to the run at once; otherwise the answer is looked for on every
        // turn (`poll_plans`) and the run comes when its turn does.
        self.advance(task, true)?;
        self.run_next_approved(listing, true)?;
        Ok(true)
    }

    /// The repo set for the task's channel, if the table names one. `Err(Defer)` when the
    /// channel list could not be read.
    fn channel_repo(&self, task: &Task) -> Result<Option<PathBuf>, Defer> {
        if self.config.channel_repos.is_empty() {
            return Ok(None);
        }
        let channels = self.fetch(&channels_args(), parse_channels).ok_or(Defer)?;
        let Some(channel) = channels.iter().find(|c| c.id == task.channel_id) else { return Ok(None) };
        let name = channel.name.trim_start_matches('#');
        Ok(self.config.channel_repos.iter().find(|(key, _)| key.trim_start_matches('#') == name).map(|(_, path)| path.clone()))
    }

    /// What the plan message says: when places are on and git can say where the run would
    /// start, the sentence that says where it works, starts and lands (and the warning when
    /// the branch here and the remote's copy have gone separate ways); otherwise what it
    /// always said. `Err` when the commit the plan names could not be written down (see
    /// [`Server::plan_where`]).
    ///
    /// `Ok(Err(..))` when the message would not fit in one post (a cut message loses the end of the mission file and the
    /// question) or when a check's command holds text that looks like a secret (the person would not see the command
    /// that runs): no plan is shown and none is asked about ([`Server::show_plan`]).
    fn plan_message(&self, task: &Task, plan: &Plan, repo: Option<&Path>, revised: bool, free_text: bool) -> Outcome<Result<Clean, text::PlanRefusal>> {
        let mut concerns = plan.concerns.clone();
        if let Some(path) = repo
            && let Some(at) = self.plan_where(task, path, plan.spec.base.as_deref())?
        {
            concerns.extend(at.warning);
            return Ok(text::plan_text_whole(&plan.spec, &plan.text, &concerns, &at.sentence, revised, free_text));
        }
        Ok(text::plan_text_whole(&plan.spec, &plan.text, &concerns, &text::repo_sentence(repo), revised, free_text))
    }

    /// Shows the plan in the thread, with the identity `id` (so a post that is sent again is never twice).
    /// [`Shown::Closed`] when the plan could not be shown because the start it names could not be written
    /// down: the fault is said in the thread, the task is closed as an error, and the planning is over. The
    /// fault is said before the closing is written, so it reaches the thread even when the state file cannot
    /// be written for the closing as well. The gate is asked again right before the post ([`Shown::Held`]),
    /// and a post Nanika did not take is [`Shown::Failed`]: in both the plan has not been said.
    fn show_plan(&self, task: &Task, plan: &Plan, repo: Option<&Path>, revised: bool, free_text: bool, id: &str) -> Outcome<Shown> {
        match self.plan_message(task, plan, repo, revised, free_text) {
            Ok(Ok(text)) => {
                if !self.gate_quiet(None) {
                    return Ok(Shown::Held);
                }
                Ok(if self.say_with_id(task, &text, id) { Shown::Posted } else { Shown::Failed })
            }
            // Too long to show whole; fix round 1, W2: a command that looks like a secret. Said, the task closed, nothing
            // asked, nothing run.
            Ok(Err(why)) => {
                let say = text::plan_refused_text(why);
                self.note(&cleaned!("{}: {say}", task.id));
                self.say(task, &say);
                self.close(task, "error", None, &say)?;
                Ok(Shown::Closed)
            }
            Err(fault) => {
                let reason = self.nika.cli.redact(&fault.message).clip(500);
                let say = cleaned!("I could not write down where this plan starts, so I stopped before showing it: {reason}. Nothing was run.");
                self.note(&cleaned!("{}: {say}", task.id));
                self.say(task, &say);
                self.close(task, "error", None, &say)?;
                Ok(Shown::Closed)
            }
        }
    }

    /// What a write to the state file made while planning came to (`written`). `Ok(true)` when it
    /// worked. When it did not, the person is told where they are, in the way a start that cannot
    /// be written down is: what could not be saved (`what`), why, and that nothing was run, said in
    /// the thread **before** the task is closed, so it reaches the thread even when the state file
    /// cannot be written for the closing either; the task is then closed as an error and the
    /// planning is over (`Ok(false)`). When the closing cannot be written either, the loop stops
    /// with its usual error, as it always did for a state file it cannot write: the thread has been
    /// told by then.
    fn saved(&self, task: &Task, what: &str, written: Outcome<()>) -> Outcome<bool> {
        let Err(fault) = written else { return Ok(true) };
        let reason = self.nika.cli.redact(&fault.message).clip(500);
        let say = cleaned!("I could not save {what}, so I stopped before going on: {reason}. Nothing was run.");
        self.note(&cleaned!("{}: {say}", task.id));
        self.say(task, &say);
        self.close(task, "error", None, &say)?;
        Ok(false)
    }

    /// The loop is being shut down before the task's run started. Without a way to resume, the
    /// task is closed as cancelled. With one, it is left exactly as it is and carries on at
    /// the next start: nothing is said in its thread.
    fn stopped_before_run(&self, task: &Task) -> Outcome<()> {
        if self.carry() {
            self.leave_for_restart(task, "its plan");
            return Ok(());
        }
        let say = text::stopped_before_run_text();
        self.close(task, "cancelled", Some(&say), &say).map(|_| ())
    }

    /// Runs the approved mission with Nanika reporting into the task's thread and as the
    /// human gate, then closes the task. The run's events are also uploaded to the Nanika
    /// server, tied to the task, unless the settings turn that off. The link does not
    /// announce the run's end: the closing message below says it, with the branch and the
    /// diff command, and the link still uploads the end event so the server knows the result.
    ///
    /// The run gets its own token, a child of the loop's: Ctrl-C reaches it (the run is left as it
    /// is and carried on at the next start), and a person's stop in Nanika reaches only it (see
    /// `stop.rs`).
    ///
    /// When the run was accepted and left a change, the task is not closed here but handed
    /// to the delivery step (see `delivery.rs`), which closes it, or parks it waiting for an
    /// answer, after saying the same closing message.
    ///
    /// **The run goes on beside the loop**. This does everything before the engine is called, on the
    /// loop's thread: the gate, the parts, the runner, and naming the run. The run's id (the one the runner gives
    /// out, or `named` when a start finds a run that was named and never begun) is written into the task's entry
    /// BEFORE the engine is called, so a crash can never start the same plan twice. The engine's call is then
    /// handed to the run's thread (`motion.rs`); the closing of the task is `finish_run`, on the loop's thread, on
    /// the first turn after the run ended.
    pub(super) fn run_mission(&self, task: &Task, plan: &Plan, repo: Option<&Path>, named: Option<RunId>) -> Outcome<()> {
        // The step of running the plan. Held: the plan stays approved in the entry and runs after the
        // release without asking again.
        if !self.gate_quiet(None) {
            return self.hold_here(task);
        }
        let Some(parts) = self.run_parts(task, false)? else { return Ok(()) };
        // What the plan said about the start is watched: if the fetch brings something, the
        // thread is told.
        *parts.recorder.planned.lock().unwrap_or_else(PoisonError::into_inner) = self.take_planned_start(task);
        let built = match &self.config.placed_runner {
            Some(placed) if self.config.places => placed(Arc::clone(&parts.reporter), Arc::clone(&parts.gate), &self.run_place(task)),
            _ => (self.runner)(Arc::clone(&parts.reporter), Arc::clone(&parts.gate)),
        };
        let runner: Arc<dyn MissionRunner> = match built {
            Ok(runner) => runner,
            Err(fault) => {
                self.log_not_started(&task.id, &fault.message);
                let say = text::run_error_text(&fault.message);
                self.close(task, "error", Some(&say), &say)?;
                return Ok(());
            }
        };
        // The gate is asked again at the real start: setting up (the link, the runner) can have taken
        // longer than the control period, and a hold may have arrived meanwhile.
        if !self.gate_quiet(None) {
            parts.link.flush();
            return self.hold_here(task);
        }
        // The run is named in the entry before the engine is called (core change 12). A runner that cannot be
        // given an id makes its own, which the first event of the run writes into the entry as it always did.
        let run = named.or_else(|| runner.new_run_id());
        if let Some(run) = &run {
            let id = run.to_string();
            let written = self.state.update(&task.id, |entry| entry.run = Some(id.clone()));
            if !self.saved(task, "the run's id", written)? {
                return Ok(());
            }
            // The answer record of the plan says which run it started.
            self.log_run_started(&task.id, &id);
        }
        self.note(&cleaned!("running {}", task.id));
        let run_cancel = self.nika.cancel.child();
        let repo = repo.or(plan.spec.repo.as_deref()).map(Path::to_path_buf);
        self.begin_run(task, parts, run_cancel, repo, After::New, What::New { runner, spec: plan.spec.clone(), run })
    }

    /// The Nanika link, the reporter and the gate for one task's run (a new one, or one that is
    /// carried on after a restart). `None` when the link could not start: the task is then
    /// already closed as an error.
    ///
    /// `carried` is true for a run that is carried on (the rest's road, the hold's release, a restart): it always gets the
    /// gate that hands over the answer it may be waiting for, also when `rests_ahead` is 0 or was changed since: 0 means
    /// only that no NEW question rests.
    fn run_parts(&self, task: &Task, _carried: bool) -> Outcome<Option<RunParts>> {
        let mut config = NikaConfig::new(&self.config.nika_program, task.channel_id.clone())
            .in_thread(task.thread_root.clone())
            .for_task(task.id.clone())
            .without_end_announcement();
        config.server.clone_from(&self.config.server);
        config.token.clone_from(&self.config.token);
        config.command_timeout = self.config.command_timeout;
        config.upload = self.config.upload;
        // With more than one run in motion the agent has ONE state, which the loop works out from all the runs (`motion_words`): a
        // run's own link must not set it, or it would flip between the runs. With one place the link sets it, as it always did.
        if self.places() > 1 {
            config = config.without_agent_state();
        }
        // A question this run asks and waits for in place is titled with the name of the work; the thread's own lines keep
        // the engine's title. A run whose entry has no plan has no name, and its questions have the engine's title as they had.
        let name = self.state.get(&task.id)?.map(|entry| names::entry_name(&entry)).unwrap_or_default();
        if !name.trim().is_empty() {
            config = config.with_question_name(name);
        }
        if let Some(source) = &self.config.patch_source {
            config = config.with_patch_source(Arc::clone(source));
        }
        let link = match NikaLink::new(config) {
            Ok(link) => Arc::new(link),
            Err(fault) => {
                self.log_not_started(&task.id, &fault.message);
                let say = text::run_error_text(&fault.message);
                self.close(task, "error", Some(&say), &say)?;
                return Ok(None);
            }
        };
        // The link sets the folder, repository and branch the agent works in; going idle after
        // this run must clear them.
        self.flagged.store(true, Ordering::Relaxed);
        // A line the loop says in the task's thread while the run goes on (the start moved since
        // the plan). It is queued on the link, so it goes out in order with the run's own
        // messages, before the ones that come after it, and the link's `flush` in `finish_run`
        // waits for it before the task is closed.
        let say: Arc<dyn Fn(Clean) + Send + Sync> = {
            let link = Arc::clone(&link);
            Arc::new(move |line: Clean| link.say(&line))
        };
        let recorder = Arc::new(Recorder {
            link: Arc::clone(&link),
            state: Arc::clone(&self.state),
            screen: Arc::clone(&self.screen),
            task: task.id.clone(),
            recorded: AtomicBool::new(false),
            track_phase: self.carry(),
            phases: Mutex::new(Phases::default()),
            follower: Mutex::new(WorkFollower::default()),
            failure: Mutex::new(None),
            planned: Mutex::new(None),
            moved: Mutex::new(None),
            start_name: Mutex::new(None),
            told: Mutex::new(None),
            say,
            words: Mutex::new(Words::default()),
            notes: Mutex::new(Vec::new()),
        });
        let reporter: Arc<dyn Reporter> = recorder.clone();
        // A run that asks a person rests and gives up its place: its gate puts the question to Nanika without
        // waiting. Off (the Nanika link itself, which waits) when the setting is 0 or the loop cannot carry a run on.
        // With `rests_ahead` at 0 the gate is the same one (it waits in place for every question), because a drain asked while the run
        // goes on makes it rest whatever the setting says: a loop that can carry a run on always gives it the gate that rests.
        let gate: Arc<dyn HumanGate> = if self.rests_on() || self.carry() {
            Arc::new(rest::RestGate { link: Arc::clone(&link), ctx: self.rest_ctx(task), rests_ahead: self.config.rests_ahead, drain: self.drain.flags() })
        } else {
            Arc::new(drain::CountingGate { link: Arc::clone(&link), flags: self.drain.flags() })
        };
        Ok(Some(RunParts { link, recorder, reporter, gate }))
    }

    /// The usual closing message of a run that returned a summary: its outcome, cost, branch and
    /// the command to see the work, with the correction when it started from another commit than the
    /// plan said.
    fn closing_text(&self, parts: &RunParts, summary: &RunSummary, repo: Option<&Path>) -> Clean {
        let workspace = workspace_in_log(&summary.log_path);
        let floor = if summary.cost_usd.is_none() { cost_floor_in_log(&summary.log_path) } else { None };
        let no_change = finished_without_change(&summary.log_path);
        let say = text::result_text_with_floor(summary, workspace.as_ref(), repo, floor, no_change);
        with_start_note(say, parts.recorder.start_note())
    }

    /// What happens when a run has ended (or could not be finished): everything it said is
    /// delivered to Nanika, then the task is closed, or handed to the delivery step, or, when the
    /// loop was stopped while it carries tasks over restarts, left for the next start. When the
    /// run started from another commit than the plan said, the closing message says so too: the
    /// line sent while the run went on may not have arrived, and the closing message is the one
    /// the person is sure to read.
    ///
    /// A person's stop that was written down for this run (the task's entry has a `stop` for this run
    /// id) is read before the way the run ended. A run that ended as cancelled is closed `cancelled`
    /// with one line, who stopped it and what the log proves it kept; no delivery is offered. A run
    /// that ended by itself, accepted or failed, while the stop was being carried out is closed with
    /// the state its end has and its usual line, plus one sentence (see `stop::ended_sentence`); no
    /// delivery step runs and no delivery question is asked. Nanika is told the stop was seen in both.
    fn finish_run(&self, task: &Task, parts: &RunParts, result: Outcome<RunSummary>, repo: Option<&Path>) -> Outcome<()> {
        // Everything the run said must be in the thread, and its events on the server,
        // before the closing message.
        parts.link.flush();
        self.say_run_notes(&parts.recorder);
        for warning in parts.link.warnings() {
            self.note(&cleaned!("{}: {}", task.id, self.nika.cli.redact(&warning)));
        }
        // The run is over, so this computer's folders may have changed: say so to Nanika.
        self.mac_sync();
        if let Ok(summary) = &result {
            self.state.update(&task.id, |entry| entry.run = Some(summary.run.to_string()))?;
        }
        let stored_failure = parts.recorder.failure.lock().ok().and_then(|mut slot| slot.take());

        let cancelled = match &result {
            Ok(summary) => summary.outcome == RunOutcome::Cancelled,
            Err(fault) => fault.kind == FaultKind::Cancelled,
        };
        // A run that rested because it asked a person: its own gate wrote the question into the task's entry
        // (a pause with a question) before it asked the token to rest. Nothing is closed and nothing is told to Nanika as a
        // pause: the question stays open, the run is not in motion any more, and the next plan may start. A stop that was
        // written down for the run is finished below, as for any run whose log ends with the rest.
        if let Ok(summary) = &result
            && cancelled
            && !self.nika.cancel.is_cancelled()
            && !log_ended(&summary.log_path)
            && let Some(entry) = self.state.get(&task.id)?
            && !entry.stop.as_ref().is_some_and(|stop| stop.is_for(Some(summary.run.as_str())))
            && let Some((pause, asked)) = rest::resting(&entry)
            && pause.run == summary.run.as_str()
        {
            self.note(&cleaned!("{}: run {} rests on a question ({}) and gives up its place", task.id, summary.run, asked.title));
            return stored_failure.map_or(Ok(()), Err);
        }
        // A run that rested at a boundary because managed work is held: the engine ended it as
        // cancelled but wrote nothing that says it finished, and no person stopped it. It is kept as
        // paused, Nanika is told, and the thread gets one line. Nothing is closed.
        if let Ok(summary) = &result
            && cancelled
            && self.hold_duty()
            && !self.nika.cancel.is_cancelled()
            && !self.state.get(&task.id)?.and_then(|entry| entry.stop).is_some_and(|stop| stop.is_for(Some(summary.run.as_str())))
            && !log_ended(&summary.log_path)
        {
            // Paused only when the hold is known to be on. A run that rested because the hold could not be
            // read (or written down) is waiting: it is taken up by itself when a read works and no hold is on.
            let held = matches!(self.known(false), hold::Known::Hold(record) if record.on && !record.carry_on.iter().any(|run| run == summary.run.as_str()));
            if held {
                self.note(&cleaned!("{}: run {} rested before its next step because managed work is held", task.id, summary.run));
                self.begin_pause(task, summary.run.as_str())?;
                self.agent("idle", &cleaned!("managed work is held; run {} is paused", summary.run), None);
            } else {
                self.note(&cleaned!("{}: run {} rested before its next step because the hold could not be read; it goes on when a read works", task.id, summary.run));
                self.hold_here(task)?;
                self.agent("idle", &cleaned!("the hold cannot be read; run {} waits", summary.run), None);
            }
            return stored_failure.map_or(Ok(()), Err);
        }
        // A stop was recorded for a run whose log ends with the rest (no end in it): the run is finished the
        // way a stop for a paused run is, with no worker, not only its task closed.
        if let Ok(summary) = &result
            && cancelled
            && self.hold_duty()
            && !self.nika.cancel.is_cancelled()
            && !log_ended(&summary.log_path)
            && let Some(stop) = self.state.get(&task.id)?.and_then(|entry| entry.stop).filter(|stop| stop.is_for(Some(summary.run.as_str())))
        {
            let entry = self.state.get(&task.id)?;
            // The question a run at rest on a question asked is taken back: nobody is left to answer it.
            self.take_back_rest(&task.id, Some(task));
            let carry = entry.and_then(|entry| entry.carry);
            self.carry_run(task, summary.run.as_str(), carry.as_ref(), Some(&stop), true)?;
            return stored_failure.map_or(Ok(()), Err);
        }
        let stopped = self.carry() && self.nika.cancel.is_cancelled() && cancelled;
        if stopped {
            // The run is left as it is, resumable; the task stays working. A person's stop that was
            // written down is finished at the next start.
            self.leave_for_restart(task, "its run");
            return stored_failure.map_or(Ok(()), Err);
        }
        let entry = self.state.get(&task.id)?;
        // The run is over: the answer it may have been carried on with is not handed to anybody any more.
        self.state.update_if_present(&task.id, |own| own.given = None)?;
        let run_id: Option<String> = match &result {
            Ok(summary) => Some(summary.run.to_string()),
            Err(_) => entry.as_ref().and_then(|entry| entry.run.clone()),
        };
        // The run is over: the answer record of the plan that started it says how it ended.
        self.log_run_end(&task.id, run_id.as_deref(), &result, entry.as_ref().and_then(|entry| entry.stop.as_ref()).filter(|stop| stop.is_for(run_id.as_deref())));
        if let Some(stop) = entry.clone().and_then(|entry| entry.stop).filter(|stop| stop.is_for(run_id.as_deref())) {
            let kept = match &result {
                Ok(summary) => stop::kept_in_log(&summary.log_path),
                Err(_) => stop::Kept::unknown(),
            };
            // A stop that landed after the gate put its question and before the run ended: the closing below removes the entry
            // through `forget_entry`, which takes the question back.
            if cancelled {
                self.close_stopped(task, &stop, &kept, run_id.as_deref())?;
                return stored_failure.map_or(Ok(()), Err);
            }
            if let Ok(summary) = &result {
                let usual = self.closing_text(parts, summary, repo);
                self.close_ended_stopped(task, text::task_state_for(&summary.outcome), &usual, &stop, &kept, summary.run.as_str())?;
                return stored_failure.map_or(Ok(()), Err);
            }
        }

        match result {
            Ok(summary) => {
                let say = self.closing_text(parts, &summary, repo);
                let accepted = matches!(summary.outcome, RunOutcome::Accepted);
                if !(accepted && self.after_accepted(task, &summary, &say)?) {
                    self.close(task, text::task_state_for(&summary.outcome), Some(&say), &say)?;
                }
            }
            Err(fault) => {
                let state = if fault.kind == FaultKind::Cancelled { "cancelled" } else { "error" };
                let say = with_start_note(text::run_error_text(&fault.message), parts.recorder.start_note());
                self.close(task, state, Some(&say), &say)?;
            }
        }
        match stored_failure {
            Some(fault) => Err(fault),
            None => Ok(()),
        }
    }

    /// Writes the closing down, says it in the thread, marks the task, sets the agent idle,
    /// and forgets the task. When Nanika refuses the mark, the closing stays in the state
    /// file and is retried on the next poll. True when the task is fully closed.
    fn close(&self, task: &Task, state: &str, say: Option<&Clean>, result: &Clean) -> Outcome<bool> {
        self.close_with(task, state, result, &|| {
            if let Some(say) = say {
                self.say(task, say);
            }
        })
    }

    /// The same as `close`, but what is said in the thread is whatever `speak` does: it is
    /// called once, after the closing is written down and before the task is marked. Used
    /// where the message is more than text (a reply with a button).
    fn close_with(&self, task: &Task, state: &str, result: &Clean, speak: &dyn Fn()) -> Outcome<bool> {
        self.state.update(&task.id, |entry| {
            entry.closing = Some(Closing { state: state.to_string(), result: result.to_string() });
            // A task being closed has no delivery left to wait for.
            entry.delivery = None;
        })?;
        // The question the run rested on is given back at once, before anything that can fail or wait: while `mark` is refused the
        // entry keeps its closing and its pause, and the question must not stay open in Needs you meanwhile.
        self.take_back_rest(&task.id, Some(task));
        speak();
        if !self.mark(&task.id, state, Some(result)) {
            return Ok(false);
        }
        self.agent("idle", &clean(IDLE_NOTE), None);
        // The one place every removal of an entry goes through: a question its run rested on that is still open is taken back.
        self.forget_entry(&task.id, Some(task))?;
        self.forget_place(task);
        Ok(true)
    }

    /// First words when the loop starts: the agent is back and waiting, replacing the "stopped"
    /// note the last stop left.
    pub(crate) fn announce_waiting(&self) {
        // One try, like the goodbye: a Nanika that cannot be reached is the loop's business, and the
        // loop must start polling without waiting for retries.
        let _ = self.nika.once(&agent_state_args("idle", None, &clean(IDLE_NOTE), None));
    }

    /// Last words when the loop is told to stop: the agent is idle again. Like the idle state
    /// after a run, it clears the folder, repository and branch an earlier state of this loop
    /// named (only while the config asks for places): a loop stopped just after a run, or in the
    /// middle of one, must not leave the agent showing a folder it no longer works in. A `nika`
    /// that refuses the flags gets the plain command.
    pub(crate) fn say_goodbye(&self) {
        let args = agent_state_args("idle", None, &clean("stopped"), None);
        let clearing = self.config.places && !self.no_clear.load(Ordering::Relaxed) && self.flagged.swap(false, Ordering::Relaxed);
        if clearing {
            let mut with_flags = args.clone();
            with_flags.extend(clear_flags());
            match self.nika.once_ignoring_cancel(&with_flags) {
                Ok(_) => return,
                Err(fault) if refuses_flags(&fault.message) => self.no_clear.store(true, Ordering::Relaxed),
                Err(_) => {}
            }
        }
        let _ = self.nika.once_ignoring_cancel(&args);
    }
}

/// The request with every earlier piece of feedback added, oldest first.
pub(crate) fn compose_goal(goal: &str, feedback: &[String]) -> String {
    if feedback.is_empty() {
        return goal.to_string();
    }
    let mut text = format!("{goal}\n\nChanges asked for after earlier plans, oldest first:");
    for note in feedback {
        text.push_str(&format!("\n- {note}"));
    }
    text
}

/// The workspace a run recorded in its log, if the log has one.
pub(crate) fn workspace_in_log(log: &Path) -> Option<Workspace> {
    let contents = std::fs::read_to_string(log).ok()?;
    contents.lines().filter_map(|line| serde_json::from_str::<Event>(line).ok()).find_map(|event| match event.kind {
        EventKind::WorkspaceReady { path, branch, base_commit } => Some(Workspace { path, branch, base_commit }),
        _ => None,
    })
}

/// Whether a run's log has the run's end (`RunFinished`). A run that rested has none.
pub(crate) fn log_ended(log: &Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(log) else { return true };
    contents.lines().filter_map(|line| serde_json::from_str::<Event>(line).ok()).any(|event| matches!(event.kind, EventKind::RunFinished { .. }))
}

/// Whether a run's log shows it finished without committing anything: it has the run's end and
/// no recorded change before it. `false` when the log cannot be read or does not show the end, so
/// a partial log never claims that nothing changed.
pub(crate) fn finished_without_change(log: &Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(log) else { return false };
    let mut finished = false;
    for event in contents.lines().filter_map(|line| serde_json::from_str::<Event>(line).ok()) {
        match event.kind {
            EventKind::ChangeRecorded { .. } => return false,
            EventKind::RunFinished { .. } => finished = true,
            _ => {}
        }
    }
    finished
}

/// What a run's log says it is known to have cost: the sum of the attempts that reported a cost
/// and how many finished attempts reported none. `None` when the log cannot be read.
pub(crate) fn cost_floor_in_log(log: &Path) -> Option<text::CostFloor> {
    let contents = std::fs::read_to_string(log).ok()?;
    let mut seen = std::collections::HashSet::new();
    let mut floor = text::CostFloor { known_usd: 0.0, priced_attempts: 0, unknown_attempts: 0 };
    for event in contents.lines().filter_map(|line| serde_json::from_str::<Event>(line).ok()) {
        let (Some(phase), Some(attempt), EventKind::AttemptFinished { result }) = (event.phase, event.attempt, event.kind) else { continue };
        if !seen.insert((phase, attempt)) {
            continue;
        }
        match result.usage.cost_usd {
            Some(cost) => {
                floor.known_usd += cost;
                floor.priced_attempts += 1;
            }
            None => floor.unknown_attempts += 1,
        }
    }
    Some(floor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_counts_as_unchanged_only_when_its_log_shows_the_end_and_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let event = |seq: u64, kind: EventKind| serde_json::to_string(&Event { seq, at_ms: seq, run: "run_1".into(), phase: None, attempt: None, kind }).unwrap();
        let ready = || EventKind::WorkspaceReady { path: "/wt/run_1".into(), branch: "nk/run_1".into(), base_commit: "abc".into() };
        let change = || EventKind::ChangeRecorded { commit: "def".into(), files_changed: 1, insertions: 2, deletions: 0 };
        let end = || EventKind::RunFinished { outcome: RunOutcome::Accepted };
        let write = |name: &str, kinds: Vec<EventKind>| {
            let log = dir.path().join(name);
            let lines: Vec<String> = kinds.into_iter().enumerate().map(|(i, k)| event(i as u64 + 1, k)).collect();
            std::fs::write(&log, lines.join("\n")).unwrap();
            log
        };
        assert!(finished_without_change(&write("none.jsonl", vec![ready(), end()])), "finished, nothing committed");
        assert!(!finished_without_change(&write("changed.jsonl", vec![ready(), change(), end()])), "a change was committed");
        assert!(!finished_without_change(&write("partial.jsonl", vec![ready()])), "a log without the end claims nothing");
        assert!(!finished_without_change(&dir.path().join("missing.jsonl")), "no log claims nothing");
    }

    #[test]
    fn the_cost_floor_is_read_from_a_run_log_and_a_missing_log_gives_none() {
        use nk_core::{AttemptResult, Usage, WorkerExit};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.jsonl");
        let finished = |seq: u64, attempt: u32, cost: Option<f64>| Event {
            seq,
            at_ms: seq,
            run: "run_1".into(),
            phase: Some("build".into()),
            attempt: Some(attempt),
            kind: EventKind::AttemptFinished {
                result: AttemptResult { exit: WorkerExit::Completed, usage: Usage { cost_usd: cost, ..Usage::default() }, session: None, final_text: String::new() },
            },
        };
        let lines: Vec<String> = [finished(1, 1, Some(0.25)), finished(2, 2, None), finished(3, 3, Some(0.5)), finished(4, 4, None)]
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        std::fs::write(&log, format!("torn line\n{}\n", lines.join("\n"))).unwrap();
        assert_eq!(cost_floor_in_log(&log), Some(text::CostFloor { known_usd: 0.75, priced_attempts: 2, unknown_attempts: 2 }));
        assert_eq!(cost_floor_in_log(&dir.path().join("none.jsonl")), None);
    }

    #[test]
    fn feedback_is_added_to_the_goal_oldest_first() {
        assert_eq!(compose_goal("Add a parser", &[]), "Add a parser");
        assert_eq!(
            compose_goal("Add a parser", &["smaller".into(), "no new crate".into()]),
            "Add a parser\n\nChanges asked for after earlier plans, oldest first:\n- smaller\n- no new crate"
        );
    }

    #[test]
    fn the_workspace_is_read_from_a_run_log_and_a_missing_log_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.jsonl");
        let event = Event {
            seq: 2,
            at_ms: 5,
            run: "run_1".into(),
            phase: None,
            attempt: None,
            kind: EventKind::WorkspaceReady { path: "/wt/run_1".into(), branch: "nk/run_1".into(), base_commit: "abc".into() },
        };
        std::fs::write(&log, format!("not json\n{}\n", serde_json::to_string(&event).unwrap())).unwrap();
        assert_eq!(workspace_in_log(&log), Some(Workspace { path: "/wt/run_1".into(), branch: "nk/run_1".into(), base_commit: "abc".into() }));
        assert_eq!(workspace_in_log(&dir.path().join("none.jsonl")), None);
    }

    #[test]
    fn the_start_correction_goes_after_the_first_line_of_the_closing_message_and_only_when_there_is_one() {
        assert_eq!(with_start_note(clean("Run accepted.\nBranch nk/x."), None), "Run accepted.\nBranch nk/x.");
        assert_eq!(
            with_start_note(clean("Run accepted.\nBranch nk/x."), Some(clean("The start moved since the plan: now abc1234."))),
            "Run accepted.\nThe start moved since the plan: now abc1234.\nBranch nk/x."
        );
        assert_eq!(with_start_note(clean("Failed"), Some(clean("note"))), "Failed\nnote");
    }
}
