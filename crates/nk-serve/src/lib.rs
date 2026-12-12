//! Missions started from Nanika.
//!
//! [`serve`] runs as one Nanika agent. In Nanika, writing `@<agent> <request>` in a channel
//! creates a task for the agent, tied to a thread. For each such task, one at a time, the
//! loop: checks who asked, finds the repo, makes a plan, posts it and asks "Run this plan?",
//! runs it once somebody says `run`, and closes the task with a result message. Nothing runs
//! that nobody approved.
//!
//! When the config gives a [`TriageFn`], every message first gets a very fast look that
//! decides what kind of message it is. A greeting is answered in the thread and the task is
//! closed, with no plan and no question. A question is answered by one read-only worker
//! (see [`AnswerFn`]) and closed, with no plan and no approval, because nothing is changed.
//! Only work goes on to be planned, with its size handed to the planner. Without a
//! [`TriageFn`] every message is work, which is how the loop behaved before triage existed.
//!
//! After an accepted run that recorded a change, the loop goes on to ask, in the same thread,
//! how to deliver it (merge, pull request, patch, or leave it), using `nk-deliver`. The
//! question is not waited for: it is kept in the state file and looked at on later polls, so
//! other tasks are served meanwhile and a restart loses nothing. Nothing is merged, pushed or
//! opened without an answer from somebody who may ask the agent for work.
//!
//! When the config gives a [`ResumeFn`], a restart loses nothing: a task the state file says
//! was left working is carried on (its plan is not made or posted again, its open question is
//! found again, its run is resumed), and a stop leaves everything resumable and says nothing
//! in any thread. Without one, a task left working is closed as interrupted, as before. A saved
//! plan is carried on only while the place it was made for is still the place: when a fresh look
//! at where the task's code is gives another folder, the plan is dropped, the thread says so, and
//! the task is planned again. A run that is carried on tells Nanika its place whole: the resume is
//! given a [`HistoryFn`] that gives the task's Nanika link the run's whole log, so the link that is
//! new in this process knows the workspace's base commit and the place the run wrote down before it
//! sends them, and sends what the dead process never got confirmed. The first state the loop sends
//! for such a run already says where the agent works (the folder, the repository and the branch),
//! from what the loop kept of the run in its own state file.
//!
//! **A person stops a run from Nanika.** While a run goes on, a watcher thread asks Nanika every
//! [`ServeConfig::control_poll`] what the agent is asked to do about its runs
//! (`nika run control`). When the answer names this task's run, the watcher writes the stop into
//! the task's entry of the state file, cancels the run's token by name and tells Nanika it was seen
//! (`nika run stop-seen`), in that order, and does nothing else if the write fails. The run's token
//! is a child of the loop's, so Ctrl-C keeps its meaning (the run is left as it is and carried on
//! at the next start) and a stop from Nanika means "this run is over": the run ends as cancelled, the
//! task is closed `cancelled` with one line (`Stopped by @<username>.` and what the log proves was
//! kept), no delivery is offered, and a stopped run is never carried on, even if the loop was killed
//! between writing the stop and cancelling the run. Before a run is carried on at a start, Nanika is
//! asked whether a person pressed Stop while the loop was down; a stop that was found but cannot be
//! written down leaves the task as it is for the next start (no work follows a stop that was found).
//! A waiting question ends with the run and is withdrawn in Nanika. A `nika` or a server with no
//! `run control` is said once in the notes and never asked again until the loop restarts.
//!
//! When the config turns on [`ServeConfig::places`], the loop also knows where the work
//! happens. The folder for a request is, in this order, a `repo:` word, Nanika's answer for the
//! task's channel (`nika mac where`), the settings' per-channel map, or none; the plan says
//! which folder, which commit and which computer, and where the work is meant to land; Nanika is
//! told what this computer has (`nika mac sync`) when the loop starts and after each run; and
//! a runner built with [`ServeConfig::placed_runner`] is told the repository and computer so
//! the run can write them down. A task that cannot be placed because Nanika does not answer waits
//! for the next poll without holding back the tasks created after it, and is told once, in its
//! thread, why it has waited when the wait has been long ([`ServeConfig::place_wait_notice`]).
//!
//! **Managed work can be held in Nanika** (an owner or an admin turns the switch on). The loop reads the hold at
//! the top of every turn, while a run goes on and before a step when its last read is old, and writes it into the
//! state file before anything acts on it. One gate stands in front of every step it starts (the sorting of a
//! request, a plan, the question about a plan, a run, a resume, a direct answer, a delivery question, its
//! settlement and its action): held, and the step's run not among those let carry on, the step is not started
//! and the task's entry stays as it is. A step in progress finishes. A run under a hold is asked to rest
//! (`CancelToken::rest`) and stops at the engine's next boundary; it is kept as paused, Nanika is told, the
//! thread gets one line, and after the release it asks "Carry on or drop it?". A hold that cannot be read starts
//! nothing and says so on the agent; an answer with no hold in it is an older Nanika and no gate. The whole of it
//! is off unless `control_poll` is not zero and a [`ResumeFn`] is given. See `server/hold.rs`.
//!
//! **A run goes on beside the loop**. The loop hands a run to a thread of its own (`server/motion.rs`)
//! and keeps turning: while it goes, new requests are planned and asked about, answers to plan and delivery
//! questions are taken, a stop for a paused run is seen, and the agent's note says both what the run is doing
//! and how many plans wait. Still one run at a time: an approved plan waits for it, in the order of the yes. The
//! loop names the run in the task's entry before the engine is called ([`ServeConfig::run_logged`] tells a run
//! that was named and never begun from one to carry on), so a plan is never run twice. Stopping the loop waits
//! for the run's thread. The end of a run is taken on the first turn after it; the loop turns at its usual rate
//! (`poll_interval`) while a run is in motion, and the end of the run ends the wait at once.
//!
//! **More than one run in motion**. [`ServeConfig::runs_at_once`] (1 to 4, 1 by default, which is exactly the loop with one run beside it)
//! gives the loop that many places, each with a thread of its own, and each run its own cancel, log, watcher and part of the screen. Approved
//! plans start in the order of the yes while a place is free, and a run that starts beside another one reads the Mac first
//! ([`ServeConfig::room`]); the first run never waits for it and a run in motion is never stopped for it. A stop names its run; the loop's stop,
//! a hold and a drain reach every run in motion; a run whose thread panics frees its place and the others go on. With more than one place the
//! agent's screen lists the queue (`server/queue.rs`). See `server/motion.rs`.
//!
//! **A run that asks a person rests and gives up its place**. The loop gives each run its own gate
//! (`server/rest.rs`): asked something, it puts the question to Nanika without waiting, writes it into the task's entry
//! (a pause with a question), asks the run's token to rest and answers "cancelled"; the engine leaves the run at rest
//! with the question open, and the next approved plan runs. Every turn looks once at the question of each run at rest;
//! when it is answered by someone who may answer the run is carried on in its turn and handed the answer (the engine asks
//! the question again; the gate answers it from the entry, and Nanika is not asked twice). At most
//! [`ServeConfig::rests_ahead`] runs rest at once; at the limit a run waits in place, and 0 turns the whole of it off.
//!
//! **A request made inside a thread is understood from the thread**. For a task asked in a reply
//! the loop reads the messages before it once (`server/triage.rs`), keeps the lines with the task
//! (`Carry::thread`, `Sorted::thread`) and gives them to the planner with the request, so a plan made again
//! (feedback, a place that was waited for, a restart) is made from the same lines. A message that only points
//! ("^", a bare mention, an emoji) is the words the same person wrote in the thread after the agent last spoke
//! there; with none to take it is answered as it always was.
//!
//! **Everything the loop sends out is cleaned text.** What it says in a thread, the result and the
//! note it gives Nanika, the picture of the agent's screen and the lines of its own log are
//! `nk_core::env::Clean`: text that has been through the engine's one cleaner, which only the
//! cleaner can make. The functions that send words take that type and nothing else (and
//! `nk_nika::Arg` keeps exact values, such as an id, a folder or a branch, apart from words), so a
//! new place that sends raw text does not compile.
//!
//! The loop does not depend on the engine. It is given a planning function and a way to
//! build a [`MissionRunner`] (see [`RunnerFn`]), so it can be tested with fakes. Everything
//! it says to Nanika goes through the `nika` program.
#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity))]

