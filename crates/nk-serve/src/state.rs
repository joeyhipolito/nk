//! The small file that remembers which run belongs to which task, so a restart never plans
//! or runs the same task twice.

use crate::deliver::Choice;
use nk_core::{Fault, MissionSpec, Outcome};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// How a task will be closed in Nanika, saved before the closing calls are made, so that a
/// restart after a nika outage can finish the job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Closing {
    /// `done`, `error` or `cancelled`.
    pub state: String,
    /// The text for the task's result.
    pub result: String,
}

/// A delivery question that has been put to a person and not yet settled. Kept in the state
/// file so that it survives a restart and the loop can look for its answer on later polls,
/// instead of waiting for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingDelivery {
    /// The question in Nanika. Empty while there is none yet (it is created on the next look).
    pub approval: String,
    /// The run whose change is to be delivered.
    pub run: String,
    /// The run's `events.jsonl`, which `nk-deliver` reads.
    pub log: PathBuf,
    /// The run's branch, for the words said at the end.
    pub branch: String,
    /// The closing message of the run, which the task's result keeps.
    pub summary: String,
    /// What each choice would do, as posted in the thread each time the question is asked.
    pub offer: String,
    /// The choices on the buttons, in order. The answer is matched against these.
    pub offered: Vec<Choice>,
    /// When the offer was first made, in milliseconds since the epoch. A question that stays
    /// unanswered for longer than the loop's `deliver_wait` is withdrawn. `0` for an entry an
    /// older loop wrote: its age is counted from the first poll that sees it.
    #[serde(default)]
    pub asked_at_ms: u64,
    /// The settings say the patch is written by itself (no question). Kept as owed until it is done, so a
    /// hold that arrives first does not let it be written: it is a delivery step like any other.
    #[serde(default)]
    pub auto: bool,
}

/// What the delivery question says beyond its words, kept with the entry (beside `delivery`, which is not changed) so that
/// the question asked again after a restart carries the same choices. An entry an older loop wrote has none, and its question is asked
/// without choices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeliveryWords {
    /// The branch the change would be merged into, for the label of the merge button.
    pub target: String,
    /// What each way would do, one sentence for each of `PendingDelivery::offered`, in the same order (`leave it` last).
    pub does: Vec<String>,
    /// What a client that draws the choices shows in place of the detail.
    pub summary: String,
}

/// A plan that was made and shown, kept so that a restart neither plans it again nor says it
/// twice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedPlan {
    pub spec: MissionSpec,
    /// The mission text as it was posted.
    pub text: String,
    pub concerns: Vec<String>,
    /// Whether the plan was invited free text when it was asked about.
    pub free_text: bool,
    /// Whether the plan has been posted in the thread. Written after the post, so a stop
    /// between making the plan and posting it posts it on the next start, and a stop after
    /// posting it never posts it again.
    pub said: bool,
}

/// Where the agent works while a run goes on, as the loop last saw it from the run's own events:
/// the run's folder, the repository's name and the run's branch. Kept so that a restart can say
/// where the agent works in the very first state it sends, before it has read the run's log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkSeen {
    pub folder: String,
    pub repo: String,
    /// Empty for a mission with no repository.
    pub branch: String,
}

/// Where a task that the loop is carrying stood the last time it was written down. Only
/// kept while the loop is set up to carry on after a restart (`ServeConfig::resume`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Carry {
    /// The request as the planner is given it: without the `repo:` word and without feedback.
    pub goal: String,
    pub repo: Option<PathBuf>,
    /// What triage said about the size: `small`, `normal` or `large`.
    pub size: Option<String>,
    /// Feedback already taken from the person, oldest first.
    pub feedback: Vec<String>,
    /// The plan being asked about, once it has been made.
    pub plan: Option<SavedPlan>,
    /// The commit the saved plan said the run would start from, written when the plan was shown.
    /// A plan approved after a restart is still checked against it: when the workspace starts from
    /// another commit, the thread is told. `None` for a plan that named none (places off) and for
    /// a file an older loop wrote.
    #[serde(default)]
    pub plan_start: Option<String>,
    /// The task was being answered as a question, not planned.
    pub answering: bool,
    /// The phase the run was in, or about to start, the last time an event was seen.
    pub phase: Option<String>,
    /// Where the agent was working, once the run's workspace was ready. `None` before that and for
    /// a file an older loop wrote.
    #[serde(default)]
    pub work: Option<WorkSeen>,
    /// A person said `run` to the saved plan. Written before the run is started, so a plan that was
    /// approved while managed work was held runs after the release without asking again. Cleared
    /// when the plan is replaced by feedback.
    #[serde(default)]
    pub approved: bool,
    /// When the person said `run`, in milliseconds (the time Nanika gives the answer, else when the loop saw
    /// it). Approved plans are run one at a time in this order. `0` in a file an older loop wrote.
    #[serde(default)]
    pub approved_at: u64,
    /// The question about the saved plan: written when the plan is said, so that a restart finds the
    /// task at this stage. `None` until the plan has been said (and in a file an older loop wrote).
    #[serde(default)]
    pub asked: Option<PlanQuestion>,
    /// The questions about this task's plans that were dealt with (answered with feedback or refused,
    /// or taken back). A search of the thread for a question that was put and whose id was lost never
    /// takes one of these for the open one.
    #[serde(default)]
    pub spent: Vec<String>,
    /// How many plans this task has had (counted when each is saved). The identity of the message that says
    /// a plan goes with it (`plan-<task>-<n>`), so a post that is sent again is never twice. `0` in a file an
    /// earlier loop wrote.
    #[serde(default)]
    pub plan_no: u32,
    /// The thread was told that the yes to this plan waits for the run in motion.
    #[serde(default)]
    pub next_said: bool,
    /// The messages of the task's thread before the one that asked, as they were read when the task was sorted
    /// (`name: text`, oldest first, the last ten): given to the planner with the goal, so a plan made again (after
    /// feedback, after waiting for a place, after a restart) is made from the same lines and the thread is not read
    /// a second time. Empty for a request that started its thread and in a file an earlier loop wrote.
    #[serde(default)]
    pub thread: Vec<String>,
}