mod approval;
mod choices;
mod nika;
mod deliver;
mod place;
mod request;
mod screen;
mod server;
mod state;
mod text;
#[cfg(test)]
mod watchdog;
mod world;


use nika::Nika;
use nk_core::env::Clean;
use nk_core::{CancelToken, Event, Fault, HumanGate, MissionRunner, Outcome, Reporter, RunSummary, cleaned};
use nk_nika::NikaCli;
use nk_plan::{Plan, PlanRequest};
use state::StateFile;
use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use nk_deliver::Settings as DeliverSettings;
pub use nk_triage::{Kind, Size, Triage, TriageRequest};
pub use place::RunPlace;

pub use world::{DrainAsked, Holder, ask_drain, drain_path, holder, is_another_loop, lock_path};

/// What the planner is asked: the planning request, and how big triage thought the work was.
///
/// It dereferences to the [`PlanRequest`], so a planner can read `ask.goal` and `ask.repo`
/// as before. The size is separate because `nk-plan` knows nothing about triage.
#[derive(Clone, Debug)]
pub struct PlanAsk {
    /// The goal and the repo, as the planner takes them.
    pub request: PlanRequest,
    /// How big the work is, when triage said. `None` when triage is off or the person
    /// insisted with `do:` or `plan:`; plan it as an ordinary task.
    pub size: Option<Size>,
}

impl Deref for PlanAsk {
    type Target = PlanRequest;
    fn deref(&self) -> &PlanRequest {
        &self.request
    }
}

/// Makes a plan for a request: the goal, the repo the planner should look at, and the size.
pub type PlanFn<'a> = dyn Fn(&PlanAsk, &CancelToken) -> Outcome<Plan> + Send + Sync + 'a;

/// What a question is asked with: the person's words, where to look, and the thread so far.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnswerRequest {
    /// The question as the person wrote it, with the mention and any `repo:` word taken off.
    pub text: String,
    /// The repository to look in, or `None` for the empty-folder case.
    pub repo: Option<PathBuf>,
    /// The id of the channel the question was asked in, so the answerer can say where it is.
    pub channel: String,
    /// The messages of the thread before the question, oldest first, as `name: text`.
    pub thread: Vec<String>,
}

/// Decides what kind of message a request is. It never fails: see `nk-triage`, where
/// everything that goes wrong falls toward work.
pub type TriageFn = dyn Fn(&TriageRequest, &CancelToken) -> Triage + Send + Sync;

/// Answers a question with one read-only worker run and returns its final text. The loop
/// posts the text in the thread, cut at the message limit.
pub type AnswerFn = dyn Fn(&AnswerRequest, &CancelToken) -> Outcome<String> + Send + Sync;

/// Builds the runner for one task. It is given the reporter that shows the run in the
/// task's thread and the gate that asks questions through Nanika; the runner it returns must
/// use both (the engine puts the reporter on its log and the gate on its parts).
pub type RunnerFn<'a> = dyn Fn(Arc<dyn Reporter>, Arc<dyn HumanGate>) -> Outcome<Arc<dyn MissionRunner>> + Send + Sync + 'a;

/// Like [`RunnerFn`], for a loop that knows where the work happens: it is also told the
/// repository (as Nanika names it) and the computer the run is on, so the run can write them down
/// with where it starts and lands. Used instead of the [`RunnerFn`] when [`ServeConfig::places`]
/// is on.
pub type PlacedRunnerFn = dyn Fn(Arc<dyn Reporter>, Arc<dyn HumanGate>, &RunPlace) -> Outcome<Arc<dyn MissionRunner>> + Send + Sync;

/// Gives the Nanika link of a task's carried-on run the run's whole log. It is given every event the
/// log has, in order, and is called once, before the carried-on run goes on. The link of this
/// process has not seen any of them, and Nanika may hold some, all or none of them, so the link asks
/// Nanika what it holds and sends the rest; they also tell the link the workspace's base commit and
/// the place the run wrote down, so the place it sends to Nanika is whole.
pub type HistoryFn = dyn Fn(&[Event]) + Send + Sync;

/// Carries on a run whose process stopped, with the same reporter and gate a new run gets. It
/// is given the run's id, the reporter and the gate of the task, the [`HistoryFn`] of the task's
/// Nanika link (to be called with the log's events before the run goes on), and the run's cancel
/// token (a child of the loop's: the loop's stop reaches it, and so does a person's stop in
/// Nanika), and returns the run's summary when the run ends. The caller (`nk-cli`) builds it from
/// what `nk resume` does. A run that cannot be carried on (its log or branch is gone, the
/// mission its log holds is not the exact one, or the engine refuses) is an `Err` whose words are
/// said to the person; a stop of the loop leaves the run resumable and returns a summary whose
/// outcome is `Cancelled`, or an `Err` of kind `Cancelled`. A token that is already cancelled by
/// the time the log has been read (a run a person stopped before the loop was killed) ends the
/// run as cancelled.
pub type ResumeFn = dyn Fn(&str, Arc<dyn Reporter>, Arc<dyn HumanGate>, Arc<HistoryFn>, &CancelToken) -> Outcome<RunSummary> + Send + Sync;