/// A request that was sorted as work while no place among the plans was free: what the sorting found, kept so
/// that it is not sorted again every turn. The task is still `created` in Nanika; it is planned, from this, when
/// a place is free.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Sorted {
    pub goal: String,
    pub repo: Option<PathBuf>,
    /// What triage said about the size: `small`, `normal` or `large`.
    pub size: Option<String>,
    /// The thread's lines read when it was sorted, kept like [`Carry::thread`].
    #[serde(default)]
    pub thread: Vec<String>,
}

/// The question "Run this plan?" for the saved plan: where it stands, written down before each step of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlanQuestion {
    /// The question in Nanika. Empty until `nika ask` has answered and its id is written.
    pub approval: String,
    /// `nika ask` was started for it (written before the call): when the id is still empty, the question
    /// may exist in the thread, so the thread is searched before another is asked.
    pub put: bool,
    /// How many questions about this plan Nanika cancelled before anyone answered (their person can no
    /// longer answer). One is asked again; the second ends the task.
    pub cancelled: u32,
}

/// A person in Nanika asked for the task's run to be ended for good. Written down before the run is
/// cancelled and before Nanika is told the request was seen, so a loop that is killed in between finds
/// it again at the next start and finishes the run instead of carrying it on. Whether a run ended
/// because a person stopped it, or because the loop was stopped (which leaves it to be carried on),
/// is read from this and from nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stop {
    /// Who asked, as a member id. `None` for a stop Nanika sent with no names (the run's agent can no
    /// longer see the run).
    #[serde(default)]
    pub by: Option<String>,
    /// That person's username. `None` when Nanika gave none.
    #[serde(default)]
    pub by_username: Option<String>,
    /// When it was asked, in milliseconds.
    #[serde(default)]
    pub at: u64,
    /// The run it was asked for. A stop is only for that run: the start finishes a run as stopped
    /// only when this is the entry's run. `None` in a file an earlier loop wrote, which counts as
    /// being for the entry's run.
    #[serde(default)]
    pub run: Option<String>,
    /// The person said `drop it` to the release question: nobody asked Nanika for a stop, so none is reported
    /// as seen, and the closing line says "Dropped".
    #[serde(default)]
    pub dropped: bool,
}

impl Stop {
    /// Whether this stop is for `run`: it names that run, or (a file an earlier loop wrote) names none.
    pub(crate) fn is_for(&self, run: Option<&str>) -> bool {
        match (&self.run, run) {
            (Some(mine), Some(run)) => mine == run,
            _ => true,
        }
    }
}

/// The hold on managed work as the loop last read it from Nanika, kept before anything acts on it so
/// that a restart knows what the loop had been told.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HoldRecord {
    /// The number of the last change of the switch (0: never used).
    pub seq: u64,
    pub on: bool,
    /// Who made the last change, as a username without `@`, when Nanika gave one.
    #[serde(default)]
    pub by: Option<String>,
    /// When it was changed, in milliseconds.
    #[serde(default)]
    pub at: Option<u64>,
    /// The runs someone let carry on under this number.
    #[serde(default)]
    pub carry_on: Vec<String>,
    /// When the loop read it, in milliseconds.
    #[serde(default)]
    pub read_at: u64,
}

/// What the file keeps besides the tasks: the runner's own name (made once) and the last hold read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Meta {
    #[serde(default)]
    pub runner: Option<String>,
    #[serde(default)]
    pub hold: Option<HoldRecord>,
    /// Questions that could not be taken back because Nanika was not reached: tried again each turn until
    /// Nanika answers (a refusal is an answer, and final). Kept here, not in a task's entry, which may be gone.
    #[serde(default)]
    pub owed_withdrawals: Vec<String>,
    /// Questions that may exist and could not be looked for (see [`OwedLook`]).
    #[serde(default)]
    pub owed_looks: Vec<OwedLook>,
}

/// A question that may exist in a thread (the id of the question a run rested on was never written) and that could not be
/// looked for because the listing failed: kept, with the owed withdrawals, to be looked for each turn until it works. Found,
/// it is taken back; not there, the debt is dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OwedLook {
    pub title: String,
    pub thread: String,
    /// The run whose question it was.
    #[serde(default)]
    pub run: String,
    /// When the debt was made, in milliseconds. A debt older than a day is dropped. 0 (a file an earlier loop wrote) is not dated.
    #[serde(default)]
    pub at_ms: u64,
}

/// The question "Carry on or drop it?" put to a person for a paused run. Written before it is asked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PauseQuestion {
    /// The question in Nanika. Empty while there is none yet (it is made on the next look).
    pub approval: String,
}

/// What a person answered to the question a run rests on, kept until the run is carried on and the
/// engine has been given it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RestAnswer {
    /// The option that was offered, or free text.
    pub answer: String,
    /// The username of whoever answered.
    pub by: String,
    /// When it was answered, in milliseconds (the time Nanika gives, else when the loop saw it). Runs at rest are carried
    /// on in the order of the answers.
    pub at: u64,
}

/// The question a run rests on: put to Nanika without waiting, kept in the pause of the task's entry so
/// that a restart neither asks it again nor carries the run on before it is answered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunAsk {
    /// The question in Nanika. Empty until `nika ask` has answered and its id is written.
    pub approval: String,
    /// `nika ask` was started for it (written before the call): when the id is still empty, the question may exist in
    /// the thread, so the thread is searched before another is asked.
    pub put: bool,
    /// The question as the engine asked it: the title is what the carried-on run's own question is matched by.
    pub title: String,
    pub detail: String,
    pub options: Vec<String>,
    /// What a person who may answer said. Kept until the engine has been given it.
    #[serde(default)]
    pub answer: Option<RestAnswer>,
    /// The question was taken back or cancelled in Nanika, at this time (milliseconds): nobody can answer it, so the run is
    /// carried on in its turn and asks again.
    #[serde(default)]
    pub lost: Option<u64>,
    /// The thread was told that the run carries on when the run that is going now has ended (said once).
    #[serde(default)]
    pub said_next: bool,
    /// The thread was told that the run carries on after the hold is released (said once).
    #[serde(default)]
    pub said_held: bool,
    /// The thread was told that the run waits for room on this Mac (said once).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub said_room: bool,
    /// The thread was told who answered and what ("Answered by joan: keep going"), when the answer was taken (said once).
    #[serde(default)]
    pub said_answer: bool,
    /// The thread and the channel the question was put in, kept so that a question whose id was never written can still be
    /// looked for and taken back when the task is gone from Nanika (round 3).
    #[serde(default)]
    pub thread: String,
    #[serde(default)]
    pub channel: String,
    /// The question was taken back (withdrawn, found gone, or written down as owed): whoever comes next finds nothing to do, so
    /// that every road may call the take-back and it happens once.
    #[serde(default)]
    pub taken_back: bool,
}