/// Says whether the log of the run with this id exists (see [`ServeConfig::run_logged`]).
pub type RunLoggedFn = dyn Fn(&str) -> bool + Send + Sync;

/// Where the loop writes plain lines about what it is doing and what went wrong. Every line it is
/// given has been through the cleaner.
pub type LogFn<'a> = dyn Fn(&str) + Send + Sync + 'a;

/// What the loop does with the change of an accepted run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeliverSetting {
    /// Ask in the task's thread how to deliver it (merge, pull request, patch, leave it), and
    /// do what an allowed person answers. The default.
    #[default]
    Ask,
    /// Never ask and never deliver: the task ends with the branch and the `git diff` command.
    Never,
    /// Always write the patch file in the run's folder and never ask. Nothing is merged or
    /// pushed.
    Patch,
}

/// How many plans may wait for an answer at once unless the settings say.
pub const DEFAULT_PLANS_AHEAD: usize = 3;

/// How many runs may rest on a question they asked at once unless the settings say.
pub const DEFAULT_RESTS_AHEAD: usize = 3;

/// How many runs are in motion at once unless the settings say: one, which is how the loop always behaved.
pub const DEFAULT_RUNS_AT_ONCE: usize = 1;

/// The most runs that may be in motion at once. A setting above it is refused by whoever reads the setting, and the loop
/// keeps no more than this whatever it is given.
pub const MAX_RUNS_AT_ONCE: usize = 4;

/// How the loop is set up.
#[derive(Clone)]
pub struct ServeConfig {
    /// The `nika` program: a path, or a bare name found on `PATH`.
    pub nika_program: PathBuf,
    /// Passed to `nika` as `CREW_SERVER` when set.
    pub server: Option<String>,
    /// The agent's own token, passed to `nika` as `CREW_TOKEN`. Never logged.
    pub token: Option<String>,
    /// The agent's username in Nanika (with or without `@`). Tasks assigned to it are served.
    pub agent: String,
    /// Usernames allowed to ask, in addition to the agent's owner, who may always ask and
    /// answer (the list adds people to the owner, it no longer replaces them). Empty
    /// means the agent's owner only. The same people may answer a delivery question.
    pub allow: Vec<String>,
    /// A repo per channel name (with or without `#`), used when a request names none (and,
    /// with [`ServeConfig::places`], when Nanika has no folder for the channel on this computer).
    pub channel_repos: HashMap<String, PathBuf>,
    /// The small file that remembers which run belongs to which task.
    pub state_file: PathBuf,
    /// How long to wait between looks at Nanika when there is nothing to do.
    pub poll_interval: Duration,
    /// How long to wait before trying a failed `nika` command again.
    pub retry_pause: Duration,
    /// How many more times a failed `nika` command is tried before the step gives up.
    pub retries: u32,
    /// How long a `nika` command may run before it is killed (questions wait without limit).
    pub command_timeout: Duration,
    /// How many times a person's free-text feedback is planned again before the question
    /// stops offering free text.
    pub max_feedback_rounds: u32,
    /// Whether each run's whole event trace is also sent to the Nanika server, tied to the
    /// task, so everyone sees its timeline. On by default.
    pub upload: bool,
    /// Gives a run's change as one diff, so each task's Nanika link also sends it to the Nanika
    /// server (only while `upload` is on). `None` by default: whoever builds the loop gives it,
    /// because this crate does not ask git for diffs itself.
    pub patch_source: Option<nk_nika::PatchSource>,
    /// What happens to the change of an accepted run. `Ask` by default.
    pub deliver: DeliverSetting,
    /// The `git` and `gh` programs `nk-deliver` runs, its time limit and extra environment.
    /// The two "insist" switches in it are never set by the loop: a failed run and a run that
    /// was already delivered are not offered.
    pub delivery: DeliverSettings,
    /// Decides what kind of message each request is. `None` by default, which means every
    /// request is work (and `do:`, `plan:` and `ask:` are ordinary words), exactly as the
    /// loop behaved before triage. Only requests from people who may ask are triaged.
    pub triage: Option<Arc<TriageFn>>,
    /// Answers questions. `None` by default; then a message triage calls a question is
    /// planned as work, because there is nothing to answer it with.
    pub answer: Option<Arc<AnswerFn>>,
    /// Carries on a run after a restart. `None` by default, which keeps the old behaviour:
    /// a task left working is closed as interrupted and a stop closes the task it interrupts.
    /// When set, a restart carries every task on and a stop leaves everything resumable.
    pub resume: Option<Arc<ResumeFn>>,
    /// How often the agent's screen on the Nanika server is updated with the loop's last 40 log
    /// lines (`nika screen put`) while a task is worked on. `None` by default: no screen.
    pub screen: Option<Duration>,
    /// How long a delivery question may stay unanswered. Past it the question is withdrawn,
    /// the thread is told the change stays on its branch, and the task is closed done.
    /// 72 hours by default.
    pub deliver_wait: Duration,
    /// Whether the loop knows where the work happens. Off by default, which keeps the loop as it
    /// was. On: the folder of a request comes from a `repo:` word, else from Nanika
    /// (`nika mac where --channel <id>`, its `copy.path`), else from `channel_repos`; a channel
    /// whose repository Nanika names but this computer has no folder for (and `channel_repos` does
    /// not have) is answered with how to add one; a mission with no base starts from Nanika's
    /// default branch; the plan says which folder, commit and computer and where the work lands;
    /// `nika mac sync` runs when the loop starts and after each run; the agent's state is
    /// cleared of its folder, repository and branch when it goes idle after a run; and the
    /// runner given by [`ServeConfig::placed_runner`] is told the repository and computer. A
    /// `nika` that does not know `mac` is used as if this were off, without a word in a thread.
    pub places: bool,
    /// This computer's name, said in the plan ("on Joan's MacBook") when Nanika does not give
    /// one. `None` by default.
    pub machine: Option<String>,
    /// Builds the runner for one task when [`ServeConfig::places`] is on, told the repository
    /// and the computer. `None` by default: the [`RunnerFn`] given to [`serve`] is used.
    pub placed_runner: Option<Arc<PlacedRunnerFn>>,
    /// How long the loop believes that its `nika` has no `mac` command before it asks again, so a
    /// `nika` upgraded while the loop stays up is noticed. Ten minutes by default.
    pub place_memory: Duration,
    /// How long a task may wait for Nanika to say where its channel's code is before its thread is
    /// told, once, why it waits. Ten minutes by default.
    pub place_wait_notice: Duration,
    /// How often, while a run goes on, the loop asks Nanika whether a person asked for it to be
    /// stopped (`nika run control`), and whether it asks before a run is carried on at a start.
    /// Zero turns both off, which is the default of this crate (the loop then never looks, as
    /// before); `nk serve` sets 3 seconds unless its settings say otherwise. The same question also
    /// carries the hold on managed work, so the loop's side of the hold (the gate, the pause) is on
    /// only while this is not zero and [`ServeConfig::resume`] is given: a paused run cannot be
    /// carried on without a way to resume it. It is also how old a read of the hold may be before a
    /// step is started on it.
    pub control_poll: Duration,
    /// How many plans may wait for an answer at once. A new request is planned and asked about only while
    /// fewer than this many plans wait; the rest stay as Nanika has them (`created`) and are taken up in order
    /// as questions are settled. 3 by default; never less than 1.
    pub plans_ahead: usize,
    /// Whether the log of a run exists. The loop writes a run's id into the task's entry BEFORE the
    /// engine is called, so after a crash an entry may name a run whose log was never made: that run is started
    /// under the id it was given, and one whose log exists is carried on. `None` (the default) counts every
    /// named run as one with a log, which is how the loop behaved before.
    pub run_logged: Option<Arc<RunLoggedFn>>,
    /// How many runs may rest on a question they asked at once. A run that asks a person is not kept in its
    /// place until the answer: the loop gives it its own gate, which puts the question to Nanika without waiting, writes
    /// it into the task's entry and asks the run to rest; the next plan runs, and when the question is answered the run
    /// is carried on in its turn and given the answer. Runs at rest keep their copy of the repository, so at most this
    /// many rest at once; a run that asks when the limit is reached waits in place, as before. 3 by default; 0 turns
    /// the whole of it off (a run waits in place for its answer). It also needs a [`ResumeFn`]: a run cannot be carried
    /// on without one.
    pub rests_ahead: usize,
    /// How many runs are in motion at once: each on a thread of its own, with its own cancel, log, watcher and part of the
    /// screen. 1 by default, which is how the loop behaved before the setting existed (nothing a person or a log can see is
    /// different); at most [`MAX_RUNS_AT_ONCE`] (a larger number is cut to it, and 0 counts as 1). Approved plans start in the order of
    /// the yes while a place is free; a run that is to start beside another one also reads the Mac (see [`ServeConfig::room`]).
    pub runs_at_once: usize,
    /// The room whose signals are read before a run starts beside another run: memory pressure at warning or worse, or free
    /// disk under the room's floor, and the run waits (it says why to the person and in the loop's note) and the Mac is read again at
    /// every turn. The first run, taken while nothing is in motion, is never held back by it, and a run in motion is never stopped for
    /// it. `None` by default: the Mac is not read. A room that is turned off (`NK_ROOM=off`) is not read either.
    pub room: Option<nk_room::Room>,
}