/// The answer a run that rested on a question is carried on with: written into the entry, beside the
/// pause, when the run is carried on, and taken out by the run's own gate when the engine asks the question again, which
/// hands it over once. Dropped, with a line in the loop's log, when the run starts an attempt without having asked that
/// question and when it ends. A pause written over the entry (the hold) cannot take it, and a restart finds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Given {
    /// The run it is for: only that run's gate hands it over.
    pub run: String,
    /// The question it answers, as the engine asked it: the first question the run asks with this title is given it.
    pub title: String,
    /// The option that was offered, or free text.
    pub answer: String,
    /// The username of whoever answered.
    pub by: String,
    /// When it was answered, in milliseconds.
    pub at: u64,
    /// The thread was told who answered when the answer was taken: the run's link does not say it again.
    #[serde(default)]
    pub said: bool,
}

/// A task's run that the loop paused because managed work was held: nothing of it runs, and it
/// waits for the hold to go and for a person to say what happens to it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pause {
    /// The run this is for.
    pub run: String,
    /// Whether the run is paused now. Kept (false) after it carries on, so the count keeps rising.
    pub paused: bool,
    /// The hold number it was paused under.
    pub seq: u64,
    /// Who held it, when the loop knew.
    #[serde(default)]
    pub by: Option<String>,
    /// The loop's own count of pause and resume reports for this run, from 1. Nanika acts only on a
    /// report whose count is higher than the last it acted on.
    pub changes: u64,
    /// Whether Nanika was told the current state (the last report went through, or was given up).
    pub reported: bool,
    /// Whether the thread was told the run is paused.
    pub said: bool,
    /// The release question, once it has been written down.
    #[serde(default)]
    pub question: Option<PauseQuestion>,
    /// `carry on` was answered: the run is resumed when the gate allows.
    #[serde(default)]
    pub carry_on: bool,
    /// The count `changes` was reserved for a resume report (written before the call), which is not yet
    /// taken and said. A report whose answer was not read is sent again with this same number.
    #[serde(default)]
    pub resuming: bool,
    /// Nanika answered a resume report with a conflict: the run is not running there any more, so it is over
    /// and is not started.
    #[serde(default)]
    pub over: bool,
    /// How many release questions were cancelled before anyone answered (their person can no longer answer).
    #[serde(default)]
    pub cancelled: u32,
    /// Nobody who may answer can be asked: said once in the thread, and not asked again every turn.
    #[serde(default)]
    pub nobody: bool,
    /// The run is at rest on a question it asked, not paused for the hold: nothing of it runs, the question
    /// stays open in Nanika, and the run is carried on when it is answered. Such a pause is never reported to Nanika as a
    /// pause (`reported` and `said` are set), and the hold does not touch it.
    #[serde(default)]
    pub asked: Option<RunAsk>,
}

/// What is remembered about one task.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    /// The next step of this task waits for managed work to be released. Looked at again each turn.
    #[serde(default)]
    pub held: bool,
    /// Set while the run is paused by the hold (or was, with the count of reports kept).
    #[serde(default)]
    pub pause: Option<Pause>,
    /// The run started for the task, once there is one.
    pub run: Option<String>,
    /// Set once the run has ended and the task is about to be closed.
    pub closing: Option<Closing>,
    /// Set while the task waits for somebody to say how its change is delivered.
    #[serde(default)]
    pub delivery: Option<PendingDelivery>,
    /// What the delivery question says beyond its words (see [`DeliveryWords`]). Set with `delivery`.
    #[serde(default)]
    pub delivery_words: Option<DeliveryWords>,
    /// Where the task stood, while the loop is set up to carry on after a restart.
    #[serde(default)]
    pub carry: Option<Carry>,
    /// Set when a person asked in Nanika for the task's run to be stopped. Such a run is never
    /// carried on: it is finished as cancelled and the task is closed.
    #[serde(default)]
    pub stop: Option<Stop>,
    /// Sorted as work, and waiting for a place among the plans (see [`Sorted`]).
    #[serde(default)]
    pub sorted: Option<Sorted>,
    /// The answer a run that rested on a question is carried on with, until its gate hands it over (see [`Given`]).
    #[serde(default)]
    pub given: Option<Given>,
}

/// How a run that a plan's `run` started ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEnded {
    /// `accepted`, `failed` or `stopped`.
    pub how: String,
    /// When the loop took the end, in milliseconds.
    pub at: u64,
    /// The phase a failed run failed in, when the engine said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Why a failed run failed, as the engine's own reason (one line).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Who stopped a stopped run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

/// What came of an answer. Set once and never changed by a later event. The two fields that cannot be known when the
/// outcome is set are filled in once, when they are known: `ended` for an outcome `run` (the run is under way when it is set),
/// and `question` for an outcome `planned_again` (the new plan has no question yet).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerOutcome {
    /// `run`, `stopped`, `planned_again`, `merged`, `pull_request`, `patch`, `left`, `expired`, `failed`, `carried_on`,
    /// `dropped`, `withdrawn`, `not_started` (a plan answered `run` whose run could not be started) or `refused` (answered by
    /// someone who may not answer, or by words that are not an offered answer).
    pub what: String,
    /// When it was set, in milliseconds.
    pub at: u64,
    /// `run`: the run the plan started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// `run`: how that run ended, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<RunEnded>,
    /// `planned_again`: the new plan's question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// `merged`: the commit made on the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// `pull_request`: its address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// `patch`: the file written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `failed` and `refused`: why, in one line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// `stopped`: who stopped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

impl AnswerOutcome {
    /// An outcome that says only what it is.
    pub(crate) fn of(what: &str, at: u64) -> Self {
        Self { what: what.to_string(), at, run: None, ended: None, question: None, commit: None, address: None, path: None, why: None, by: None }
    }
}

/// One question nk serve asked, with its answer and what came of it. Only ever added to: a record is never removed, an
/// answer and an outcome are set once. `nk answers` prints these.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerRecord {
    /// The question's id in Nanika.
    pub question: String,
    pub task: String,
    /// The run the question is about, when there is one (a plan's is known once its run starts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// `plan`, `delivery`, `hold`, or `rest` (a question the engine's own run asked and the loop put to Nanika for it).
    pub kind: String,
    /// When it was asked, in milliseconds.
    pub asked_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// The username of whoever answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<AnswerOutcome>,
}

#[derive(Default, Serialize, Deserialize)]
struct Contents {
    tasks: BTreeMap<String, Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    answers: Vec<AnswerRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hold: Option<HoldRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owed_withdrawals: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owed_looks: Vec<OwedLook>,
}

/// The state file. Every change is written at once (to a temporary file, then moved into
/// place) so a crash leaves either the old or the new contents.
pub(crate) struct StateFile {
    path: PathBuf,
    lock: SaveLock,
}

/// What every save of every handle counts with, so that no two saves in one process share a temporary name.
static SAVES: AtomicU64 = AtomicU64::new(0);

/// The lock that keeps the writers of ONE handle one at a time. It is **not poisoned by a panic**: a run's thread that
/// panics inside a change (or a load or a save) must not turn every later call, and with them every other run, into a
/// fault. That is safe because the file is replaced whole by a rename, so a panic can never leave it half written.
struct SaveLock(Mutex<()>);