impl ServeConfig {
    /// The usual settings: poll every 5 seconds, retry a failed command 12 times 5 seconds
    /// apart, a 30-second command limit, three feedback rounds, the owner only may ask,
    /// no per-channel repos, runs uploaded to the Nanika server, a delivery question after
    /// an accepted run, no triage (every request is work), no places, and no look at Nanika for a
    /// stop while a run goes on.
    pub fn new(nika_program: impl Into<PathBuf>, agent: impl Into<String>, state_file: impl Into<PathBuf>) -> Self {
        Self {
            nika_program: nika_program.into(),
            server: None,
            token: None,
            agent: agent.into(),
            allow: Vec::new(),
            channel_repos: HashMap::new(),
            state_file: state_file.into(),
            poll_interval: Duration::from_secs(5),
            retry_pause: Duration::from_secs(5),
            retries: 12,
            command_timeout: Duration::from_secs(30),
            max_feedback_rounds: 3,
            upload: true,
            patch_source: None,
            deliver: DeliverSetting::Ask,
            delivery: DeliverSettings::default(),
            triage: None,
            answer: None,
            resume: None,
            screen: None,
            deliver_wait: Duration::from_secs(72 * 3600),
            places: false,
            machine: None,
            placed_runner: None,
            place_memory: Duration::from_secs(600),
            place_wait_notice: Duration::from_secs(600),
            control_poll: Duration::ZERO,
            plans_ahead: DEFAULT_PLANS_AHEAD,
            run_logged: None,
            rests_ahead: DEFAULT_RESTS_AHEAD,
            runs_at_once: DEFAULT_RUNS_AT_ONCE,
            room: None,
        }
    }
}

impl fmt::Debug for ServeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServeConfig")
            .field("crew_program", &self.nika_program)
            .field("server", &self.server)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("agent", &self.agent)
            .field("allow", &self.allow)
            .field("channel_repos", &self.channel_repos)
            .field("state_file", &self.state_file)
            .field("poll_interval", &self.poll_interval)
            .field("retry_pause", &self.retry_pause)
            .field("retries", &self.retries)
            .field("command_timeout", &self.command_timeout)
            .field("max_feedback_rounds", &self.max_feedback_rounds)
            .field("upload", &self.upload)
            .field("patch_source", &self.patch_source.as_ref().map(|_| "given"))
            .field("deliver", &self.deliver)
            .field("delivery", &self.delivery)
            .field("triage", &self.triage.as_ref().map(|_| "given"))
            .field("answer", &self.answer.as_ref().map(|_| "given"))
            .field("resume", &self.resume.as_ref().map(|_| "given"))
            .field("screen", &self.screen)
            .field("deliver_wait", &self.deliver_wait)
            .field("places", &self.places)
            .field("machine", &self.machine)
            .field("placed_runner", &self.placed_runner.as_ref().map(|_| "given"))
            .field("place_memory", &self.place_memory)
            .field("place_wait_notice", &self.place_wait_notice)
            .field("control_poll", &self.control_poll)
            .field("plans_ahead", &self.plans_ahead)
            .field("run_logged", &self.run_logged.as_ref().map(|_| "given"))
            .field("rests_ahead", &self.rests_ahead)
            .field("runs_at_once", &self.runs_at_once)
            .field("room", &self.room.as_ref().map(|_| "given"))
            .finish()
    }
}

/// How many tasks the state file at `state_file` holds that are in progress: planned, being
/// asked about, running or waiting for a delivery answer. These are the tasks a loop with a
/// [`ResumeFn`] carries on at its next start. `0` when the file is missing or cannot be read.
pub fn tasks_in_progress(state_file: &std::path::Path) -> usize {
    StateFile::open(state_file).and_then(|state| state.all()).map_or(0, |all| all.iter().filter(|(_, entry)| entry.closing.is_none()).count())
}

/// What the state file kept of the hold on managed work: the last hold the loop read from Nanika, and
/// this runner's own name. For `nk serve check`, which says it beside what the server says now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedHold {
    /// The number of the last change of the switch (0: never used).
    pub seq: u64,
    pub on: bool,
    /// Who made the last change, as a username without `@`.
    pub by: Option<String>,
    /// When the loop read it, in milliseconds since the epoch.
    pub read_at: u64,
    /// The runner's own name, once the loop has made one.
    pub runner: Option<String>,
}

/// The hold the state file at `state_file` kept, when the loop has read one. `None` when it has not
/// (no file, or a loop that never read a hold), and when the file cannot be read.
pub fn saved_hold(state_file: &std::path::Path) -> Option<SavedHold> {
    if !state_file.exists() {
        return None;
    }
    let meta = StateFile::open(state_file).and_then(|state| state.meta()).ok()?;
    let hold = meta.hold?;
    Some(SavedHold { seq: hold.seq, on: hold.on, by: hold.by, read_at: hold.read_at, runner: meta.runner })
}

/// Every answer record the state file at `state_file` keeps, oldest first, each as one line of JSON: a question nk serve
/// asked, its answer and who gave it, and what came of it. Reads the file as it is, so it may be called while a loop runs; a file
/// that is not there has no records, and nothing is created.
pub fn answer_lines(state_file: &std::path::Path) -> Outcome<Vec<String>> {
    if !state_file.exists() {
        return Ok(Vec::new());
    }
    StateFile::open(state_file)?
        .answers()?
        .iter()
        .map(|record| serde_json::to_string(record).map_err(|e| Fault::internal(format!("cannot write an answer record: {e}"))))
        .collect()
}

/// Made inside the scope of [`serve`]: when the loop's thread panics, the threads beside it are let go.
struct LoopPanicked<'a, 'b> {
    cancel: &'a CancelToken,
    server: &'a server::Server<'b>,
    screen: &'a screen::Screen,
}

impl Drop for LoopPanicked<'_, '_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.cancel.cancel();
            self.server.close_jobs();
            self.screen.shutdown();
        }
    }
}