impl SaveLock {
    /// Takes the lock. It cannot fail (the `Result` is only so that the callers read as they always did).
    fn lock(&self) -> Result<MutexGuard<'_, ()>, std::convert::Infallible> {
        Ok(self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl StateFile {
    /// Opens the file, creating its folder. A file that exists but cannot be read is an
    /// error: carrying on without it could plan a task twice.
    pub(crate) fn open(path: &Path) -> Outcome<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| Fault::io(format!("cannot create {}: {e}", parent.display())))?;
        }
        let state = Self { path: path.to_path_buf(), lock: SaveLock(Mutex::new(())) };
        state.load()?;
        Ok(state)
    }

    fn load(&self) -> Outcome<Contents> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) if text.trim().is_empty() => Ok(Contents::default()),
            Ok(text) => serde_json::from_str(&text).map_err(|e| Fault::invalid(format!("the state file {} is not readable: {e}", self.path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Contents::default()),
            Err(e) => Err(Fault::io(format!("cannot read {}: {e}", self.path.display()))),
        }
    }

    fn save(&self, contents: &Contents) -> Outcome<()> {
        let text = serde_json::to_string_pretty(contents).map_err(|e| Fault::internal(format!("cannot write the state file: {e}")))?;
        // A temporary name of its own for every save: the process id and a count. Two handles on one file (each has a lock of
        // its own), two threads, or `nk` in another process can therefore never write, or move, one another's temporary file.
        // (With one shared name, the second of two saves found nothing to rename: "cannot replace ...: No such file".)
        // For the tests that need every save to fail: a FOLDER where `<state file>.tmp` would be (the name every save used before each had
        // its own) still makes the save fail. Compiled out of the program.
        #[cfg(test)]
        {
            let mut obstacle = self.path.clone().into_os_string();
            obstacle.push(".tmp");
            if PathBuf::from(&obstacle).is_dir() {
                return Err(Fault::io(format!("cannot write {}: a folder is in the way", PathBuf::from(&obstacle).display())));
            }
        }
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(format!(".{}.{}.tmp", std::process::id(), SAVES.fetch_add(1, Ordering::SeqCst)));
        let temporary = PathBuf::from(temporary);
        if let Err(e) = std::fs::write(&temporary, text) {
            let _ = std::fs::remove_file(&temporary);
            return Err(Fault::io(format!("cannot write {}: {e}", temporary.display())));
        }
        std::fs::rename(&temporary, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            Fault::io(format!("cannot replace {}: {e}", self.path.display()))
        })
    }

    /// What is remembered about `task`.
    pub(crate) fn get(&self, task: &str) -> Outcome<Option<Entry>> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        Ok(self.load()?.tasks.get(task).cloned())
    }

    /// Every task that is remembered, with what is remembered about it.
    pub(crate) fn all(&self) -> Outcome<Vec<(String, Entry)>> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        Ok(self.load()?.tasks.into_iter().collect())
    }

    /// Changes the entry for `task` (creating it) and saves.
    pub(crate) fn update(&self, task: &str, change: impl FnOnce(&mut Entry)) -> Outcome<()> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let mut contents = self.load()?;
        change(contents.tasks.entry(task.to_string()).or_default());
        self.save(&contents)
    }

    /// Changes the entry for `task` when there is one, and saves. An entry that is not there is left so (nothing is created).
    pub(crate) fn update_if_present(&self, task: &str, change: impl FnOnce(&mut Entry)) -> Outcome<()> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let mut contents = self.load()?;
        let Some(entry) = contents.tasks.get_mut(task) else { return Ok(()) };
        let before = entry.clone();
        change(entry);
        if *entry == before { return Ok(()) }
        self.save(&contents)
    }

    /// Changes the carried state of `task` when it has some, and saves. An entry that is not
    /// there, or has no carried state, is left as it is (nothing is created).
    pub(crate) fn update_carry(&self, task: &str, change: impl FnOnce(&mut Carry)) -> Outcome<()> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let mut contents = self.load()?;
        let Some(carry) = contents.tasks.get_mut(task).and_then(|entry| entry.carry.as_mut()) else { return Ok(()) };
        change(carry);
        self.save(&contents)
    }

    /// What the file keeps besides the tasks.
    pub(crate) fn meta(&self) -> Outcome<Meta> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let contents = self.load()?;
        Ok(Meta { runner: contents.runner, hold: contents.hold, owed_withdrawals: contents.owed_withdrawals, owed_looks: contents.owed_looks })
    }

    /// Writes the hold that was read into the file, and, when it is the release of a hold that was on, gives
    /// every open delivery question the time it waited under the hold: in ONE write, so a write that fails
    /// leaves the hold on in the file (the release is seen again) and nothing credited. `Ok(true)` when this
    /// write was that release.
    pub(crate) fn record_hold(&self, record: &HoldRecord, now: u64) -> Outcome<bool> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let mut contents = self.load()?;
        let before = contents.hold.take();
        // An answer whose number is lower than the one held is an older answer: it is dropped, not written.
        if let Some(held) = before.as_ref().filter(|held| record.seq < held.seq) {
            contents.hold = Some(held.clone());
            return Ok(false);
        }
        let released = before.as_ref().is_some_and(|before| before.on) && !record.on;
        if let Some(before) = before.filter(|_| released) {
            let on_since = before.at.unwrap_or(before.read_at);
            for entry in contents.tasks.values_mut() {
                if let Some(delivery) = entry.delivery.as_mut().filter(|delivery| delivery.asked_at_ms != 0) {
                    delivery.asked_at_ms += now.saturating_sub(on_since.max(delivery.asked_at_ms));
                }
            }
        }
        contents.hold = Some(record.clone());
        self.save(&contents)?;
        Ok(released)
    }

    /// Changes what the file keeps besides the tasks, and saves.
    pub(crate) fn update_meta(&self, change: impl FnOnce(&mut Meta)) -> Outcome<()> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let mut contents = self.load()?;
        let mut meta = Meta {
            runner: contents.runner.take(),
            hold: contents.hold.take(),
            owed_withdrawals: std::mem::take(&mut contents.owed_withdrawals),
            owed_looks: std::mem::take(&mut contents.owed_looks),
        };
        change(&mut meta);
        contents.runner = meta.runner;
        contents.hold = meta.hold;
        contents.owed_withdrawals = meta.owed_withdrawals;
        contents.owed_looks = meta.owed_looks;
        self.save(&contents)
    }

    // ------------------------------------------------------------ the answer records

    /// Changes the answer records in one write. A write that changes nothing is not made.
    fn change_answers(&self, change: impl FnOnce(&mut Vec<AnswerRecord>)) -> Outcome<()> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let mut contents = self.load()?;
        let before = contents.answers.clone();
        change(&mut contents.answers);
        if contents.answers == before {
            return Ok(());
        }
        self.save(&contents)
    }

    /// Every answer record, oldest first.
    pub(crate) fn answers(&self) -> Outcome<Vec<AnswerRecord>> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let mut all = self.load()?.answers;
        all.sort_by_key(|record| record.asked_at);
        Ok(all)
    }

    /// Adds the record of a question that was asked. A question already written down is left as it is. A plan's question, asked after a
    /// plan answered with words (planned again), is also named by that earlier record, once.
    pub(crate) fn answer_asked(&self, record: AnswerRecord) -> Outcome<()> {
        if record.question.is_empty() {
            return Ok(());
        }
        self.change_answers(|all| {
            if all.iter().any(|known| known.question == record.question) {
                return;
            }
            if record.kind == "plan"
                && let Some(outcome) = all
                    .iter_mut()
                    .rev()
                    .filter(|known| known.task == record.task && known.kind == "plan")
                    .find_map(|known| known.outcome.as_mut().filter(|outcome| outcome.what == "planned_again" && outcome.question.is_none()))
            {
                outcome.question = Some(record.question.clone());
            }
            all.push(record);
        })
    }

    /// Writes down the answer to a question, once.
    pub(crate) fn answer_given(&self, question: &str, answer: &str, by: &str, at: u64) -> Outcome<()> {
        self.change_answers(|all| {
            if let Some(record) = all.iter_mut().find(|known| known.question == question && known.answer.is_none()) {
                record.answer = Some(answer.to_string());
                record.by = Some(by.to_string());
                record.answered_at = Some(at);
            }
        })
    }

    /// Writes down what came of an answer, once: an outcome that is set is never changed.
    pub(crate) fn answer_outcome(&self, question: &str, outcome: AnswerOutcome) -> Outcome<()> {
        self.change_answers(|all| {
            if let Some(record) = all.iter_mut().find(|known| known.question == question && known.outcome.is_none()) {
                record.outcome = Some(outcome);
            }
        })
    }

    /// A question taken back, or found cancelled, with no answer: its outcome is `withdrawn`, unless it has an answer or an outcome.
    pub(crate) fn answer_withdrawn(&self, question: &str, at: u64) -> Outcome<()> {
        self.change_answers(|all| {
            if let Some(record) = all.iter_mut().find(|known| known.question == question && known.answer.is_none() && known.outcome.is_none()) {
                record.outcome = Some(AnswerOutcome::of("withdrawn", at));
            }
        })
    }

    /// A run started for `task`: the plan the person answered `run` to, whose outcome is not set, gets the outcome `run` and the run.
    pub(crate) fn answer_run_started(&self, task: &str, run: &str, at: u64) -> Outcome<()> {
        self.change_answers(|all| {
            let latest = all.iter_mut().rev().find(|known| known.task == task && known.kind == "plan" && known.outcome.is_none() && known.answer.as_deref().is_some_and(|answer| answer.trim().eq_ignore_ascii_case("run")));
            if let Some(record) = latest {
                record.run = Some(run.to_string());
                record.outcome = Some(AnswerOutcome { run: Some(run.to_string()), ..AnswerOutcome::of("run", at) });
            }
        })
    }

    /// A plan answered `run` whose run could not be started (the runner or the link could not be made): the outcome is `not_started`,
    /// with why (one line).
    pub(crate) fn answer_not_started(&self, task: &str, why: &str, at: u64) -> Outcome<()> {
        self.change_answers(|all| {
            let latest = all.iter_mut().rev().find(|known| known.task == task && known.kind == "plan" && known.outcome.is_none() && known.answer.as_deref().is_some_and(|answer| answer.trim().eq_ignore_ascii_case("run")));
            if let Some(record) = latest {
                record.outcome = Some(AnswerOutcome { why: Some(why.to_string()), ..AnswerOutcome::of("not_started", at) });
            }
        })
    }

    /// A run ended: the record whose outcome is that run, and does not say how it ended yet, says it, once.
    pub(crate) fn answer_run_ended(&self, task: &str, run: &str, ended: RunEnded) -> Outcome<()> {
        self.change_answers(|all| {
            let found = all
                .iter_mut()
                .rev()
                .filter(|known| known.task == task)
                .find_map(|known| known.outcome.as_mut().filter(|outcome| outcome.what == "run" && outcome.ended.is_none() && outcome.run.as_deref() == Some(run)));
            if let Some(outcome) = found {
                outcome.ended = Some(ended);
            }
        })
    }

    /// Forgets `task`.
    pub(crate) fn remove(&self, task: &str) -> Outcome<()> {
        let _guard = self.lock.lock().map_err(|_| Fault::internal("the state file lock is poisoned"))?;
        let mut contents = self.load()?;
        if contents.tasks.remove(task).is_some() {
            self.save(&contents)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_remembers_a_run_and_a_reopened_file_still_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("serve.json");
        let state = StateFile::open(&path).unwrap();
        assert_eq!(state.get("task_1").unwrap(), None);
        state.update("task_1", |e| e.run = Some("run_a".into())).unwrap();
        let reopened = StateFile::open(&path).unwrap();
        assert_eq!(reopened.get("task_1").unwrap(), Some(Entry { run: Some("run_a".into()), ..Entry::default() }));
    }

    #[test]
    fn removing_a_task_forgets_only_that_task() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::open(&dir.path().join("s.json")).unwrap();
        state.update("a", |e| e.run = Some("1".into())).unwrap();
        state.update("b", |e| e.run = Some("2".into())).unwrap();
        state.remove("a").unwrap();
        assert_eq!(state.get("a").unwrap(), None);
        assert!(state.get("b").unwrap().is_some());
        state.remove("missing").unwrap();
    }

    #[test]
    fn a_closing_note_is_kept_with_the_entry() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::open(&dir.path().join("s.json")).unwrap();
        state.update("a", |e| e.closing = Some(Closing { state: "done".into(), result: "ok".into() })).unwrap();
        assert_eq!(state.get("a").unwrap().and_then(|e| e.closing).map(|c| c.state), Some("done".to_string()));
    }

    #[test]
    fn a_pending_delivery_is_kept_across_a_reopen_and_an_old_file_without_one_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, r#"{"tasks":{"old":{"run":"run_1","closing":null}}}"#).unwrap();
        let state = StateFile::open(&path).unwrap();
        assert_eq!(state.get("old").unwrap().unwrap().delivery, None);
        let pending = PendingDelivery {
            approval: "apr_1".into(),
            run: "run_1".into(),
            log: "/runs/run_1/events.jsonl".into(),
            branch: "nk/run_1".into(),
            summary: "Run accepted.".into(),
            offer: "How?".into(),
            offered: vec![Choice::Merge, Choice::Leave],
            asked_at_ms: 7,
            auto: false,
        };
        state.update("new", |e| e.delivery = Some(pending.clone())).unwrap();
        let reopened = StateFile::open(&path).unwrap();
        assert_eq!(reopened.get("new").unwrap().unwrap().delivery, Some(pending));
        let all: Vec<String> = reopened.all().unwrap().into_iter().map(|(id, _)| id).collect();
        assert_eq!(all, ["new", "old"]);
    }

    #[test]
    fn a_file_that_cannot_be_read_stops_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, "{not json").unwrap();
        let fault = StateFile::open(&path).err().unwrap();
        assert_eq!(fault.kind, nk_core::FaultKind::Invalid);
        assert!(fault.message.contains("not readable"), "{}", fault.message);
    }

    #[test]
    fn the_start_a_saved_plan_named_is_kept_across_a_reopen_and_an_old_carry_without_one_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, r#"{"tasks":{"old":{"run":null,"closing":null,"carry":{"goal":"g","repo":null,"size":null,"feedback":[],"plan":null,"answering":false,"phase":null}}}}"#).unwrap();
        let state = StateFile::open(&path).unwrap();
        assert_eq!(state.get("old").unwrap().unwrap().carry.unwrap().plan_start, None, "an older loop's file has none");
        state.update_carry("old", |carry| carry.plan_start = Some("a".repeat(40))).unwrap();
        let reopened = StateFile::open(&path).unwrap();
        assert_eq!(reopened.get("old").unwrap().unwrap().carry.unwrap().plan_start, Some("a".repeat(40)));
    }

    #[test]
    fn where_the_agent_works_is_kept_across_a_reopen_and_an_older_carry_without_it_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, r#"{"tasks":{"old":{"run":"run_1","closing":null,"carry":{"goal":"g","repo":null,"size":null,"feedback":[],"plan":null,"answering":false,"phase":null}}}}"#).unwrap();
        let state = StateFile::open(&path).unwrap();
        assert_eq!(state.get("old").unwrap().unwrap().carry.unwrap().work, None, "an older loop's file has none");
        let seen = WorkSeen { folder: "/wt/run_1".into(), repo: "crew".into(), branch: "nk/run_1".into() };
        state.update_carry("old", |carry| carry.work = Some(seen.clone())).unwrap();
        let reopened = StateFile::open(&path).unwrap();
        assert_eq!(reopened.get("old").unwrap().unwrap().carry.unwrap().work, Some(seen));
    }

    #[test]
    fn changing_the_carry_of_a_task_that_has_none_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::open(&dir.path().join("s.json")).unwrap();
        state.update_carry("nobody", |carry| carry.plan_start = Some("x".into())).unwrap();
        assert_eq!(state.get("nobody").unwrap(), None, "no entry was made");
        state.update("bare", |e| e.run = Some("run_1".into())).unwrap();
        state.update_carry("bare", |carry| carry.plan_start = Some("x".into())).unwrap();
        assert_eq!(state.get("bare").unwrap().unwrap().carry, None, "and no carry was made for an entry that had none");
    }

    #[test]
    fn the_release_of_a_hold_and_the_time_its_delivery_questions_waited_under_it_are_one_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let state = StateFile::open(&path).unwrap();
        let hold = |on: bool, seq: u64| HoldRecord { seq, on, by: None, at: Some(1_000_000), carry_on: vec![], read_at: 0 };
        let pending = PendingDelivery { approval: "apr".into(), run: "run_1".into(), log: "/l".into(), branch: "b".into(), summary: "s".into(), offer: "o".into(), offered: vec![], asked_at_ms: 500_000, auto: false };
        state.update("t", |e| e.delivery = Some(pending)).unwrap();
        state.update_meta(|m| m.hold = Some(hold(true, 2))).unwrap();

        // A write that fails changes neither: the hold stays on in the file, so the release is seen again.
        let blocked = dir.path().join("s.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(state.record_hold(&hold(false, 3), 4_000_000).is_err());
        assert!(state.meta().unwrap().hold.unwrap().on, "the hold was not changed");
        assert_eq!(state.get("t").unwrap().unwrap().delivery.unwrap().asked_at_ms, 500_000, "and nothing was credited");
        std::fs::remove_dir(&blocked).unwrap();

        // A write that works records the release and the credit together: it waited from 1_000_000 to 4_000_000.
        assert!(state.record_hold(&hold(false, 3), 4_000_000).unwrap());
        assert!(!state.meta().unwrap().hold.unwrap().on);
        assert_eq!(state.get("t").unwrap().unwrap().delivery.unwrap().asked_at_ms, 3_500_000);
        // Writing the same off hold again credits nothing more.
        assert!(!state.record_hold(&hold(false, 3), 9_000_000).unwrap());
        assert_eq!(state.get("t").unwrap().unwrap().delivery.unwrap().asked_at_ms, 3_500_000);
    }

    #[test]
    fn an_answer_whose_number_is_lower_than_the_one_held_is_dropped_and_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::open(&dir.path().join("s.json")).unwrap();
        let hold = |on: bool, seq: u64| HoldRecord { seq, on, by: None, at: None, carry_on: vec![], read_at: 0 };
        state.record_hold(&hold(true, 5), 10).unwrap();
        // An older answer (the report thread's read arrived after the watcher's newer one) changes nothing.
        state.record_hold(&hold(false, 4), 20).unwrap();
        let kept = state.meta().unwrap().hold.unwrap();
        assert_eq!((kept.seq, kept.on), (5, true));
        // The same number and a higher one are taken.
        state.record_hold(&hold(false, 6), 30).unwrap();
        assert_eq!(state.meta().unwrap().hold.unwrap().seq, 6);
    }

    #[test]
    fn a_stop_is_kept_across_a_reopen_with_or_without_names_and_an_older_file_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, r#"{"tasks":{"old":{"run":"run_1","closing":null}}}"#).unwrap();
        let state = StateFile::open(&path).unwrap();
        assert_eq!(state.get("old").unwrap().unwrap().stop, None, "an older loop's file has none");
        let named = Stop { by: Some("mem_joan".into()), by_username: Some("joan".into()), at: 5, run: Some("run_1".into()), dropped: false };
        let nameless = Stop { by: None, by_username: None, at: 9, run: Some("run_2".into()), dropped: false };
        state.update("old", |e| e.stop = Some(named.clone())).unwrap();
        state.update("blind", |e| e.stop = Some(nameless.clone())).unwrap();
        let reopened = StateFile::open(&path).unwrap();
        assert_eq!(reopened.get("old").unwrap().unwrap().stop, Some(named));
        assert_eq!(reopened.get("blind").unwrap().unwrap().stop, Some(nameless));
    }

    #[test]
    fn a_stop_is_for_the_run_it_names_and_a_stop_an_earlier_loop_wrote_without_a_run_is_for_the_entrys_run() {
        let for_run_1 = Stop { by: None, by_username: None, at: 1, run: Some("run_1".into()), dropped: false };
        assert!(for_run_1.is_for(Some("run_1")));
        assert!(!for_run_1.is_for(Some("run_2")), "a stop for another run is not this run's");
        let old: Stop = serde_json::from_str(r#"{"by":"mem_a","by_username":"a","at":3}"#).unwrap();
        assert_eq!(old.run, None);
        assert!(old.is_for(Some("run_9")) && old.is_for(None));
    }

    fn asked(question: &str, task: &str, kind: &str, at: u64) -> AnswerRecord {
        AnswerRecord { question: question.into(), task: task.into(), run: None, kind: kind.into(), asked_at: at, answer: None, by: None, answered_at: None, outcome: None }
    }

    #[test]
    fn an_answer_record_is_added_once_and_its_answer_and_its_outcome_are_set_once_and_never_changed_by_a_later_event() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::open(&dir.path().join("s.json")).unwrap();
        state.answer_asked(asked("apr_1", "t", "delivery", 10)).unwrap();
        state.answer_asked(asked("apr_1", "t", "delivery", 99)).unwrap();
        assert_eq!(state.answers().unwrap().len(), 1, "a question is written down once");
        state.answer_given("apr_1", "merge", "joan", 20).unwrap();
        state.answer_given("apr_1", "patch", "ana", 30).unwrap();
        state.answer_outcome("apr_1", AnswerOutcome { commit: Some("abc".into()), ..AnswerOutcome::of("merged", 40) }).unwrap();
        // Later events: a withdraw, another outcome, the end of a run.
        state.answer_withdrawn("apr_1", 50).unwrap();
        state.answer_outcome("apr_1", AnswerOutcome::of("expired", 60)).unwrap();
        state.answer_run_ended("t", "run_1", RunEnded { how: "failed".into(), at: 70, phase: None, why: None, by: None }).unwrap();
        let record = state.answers().unwrap().remove(0);
        assert_eq!((record.answer.as_deref(), record.by.as_deref(), record.answered_at), (Some("merge"), Some("joan"), Some(20)));
        assert_eq!(record.outcome, Some(AnswerOutcome { commit: Some("abc".into()), ..AnswerOutcome::of("merged", 40) }));
    }

    #[test]
    fn a_question_with_an_answer_is_never_called_withdrawn_and_one_without_is() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::open(&dir.path().join("s.json")).unwrap();
        state.answer_asked(asked("apr_1", "t", "hold", 1)).unwrap();
        state.answer_asked(asked("apr_2", "t", "hold", 2)).unwrap();
        state.answer_given("apr_1", "carry on", "joan", 3).unwrap();
        state.answer_withdrawn("apr_1", 4).unwrap();
        state.answer_withdrawn("apr_2", 4).unwrap();
        let all = state.answers().unwrap();
        assert_eq!(all[0].outcome, None, "answered: an outcome comes from what was done with the answer");
        assert_eq!(all[1].outcome.as_ref().map(|outcome| outcome.what.as_str()), Some("withdrawn"));
    }

    #[test]
    fn a_plan_answered_run_gets_its_run_once_then_its_end_once_and_a_plan_answered_with_words_names_the_next_question() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::open(&dir.path().join("s.json")).unwrap();
        state.answer_asked(asked("apr_1", "t", "plan", 1)).unwrap();
        state.answer_given("apr_1", "make it smaller", "joan", 2).unwrap();
        state.answer_outcome("apr_1", AnswerOutcome::of("planned_again", 3)).unwrap();
        // No run follows words: a run start finds no plan answered `run`.
        state.answer_run_started("t", "run_0", 4).unwrap();
        assert_eq!(state.answers().unwrap()[0].run, None);
        state.answer_asked(asked("apr_2", "t", "plan", 5)).unwrap();
        state.answer_given("apr_2", "run", "joan", 6).unwrap();
        state.answer_run_started("t", "run_1", 7).unwrap();
        state.answer_run_started("t", "run_2", 8).unwrap();
        state.answer_run_ended("t", "run_1", RunEnded { how: "accepted".into(), at: 9, phase: None, why: None, by: None }).unwrap();
        state.answer_run_ended("t", "run_1", RunEnded { how: "failed".into(), at: 10, phase: None, why: None, by: None }).unwrap();
        let all = state.answers().unwrap();
        assert_eq!(all[0].outcome.as_ref().and_then(|outcome| outcome.question.as_deref()), Some("apr_2"), "planned again: the new question");
        let run = all[1].outcome.as_ref().unwrap();
        assert_eq!((run.what.as_str(), run.run.as_deref(), all[1].run.as_deref()), ("run", Some("run_1"), Some("run_1")));
        assert_eq!(run.ended.as_ref().map(|ended| (ended.how.as_str(), ended.at)), Some(("accepted", 9)), "the first end stands");
    }

    #[test]
    fn answer_records_survive_a_reopen_come_oldest_first_and_an_older_file_without_them_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, r#"{"tasks":{"old":{"run":"run_1","closing":null}}}"#).unwrap();
        let state = StateFile::open(&path).unwrap();
        assert_eq!(state.answers().unwrap(), vec![]);
        state.answer_asked(asked("apr_b", "t", "plan", 20)).unwrap();
        state.answer_asked(asked("apr_a", "t", "plan", 10)).unwrap();
        state.update("other", |entry| entry.run = Some("run_2".into())).unwrap();
        let reopened = StateFile::open(&path).unwrap();
        let order: Vec<String> = reopened.answers().unwrap().into_iter().map(|record| record.question).collect();
        assert_eq!(order, ["apr_a", "apr_b"]);
        assert!(reopened.get("old").unwrap().is_some() && reopened.get("other").unwrap().is_some(), "the tasks are untouched");
    }

    #[test]
    fn runs_in_motion_saves_from_two_handles_and_several_threads_at_once_never_fail_two_hundred_times_over() {
        // Two handles on one file, each with a lock of its own (as a test's handle and the server's, or `nk` in another process),
        // and four threads between them. With one temporary name for every save, the second of two saves that met found its
        // temporary file already moved away: "cannot replace ...: No such file or directory".
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serve-state.json");
        let first = StateFile::open(&path).unwrap();
        let second = StateFile::open(&path).unwrap();
        let failures = Mutex::new(Vec::<String>::new());
        std::thread::scope(|scope| {
            for (handle, who) in [(&first, "a"), (&first, "b"), (&second, "c"), (&second, "d")] {
                let failures = &failures;
                scope.spawn(move || {
                    for count in 0..200 {
                        if let Err(fault) = handle.update(&format!("task_{who}"), |entry| entry.run = Some(format!("run_{count}"))) {
                            failures.lock().unwrap().push(fault.message);
                        }
                    }
                });
            }
        });
        let failures = failures.into_inner().unwrap();
        assert!(failures.is_empty(), "{} saves failed, the first: {:?}", failures.len(), failures.first());
        assert!(first.all().is_ok(), "the file is whole at the end");
        let leftovers = std::fs::read_dir(dir.path()).unwrap().filter_map(Result::ok).filter(|file| file.file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(leftovers, 0, "no temporary file is left behind");
    }

    #[test]
    fn runs_in_motion_a_panic_inside_a_change_does_not_poison_the_lock_for_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateFile::open(&dir.path().join("s.json")).unwrap();
        state.update("t", |entry| entry.run = Some("run_1".into())).unwrap();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = state.update("t", |_| panic!("a run's thread panics inside the change"));
        }));
        assert!(panicked.is_err(), "the change panicked");
        // Every later call works, and the file is as it was before the change.
        state.update("u", |entry| entry.run = Some("run_2".into())).unwrap();
        assert_eq!(state.get("t").unwrap().unwrap().run.as_deref(), Some("run_1"));
        assert_eq!(state.all().unwrap().len(), 2);
    }
}