/// Serves tasks until `cancel` is set, then returns `Ok(())`.
///
/// A failure of the `nika` program never ends the loop: the step is retried after a pause,
/// and a poll that fails is tried again at the next poll. The loop returns an error only when
/// it cannot do its job safely: the state file cannot be read or written, or the agent is not
/// a member of the Nanika server. At start, a task found `working` that an earlier start left
/// behind is reported in its thread as interrupted (with the `nk resume <run>` command when a
/// run was recorded) and marked `error`. A task waiting for a delivery answer is not
/// interrupted: its question is still open, and its answer is looked for on every poll. With
/// a [`ResumeFn`] in the config, nothing is closed as interrupted: each task is carried on
/// from where the state file says it was (see the crate documentation).
pub fn serve(config: &ServeConfig, plan: &PlanFn, runner: &RunnerFn, log: &LogFn, cancel: &CancelToken) -> Outcome<()> {
    // In a test, a loop that does not return after it was told to stop ends the test program
    // with a message instead of holding the test up for ever.
    #[cfg(test)]
    let _watchdog = watchdog::Watchdog::start(cancel);
    // One loop for one world: the lock beside the state file is taken before the state is read,
    // and held for as long as this loop lives. A second loop is refused here, touching nothing.
    let mut world = world::World::take(&config.state_file)?;
    let state = Arc::new(StateFile::open(&config.state_file)?);
    let cli = NikaCli::new(config.nika_program.clone(), config.server.clone(), config.token.clone(), config.command_timeout);
    let sender = screen::Sender {
        program: config.nika_program.clone(),
        server: config.server.clone(),
        token: config.token.clone(),
        timeout: config.command_timeout,
    };
    let nika = Nika { cli, retries: config.retries, pause: config.retry_pause, cancel: cancel.clone() };
    let screen = Arc::new(screen::Screen::new(config.screen));
    let (motion, workers) = server::Motion::new(config.runs_at_once.clamp(1, MAX_RUNS_AT_ONCE));
    let server = server::Server {
        config,
        nika,
        plan,
        runner,
        state,
        log,
        screen: Arc::clone(&screen),
        no_approval_id: AtomicBool::new(false),
        places: Mutex::new(HashMap::new()),
        planned: Mutex::new(HashMap::new()),
        no_mac: Mutex::new(None),
        waiting: Mutex::new(HashMap::new()),
        no_sync: AtomicBool::new(false),
        flagged: AtomicBool::new(false),
        no_clear: AtomicBool::new(false),
        stop: server::StopState::default(),
        hold: server::HoldState::default(),
        agent_told: Mutex::new(None),
        unchecked: Mutex::new(std::collections::HashSet::new()),
        ask_run: std::sync::OnceLock::new(),
        motion,
        fresh_yes: Mutex::new(std::collections::HashSet::new()),
        drain: server::DrainState::new(world::drain_path(&config.state_file)),
    };
    // What the loop says about itself goes out as cleaned text, whoever made it.
    let say = |line: &Clean| log(line);
    say(&cleaned!("serving tasks for @{}", config.agent.trim_start_matches('@')));
    if world.stale_drain {
        say(&cleaned!("removed a request to drain that an earlier loop left; serving as usual"));
    }
    // The last stop left the agent's note at "stopped": say it is back before anything else, so
    // Nanika never shows a serving agent as stopped. A task carried on from the last start sets its
    // own state as soon as it resumes.
    server.announce_waiting();
    // Tell Nanika which folders this computer keeps, so it can answer "where is this channel's
    // repository" for them.
    server.mac_sync();
    std::thread::scope(|scope| {
        if config.screen.is_some() {
            scope.spawn(|| screen.run(&sender, &say));
        }
        // The threads the runs go on in, beside the loop: one for each place, so that as many runs as `runs_at_once` says can
        // be in motion (see `server/motion.rs`).
        for worker in workers {
            scope.spawn(|| server.work(worker));
        }
        // A panic on the loop's thread leaves this closure by unwinding: this guard asks every run in motion to stop
        // (as on Ctrl-C), lets the runs' threads end and shuts the screen's thread down, so that the scope can join
        // and the panic ends the program instead of hanging it.
        let _leaving = LoopPanicked { cancel, server: &server, screen: &screen };
        let mut recovered = false;
        let result = loop {
            if cancel.is_cancelled() {
                break Ok(());
            }
            // At every poll: is the lock file still the one this loop holds? When it was removed
            // the lock is taken again; when another loop has it by now this loop stops at once,
            // with no goodbye (the agent's state is the other loop's now).
            if let Err(fault) = world.keep() {
                break Err(fault);
            }
            match server.tick(&mut recovered) {
                // Asked to drain, and nothing is left in motion: the loop leaves, and `serve` returns without
                // having been cancelled (the only way it returns `Ok` without a cancel).
                Ok(_) if server.drained() => break Ok(()),
                Ok(handled) => {
                    // The usual wait, run in motion or not; the end of a run in motion ends it at once.
                    if !handled && !server.wait(config.poll_interval) {
                        break Ok(());
                    }
                }
                Err(fault) => break Err(fault),
            }
        };
        // The loop does not leave before the run's thread has ended: a stop of the loop has asked the run to stop
        // (its token hangs under the loop's) and its end is taken here as a turn would take it.
        let motion_end = server.stop_motion(result.is_ok());
        screen.shutdown();
        result.and(motion_end)
    })?;
    // A loop that cannot carry tasks over a restart closes the tasks that wait for an answer, and takes
    // their questions back; one that can leaves them as they are.
    server.wind_down();
    server.say_goodbye();
    say(&cleaned!("stopped"));
    Ok(())
}

#[cfg(test)]
mod choices_tests;
#[cfg(test)]
mod delivery_tests;
#[cfg(test)]
mod fakenika;
#[cfg(test)]
mod hold_tests;
#[cfg(test)]
mod place_tests;
#[cfg(test)]
mod plans_tests;
#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod stop3_tests;
#[cfg(test)]
mod stop_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod triage_tests;
#[cfg(test)]
mod plan_workers_tests;
