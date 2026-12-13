//! The loop itself: one mission run, phase by phase, and resuming one that was interrupted.

mod baseline;
mod fix;
mod marks;
mod proof;
mod review_access;
mod start;

use crate::ask::{
    ACCEPT, Asked, KEEP_GOING, STOP, TRY_AGAIN, blockers_title, budget_title, kind_of, out_of_attempts_title, same_twice_title,
};
use crate::head;
use crate::later::{LaterVerdict, find_later_verdict_in_text};
use crate::prompt::{
    BaselineCheck, LaterInput, PromptInput, REVIEW_FILE, ReviewVerdict, build_later_review_prompt, build_prompt_with_costs,
    find_verdict_in_text, build_retry_prompt,
};
use crate::resume::{PhaseResume, Restored, restore};
use crate::{Engine, EngineParts, ReviewAccess};
use nk_core::EventSink;
use nk_core::{
    AttemptResult, CancelToken, Event, EventKind, FailReason, FaultKind, HumanAsk, Level, MissionSpec, Outcome, PhaseId,
    PhaseKind, PhaseOutcome, PhaseSpec, RunId, RunOutcome, RunSummary, Runtime, Tier, Usage, WorkRequest, WorkerExit,
    Worker, Workspace, now_ms,
};
use fix::Later;
use proof::{Repeat, SetAside, Settled as Repeated};
use review_access::Settled;
use start::{NotStartedAnswer, Watched, crash_detail, first_line, session_is_gone};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// A reviewer whose verdict cannot be used gets this many runs in one round.
const REVIEW_TRIES: u32 = 2;

/// How much of a check's output is compared when deciding whether two failures are the same.
const SAME_OUTPUT_CHARS: usize = 600;

/// Tells a worker that the attempt before it was cut short, so it checks what is there.
const INTERRUPTED: &str = "An earlier attempt at this phase was interrupted when the process running the mission \
died. Whatever it had written is committed in the workspace: look at what is there before redoing anything.";

/// Total cost and attempt count. Cost becomes unknown as soon as one attempt has none.
#[derive(Default)]
pub(crate) struct Tally {
    pub total: f64,
    pub missing: bool,
    pub attempts: u32,
}

impl Tally {
    fn add(&mut self, usage: &Usage) {
        self.attempts += 1;
        match usage.cost_usd {
            Some(cost) => self.total += cost,
            None => self.missing = true,
        }
    }

    fn cost(&self) -> Option<f64> {
        if self.missing { None } else { Some(self.total) }
    }
}

/// What a passed review says to later phases.
pub(crate) fn pass_text(warnings: &[String]) -> String {
    if warnings.is_empty() {
        "Review passed with nothing to report.".to_string()
    } else {
        format!("Review passed. Warnings:\n- {}", warnings.join("\n- "))
    }
}

/// What a review says to later phases when a person accepted it despite blockers.
pub(crate) fn accepted_text(blockers: &[String]) -> String {
    format!("Review accepted by a person despite blockers:\n- {}", blockers.join("\n- "))
}

/// Sets the final message of a phase, keeping the order phases first passed in.
pub(crate) fn upsert_text(texts: &mut Vec<(PhaseId, String)>, id: &PhaseId, text: String) {
    match texts.iter_mut().find(|(p, _)| p == id) {
        Some(slot) => slot.1 = text,
        None => texts.push((id.clone(), text)),
    }
}

/// A mission with no repository has a plain folder for a workspace, with an empty branch.
/// Its files are the result, so the folder is kept rather than released.
fn is_plain_folder(ws: &Workspace) -> bool {
    ws.branch.is_empty()
}

/// Releases a workspace after a run, except a plain folder, which is kept.
fn release_workspace(parts: &EngineParts, ws: &Workspace) -> Outcome<()> {
    if is_plain_folder(ws) { Ok(()) } else { parts.workspaces.release(ws, false) }
}

/// Whole cents as dollars, for messages: 150 is `$1.50`.
fn dollars(cents: u64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// The part of a check's output that is compared between two failures: trimmed, and cut to its
/// last `SAME_OUTPUT_CHARS` characters on a character boundary.
fn comparable_tail(output: &str) -> &str {
    let text = output.trim();
    match text.char_indices().rev().nth(SAME_OUTPUT_CHARS - 1) {
        Some((start, _)) => &text[start..],
        None => text,
    }
}

/// What a failed attempt failed on, kept so the next failure can be compared with it. Two
/// attempts with the same `key` failed the same way, so a stronger model cannot be expected to
/// do better. A timeout has no evidence: it may only have needed more time.
#[derive(Clone)]
struct Evidence {
    key: String,
    /// What to tell a person when it repeats.
    what: String,
}

impl Evidence {
    /// A check that failed with this output.
    fn check(name: &str, output: &str) -> Self {
        let tail = comparable_tail(output);
        Self {
            key: format!("check\n{name}\n{tail}"),
            what: format!("Check `{name}` failed twice in a row with the same output:\n{tail}"),
        }
    }

    /// A worker that crashed with this detail.
    fn crash(detail: &str) -> Self {
        Self {
            key: format!("crash\n{detail}"),
            what: format!("The worker crashed twice in a row with the same detail: {detail}"),
        }
    }
}

/// The answer of a person, or the lack of one.
enum Answer {
    /// No gate, or the gate failed: nobody said anything.
    NoGate,
    /// The first option: carry on.
    Continue,
    /// Anything else: stop, said by this person.
    Stop(String),
    Cancelled,
}

/// What a person said to a question with several options.
enum Chosen {
    /// No gate, or the gate failed: nobody said anything.
    NoGate,
    Cancelled,
    Picked { index: Option<usize>, by: String },
}


/// An attempt that was judged, and is to be judged again without starting a worker.
pub(crate) struct Rejudge {
    /// The attempt's number.
    pub attempt: u32,
    /// The worker's final message of that attempt.
    pub final_text: String,
}

/// How one attempt of a work phase ended.
enum AttemptEnd {
    Passed(String),
    Failed { reason: FailReason, why: String, evidence: Option<Evidence> },
    /// A check failed the same way it did before any work. The person decides what happens next.
    Repeat(Box<Repeat>),
    /// The worker ended before it produced anything: no tier is climbed, the person is asked once.
    NotStarted { reason: FailReason, line: String, runtime: Runtime },
    /// An attempt that was asked to resume the session of the one before it ended before it produced anything: the session
    /// is gone (`line` is why, as the program said it). The attempt is given back and starts again from the whole prompt.
    SessionGone { line: String },
    /// The workspace's git pointer was changed during the attempt: nothing was recorded, and the phase ends
    /// here. No later attempt runs on a workspace whose git folder is not the one it was made with.
    Refused { detail: String },
    Cancelled,
}

/// How a work phase ended after all its attempts.
enum WorkEnd {
    Passed { tier: Tier, text: String },
    Failed(FailReason),
}

/// How one round of reviewing ended.
enum ReviewEnd {
    Verdict(ReviewVerdict),
    Failed(FailReason),
}

/// What an attempt is asked to do.
struct Plan {
    attempt: u32,
    runtime: Runtime,
    tier: Tier,
    prompt: String,
    may_write: bool,
    /// The session to go on in (`resume_retry`); `None` starts a fresh one.
    resume: Option<String>,
}

/// What the attempt that ran last left behind, for `resume_retry`.
struct Prior {
    runtime: Runtime,
    model: String,
    session: Option<String>,
    /// Whether it produced anything: text, a tool call, a tool's result or tokens. A session with nothing in it is not gone on from.
    produced: bool,
}

/// State of one run in progress.
struct Run<'a> {
    parts: &'a EngineParts,
    spec: &'a MissionSpec,
    cancel: &'a CancelToken,
    sink: Arc<dyn EventSink>,
    run: RunId,
    ws: Workspace,
    tally: Tally,
    passed: HashSet<PhaseId>,
    /// Phases finished before an interruption; a resumed run does not touch them again.
    done: HashSet<PhaseId>,
    /// Phases started but never finished before an interruption.
    resume: HashMap<PhaseId, PhaseResume>,
    /// Final message of each phase that passed, in the order they passed.
    texts: Vec<(PhaseId, String)>,
    /// The tier each work phase last passed on.
    last_tier: HashMap<PhaseId, Tier>,
    attempt_numbers: HashMap<PhaseId, u32>,
    asks: u32,
    first_failure: Option<(PhaseId, FailReason)>,
    /// The budget in cents still in force (raised each time a person says keep going). Only
    /// used when the policy has a budget.
    limit_cents: u64,
    /// Who said stop at the budget: later phases stop at once instead of asking again.
    budget_stop: Option<String>,
    /// Said once that attempts with no known cost do not count toward the budget.
    unknown_cost_noted: bool,
    /// Where each work phase's checks stood before its first attempt, in check order. Filled by
    /// the baseline, or from the log of a run being resumed.
    baselines: HashMap<PhaseId, Vec<BaselineCheck>>,
    /// Checks a person agreed to do without, per phase, because they failed the same way before
    /// any work was done.
    set_aside: HashMap<PhaseId, Vec<SetAside>>,
    /// The commit the workspace is at: the base until a change is recorded, then that change's commit.
    head: String,
    /// The commit the workspace was at when each phase first started (`NK_PHASE_BASE`). A rework
    /// starts the phase again and keeps the first. A resumed run reads these from its log.
    phase_bases: HashMap<PhaseId, String>,
    /// Attempts a phase that rested had used, for the next `run_work` only (a resumed run asks the question
    /// it rested before, instead of starting with a fresh budget).
    resume_used: Option<u32>,
    /// An attempt that was judged and whose question (a check that fails the same way with or without the work) was left open
    /// when the run rested: after the person said `accept without it`, `run_work` judges it again on the other checks
    /// instead of starting another attempt, as it would have if the answer had come at once.
    rejudge: Option<Rejudge>,
    /// Set when the run stopped at a boundary because a rest was asked of its token
    /// (`CancelToken::rest`): the run is then left as it is, with no `RunFinished`, no
    /// `PhaseFinished` for the phase it was in, and its workspace not released, so that a later
    /// `Engine::resume` carries on with the step that was about to start.
    rested: bool,
    /// The rest was because the run asked a person (the gate answered "cancelled" while the token was not cancelled), not
    /// because a rest was asked at a boundary: the note the run writes says so.
    rested_on_a_question: bool,
    /// The runtime a person moved the rest of the run to (`use Claude workers for this run`): it wins over what a phase
    /// pins and over the policy's default. Read back from the log when a run is carried on.
    runtime_override: Option<Runtime>,
    /// Whether the worker of the attempt that ran last said or did anything (text, a tool call, a tool's result).
    spoke: bool,
    /// What the attempt that ran last left behind (taken by `run_work` after each attempt).
    last_attempt: Option<Prior>,
    /// Said once in the run that `resume_retry` is on and a Codex worker does not resume.
    codex_resume_noted: bool,
    /// The worker that runs the review phases, when it is another than `parts.worker` (see `Engine::with_review_worker`).
    review_worker: Option<Arc<dyn Worker>>,
    /// The open findings on record in this run, in the run's work and in code it did not change: those of all the
    /// reviews of a fix so far, in order, each text once. Read back from the log when a run is carried on.
    open_work: Vec<String>,
    open_elsewhere: Vec<String>,
    /// The review phases that recorded a finding in the run's work (the follow-up mission is made from the work they depend on).
    open_reviews: Vec<PhaseId>,
    /// The folder of the run's log, where the follow-up mission is written. `None` when it is not known.
    run_dir: Option<PathBuf>,
}

impl<'a> Run<'a> {
    /// A run at its very start: nothing passed, nothing asked.
    fn new(
        parts: &'a EngineParts,
        spec: &'a MissionSpec,
        cancel: &'a CancelToken,
        sink: Arc<dyn EventSink>,
        run: RunId,
        ws: Workspace,
        review_worker: Option<Arc<dyn Worker>>,
    ) -> Self {
        Self {
            parts,
            review_worker,
            spec,
            cancel,
            sink,
            run,
            head: ws.base_commit.clone(),
            phase_bases: HashMap::new(),
            ws,
            tally: Tally::default(),
            passed: HashSet::new(),
            done: HashSet::new(),
            resume: HashMap::new(),
            texts: Vec::new(),
            last_tier: HashMap::new(),
            attempt_numbers: HashMap::new(),
            asks: 0,
            first_failure: None,
            limit_cents: parts.policy.max_cost_cents.unwrap_or(0),
            budget_stop: None,
            unknown_cost_noted: false,
            baselines: HashMap::new(),
            set_aside: HashMap::new(),
            rested: false,
            rested_on_a_question: false,
            resume_used: None,
            rejudge: None,
            runtime_override: None,
            spoke: false,
            last_attempt: None,
            codex_resume_noted: false,
            open_work: Vec::new(),
            open_elsewhere: Vec::new(),
            open_reviews: Vec::new(),
            run_dir: None,
        }
    }

    /// The boundary before a step starts (a phase, the checks before any work, an attempt, a
    /// review round): true when a rest was asked of the run's token and the run was not
    /// cancelled. A cancel always wins over a rest. Once true the run unwinds to `conclude`,
    /// which leaves it resumable. Never called in the middle of an attempt or a check.
    fn rest_here(&mut self) -> bool {
        if self.cancel.is_rest_asked() && !self.cancel.is_cancelled() {
            self.rested = true;
        }
        self.rested
    }
}

/// Writes the end of a run. A run that ends as cancelled because somebody asked for it by name
/// (`CancelToken::cancel_by`) says who, once, just before its end.
fn finish_run(sink: &dyn EventSink, cancel: &CancelToken, outcome: &RunOutcome) -> Outcome<Event> {
    if matches!(outcome, RunOutcome::Cancelled)
        && let Some(by) = cancel.cancelled_by()
    {
        sink.emit(None, None, EventKind::CancelRequested { by: by.to_string() })?;
    }
    sink.emit(None, None, EventKind::RunFinished { outcome: outcome.clone() })
}

/// Makes the workspace and says so. `Ok(Err(outcome))` when it could not be made: the run has
/// then already been finished in the log. `Err` only when the log cannot be written.
fn prepare_workspace(
    parts: &EngineParts,
    sink: &dyn EventSink,
    run_id: &RunId,
    spec: &MissionSpec,
    cancel: &CancelToken,
) -> Outcome<Result<Workspace, RunOutcome>> {
    let ws = match parts.workspaces.prepare(run_id, spec) {
        Ok(ws) => ws,
        Err(fault) => {
            let outcome = if fault.kind == FaultKind::Cancelled {
                RunOutcome::Cancelled
            } else {
                error_note(sink, &format!("could not prepare the workspace: {fault}"))?;
                RunOutcome::Failed { phase: None, why: FailReason::Internal { detail: fault.message } }
            };
            finish_run(sink, cancel, &outcome)?;
            return Ok(Err(outcome));
        }
    };
    let ready =
        EventKind::WorkspaceReady { path: ws.path.clone(), branch: ws.branch.clone(), base_commit: ws.base_commit.clone() };
    if let Err(fault) = sink.emit(None, None, ready) {
        let _ = release_workspace(parts, &ws);
        return Err(fault);
    }
    Ok(Ok(ws))
}

/// Runs the phases, finishes the run in the log and releases the workspace. Returns how the
/// run ended and its tally. `Err` only when the log cannot be written.
fn conclude(mut run: Run<'_>) -> Outcome<(RunOutcome, Tally)> {
    let outcome = match run.execute() {
        Ok(outcome) => outcome,
        Err(fault) => {
            let _ = release_workspace(run.parts, &run.ws);
            return Err(fault);
        }
    };
    // A run that rested at a boundary is left exactly as it is: nothing is written that says it
    // finished, its workspace is not released, and a later resume starts with the step that was
    // about to start. The one line written says so (a note is not an end).
    // A stop that arrived after the run decided to rest and before the rest is written wins: the run ends
    // as cancelled, in the log, and the stopped task is closed as stopped.
    if run.rested && !run.cancel.is_cancelled() {
        // The words say why: because the run asked a person, or because a rest was asked at a boundary (the hold).
        let message = if run.rested_on_a_question { crate::REST_ASKED_NOTE } else { crate::REST_NOTE };
        run.emit(None, None, EventKind::Note { level: Level::Info, message: message.to_string() })?;
        // A stop that arrived while the note was written wins: the token is looked at once more, and the end is
        // written as cancelled after the note. Otherwise the run is left as it is.
        if !run.cancel.is_cancelled() {
            return Ok((RunOutcome::Cancelled, run.tally));
        }
    }
    // A mission with no repo keeps its folder; say where the files are, before the run ends so
    // that anyone following the log sees it.
    if is_plain_folder(&run.ws) {
        let message = format!(
            "this mission has no repository, so its workspace folder was kept: the files are in {}",
            run.ws.path.display()
        );
        run.emit(None, None, EventKind::Note { level: Level::Info, message })?;
    }
    // A run accepted with open findings in its work gets its follow-up mission written, before its end is.
    if matches!(outcome, RunOutcome::Accepted) {
        run.write_followup()?;
    }
    let finished = finish_run(run.sink.as_ref(), run.cancel, &outcome);
    // The branch stays; only the folder goes. A workspace that cannot be released
    // cleanly is left where it is for a person to look at, never discarded.
    let released = release_workspace(run.parts, &run.ws);
    finished?;
    if let Err(fault) = released {
        let message = format!("workspace {} was left in place: {fault}", run.ws.path.display());
        run.sink.emit(None, None, EventKind::Note { level: Level::Warn, message })?;
    }
    Ok((outcome, run.tally))
}

/// Runs a whole mission. `Err` only when the log cannot be written.
///
/// `given` is the id the caller chose for the run (core change 12); with none the engine makes one.
pub(crate) fn run_mission(engine: &Engine, spec: &MissionSpec, given: Option<&RunId>, cancel: &CancelToken) -> Outcome<RunSummary> {
    let parts = &engine.parts;
    let started = now_ms();
    let run_id = given.cloned().unwrap_or_else(|| engine.next_run_id());
    let (sink, log_path) = (parts.sinks)(&run_id)?;
    let ids = spec.phases.iter().map(|p| p.id.clone()).collect();
    sink.emit(
        None,
        None,
        EventKind::RunStarted { title: spec.title.clone(), repo: spec.repo.clone(), phases: ids, spec: spec.clone(), effort_recorded: true },
    )?;
    let summary = |outcome: RunOutcome, tally: &Tally| RunSummary {
        run: run_id.clone(),
        outcome,
        duration_ms: now_ms().saturating_sub(started),
        cost_usd: tally.cost(),
        attempts: tally.attempts,
        log_path: log_path.clone(),
    };

    if cancel.is_cancelled() {
        finish_run(sink.as_ref(), cancel, &RunOutcome::Cancelled)?;
        return Ok(summary(RunOutcome::Cancelled, &Tally::default()));
    }
    let ws = match prepare_workspace(parts, sink.as_ref(), &run_id, spec, cancel)? {
        Ok(ws) => ws,
        Err(outcome) => return Ok(summary(outcome, &Tally::default())),
    };
    // A run that uses any cost switch says which, once, so that a later `nk resume` can tell when it is given others.
    if let Some(message) = crate::switches::start_note(&parts.policy.cost) {
        sink.emit(None, None, EventKind::Note { level: Level::Info, message })?;
    }
    let mut run = Run::new(parts, spec, cancel, sink, run_id.clone(), ws, engine.review_worker.clone());
    run.run_dir = log_path.parent().map(Path::to_path_buf);
    let (outcome, tally) = conclude(run)?;
    Ok(summary(outcome, &tally))
}

/// Carries on a run whose process died. See `Engine::resume`.
pub(crate) fn resume_mission(
    engine: &Engine,
    events: &[Event],
    sink: Arc<dyn EventSink>,
    log_path: PathBuf,
    cancel: &CancelToken,
) -> Outcome<RunSummary> {
    let parts = &engine.parts;
    let began = now_ms();
    let Restored {
        spec,
        run: run_id,
        workspace,
        first_at,
        last_at,
        tally,
        passed,
        done,
        texts,
        last_tier,
        attempt_numbers,
        asks,
        first_failure,
        open,
        baselines,
        head,
        phase_bases,
        budget_raises,
        set_aside,
        runtime_switch,
        open_work,
        open_elsewhere,
        open_reviews,
    } = restore(events, parts.policy.max_attempts)?;
    // The words say what happened: a log that ends with a rest note is a run that rested ("resumed after a rest", at `Info`: every
    // answered question is one); anything else was interrupted, a bare unanswered question included (a terminal run killed at its
    // prompt, a loop killed between the put and the note), and the person is told ("resumed after interruption", at `Warn`). The
    // RULES are another matter: a log that ends with an unanswered question is carried on by the rules of a rest (`rested_log`).
    let rested = crate::resume::ends_with_a_rest_note(events);
    let resumed = if rested { "resumed after a rest" } else { "resumed after interruption" };
    let level = if rested { Level::Info } else { Level::Warn };
    sink.emit(None, None, EventKind::Note { level, message: resumed.to_string() })?;
    // The cost switches given now are used, whatever the run started with; when they differ, one line says so.
    if let Some(message) = crate::switches::changed_note(events, &parts.policy.cost) {
        sink.emit(None, None, EventKind::Note { level: Level::Warn, message })?;
    }

    // Time already spent counts, the time the run sat dead does not.
    let before_ms = last_at.saturating_sub(first_at);
    let summary = |outcome: RunOutcome, tally: &Tally| RunSummary {
        run: run_id.clone(),
        outcome,
        duration_ms: before_ms + now_ms().saturating_sub(began),
        cost_usd: tally.cost(),
        attempts: tally.attempts,
        log_path: log_path.clone(),
    };

    let ws = match workspace {
        Some(ws) if ws.path.is_dir() => ws,
        // Stopped while its process was down: it ends as cancelled whatever became of its
        // workspace, and none is made for it now. (With its workspace still there it goes the
        // usual way: nothing is run, the run ends as cancelled and the workspace is released.)
        _ if cancel.is_cancelled() => {
            finish_run(sink.as_ref(), cancel, &RunOutcome::Cancelled)?;
            return Ok(summary(RunOutcome::Cancelled, &tally));
        }
        Some(ws) => {
            let detail = format!("the workspace {} no longer exists, so the run cannot be resumed", ws.path.display());
            error_note(sink.as_ref(), &detail)?;
            let outcome = RunOutcome::Failed { phase: None, why: FailReason::Internal { detail } };
            sink.emit(None, None, EventKind::RunFinished { outcome: outcome.clone() })?;
            return Ok(summary(outcome, &tally));
        }
        // It died before the workspace was ready, so make it now, as a new run would.
        None => match prepare_workspace(parts, sink.as_ref(), &run_id, &spec, cancel)? {
            Ok(ws) => ws,
            Err(outcome) => return Ok(summary(outcome, &tally)),
        },
    };

    let mut run = Run::new(parts, &spec, cancel, sink.clone(), run_id.clone(), ws, engine.review_worker.clone());
    run.tally = tally;
    run.passed = passed;
    run.done = done;
    run.texts = texts;
    run.last_tier = last_tier;
    run.attempt_numbers = attempt_numbers;
    run.asks = asks;
    run.first_failure = first_failure;
    run.resume = open;
    run.baselines = baselines;
    // The open findings already on record, and where the follow-up mission is written.
    run.open_work = open_work;
    run.open_elsewhere = open_elsewhere;
    run.open_reviews = open_reviews;
    run.run_dir = log_path.parent().map(Path::to_path_buf);
    // A check a person agreed to do without stays set aside for its phase, as it was.
    for (phase, check, by) in set_aside {
        run.set_aside.entry(phase).or_default().push(SetAside { check, by });
    }
    // The text of a phase that passed without a check carries the note that says so, as it did live: a reviewer and the later
    // phases read it. `restore` gives back the worker's raw final message, so the note is put back here.
    let judged_without: Vec<PhaseId> = run.set_aside.keys().cloned().collect();
    for phase in judged_without {
        if let Some(at) = run.texts.iter().position(|(id, _)| *id == phase) {
            let text = run.texts[at].1.clone();
            run.texts[at].1 = run.with_set_aside(&phase, text);
        }
    }
    // Where each phase started is read from the log, not worked out again from this run's memory.
    // (A log with no `WorkspaceReady` has no head: the workspace made just now starts at its base.)
    if !head.is_empty() {
        run.head = head;
    }
    run.phase_bases = phase_bases;
    // Where a person moved the rest of the run stays: the answer is in the log.
    run.runtime_override = runtime_switch;
    // A budget a person raised stays raised: each `keep going` in the log raised it by the policy's amount.
    if let Some(original) = parts.policy.max_cost_cents {
        run.limit_cents += u64::from(budget_raises) * original.max(1);
    }
    // The commit of a change is made before `ChangeRecorded` is written: if that write failed, the log's head is one
    // behind and the work is already committed, so nothing is "found after the interruption". Ask the workspace.
    // This is written down and done before any phase starts.
    match head::reconcile(&run.ws.path, &run.head) {
        head::Head::AsLogged => {}
        head::Head::Descends(actual) => {
            let message = format!(
                "the workspace's own HEAD ({actual}) is ahead of the last change the log recorded ({}): a change was committed whose record did not reach the log, so the workspace's own HEAD is taken as where the workspace is",
                run.head
            );
            run.emit(None, None, EventKind::Note { level: Level::Warn, message })?;
            run.head = actual;
        }
        // The worker rewrote the workspace's git pointer while the run was down: the run ends here, with nothing run in
        // whatever repository the pointer names, and nothing recorded.
        head::Head::Refused(refusal) => {
            let detail = format!("the run cannot be carried on: {refusal}");
            error_note(sink.as_ref(), &detail)?;
            let outcome = RunOutcome::Failed { phase: None, why: FailReason::Internal { detail } };
            finish_run(sink.as_ref(), cancel, &outcome)?;
            return Ok(summary(outcome, &run.tally));
        }
        head::Head::Elsewhere(actual) => {
            let message = format!(
                "the workspace's own HEAD ({actual}) is not the last change the log recorded ({}) and does not descend from it, so the log's head stands",
                run.head
            );
            run.emit(None, None, EventKind::Note { level: Level::Warn, message })?;
        }
    }
    let (outcome, tally) = conclude(run)?;
    Ok(summary(outcome, &tally))
}

fn error_note(sink: &dyn EventSink, message: &str) -> Outcome<()> {
    sink.emit(None, None, EventKind::Note { level: Level::Error, message: message.to_string() }).map(|_| ())
}

impl Run<'_> {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<()> {
        self.sink.emit(phase, attempt, kind).map(|_| ())
    }

    fn note(&self, phase: &PhaseId, level: Level, message: String) -> Outcome<()> {
        self.emit(Some(phase), None, EventKind::Note { level, message })
    }

    fn next_attempt(&mut self, phase: &PhaseId) -> u32 {
        let n = self.attempt_numbers.entry(phase.clone()).or_insert(0);
        *n += 1;
        *n
    }

    /// Runs every phase in order and says how the run ended.
    fn execute(&mut self) -> Outcome<RunOutcome> {
        let spec = self.spec;
        for phase in &spec.phases {
            if self.cancel.is_cancelled() {
                return Ok(RunOutcome::Cancelled);
            }
            // A resumed run leaves finished phases alone, whatever their result was.
            if self.done.contains(&phase.id) {
                continue;
            }
            let resume = self.resume.remove(&phase.id);
            if let Some(dep) = phase.depends.iter().find(|d| !self.passed.contains(*d)) {
                let why = FailReason::DependencyFailed { phase: dep.clone() };
                if resume.is_some() {
                    // It had already started, so it finishes as failed instead of being skipped.
                    self.finish_phase(&phase.id, &PhaseOutcome::Failed { why })?;
                } else {
                    self.emit(Some(&phase.id), None, EventKind::PhaseSkipped { why })?;
                }
                continue;
            }
            // The boundary before a phase starts (or before a phase left open is carried on).
            if self.rest_here() {
                return Ok(RunOutcome::Cancelled);
            }
            if resume.is_none() {
                // Where the workspace is as the phase starts: what its checks mean by `NK_PHASE_BASE`.
                self.phase_bases.entry(phase.id.clone()).or_insert_with(|| self.head.clone());
                self.emit(Some(&phase.id), None, EventKind::PhaseStarted { kind: phase.kind })?;
            }
            let outcome = match (phase.kind, resume) {
                (PhaseKind::Work, None) => self.work_phase(phase)?,
                (PhaseKind::Work, Some(r)) => self.resume_work(phase, r)?,
                (PhaseKind::Review, None) => self.review_phase(phase, None, 0, None)?,
                (PhaseKind::Review, Some(r)) => self.resume_review(phase, r)?,
            };
            // A phase that stopped at a rest boundary is not finished: it stays open in the log.
            if self.rested {
                return Ok(RunOutcome::Cancelled);
            }
            self.finish_phase(&phase.id, &outcome)?;
            if outcome == (PhaseOutcome::Failed { why: FailReason::Cancelled }) {
                return Ok(RunOutcome::Cancelled);
            }
        }
        Ok(match self.first_failure.take() {
            Some((phase, why)) => RunOutcome::Failed { phase: Some(phase), why },
            None => RunOutcome::Accepted,
        })
    }

    /// Emits `PhaseFinished` and remembers the result.
    fn finish_phase(&mut self, id: &PhaseId, outcome: &PhaseOutcome) -> Outcome<()> {
        self.emit(Some(id), None, EventKind::PhaseFinished { outcome: outcome.clone() })?;
        match outcome {
            PhaseOutcome::Passed => {
                self.passed.insert(id.clone());
            }
            PhaseOutcome::Failed { why } => {
                self.passed.remove(id);
                if self.first_failure.is_none() && *why != FailReason::Cancelled {
                    self.first_failure = Some((id.clone(), why.clone()));
                }
            }
        }
        Ok(())
    }

    fn set_text(&mut self, id: &PhaseId, text: String) {
        upsert_text(&mut self.texts, id, text);
    }

    /// The final messages of every phase `phase` builds on, in the order they passed.
    fn earlier_for(&self, phase: &PhaseSpec) -> Vec<(PhaseId, String)> {
        let mut needed: HashSet<&PhaseId> = phase.depends.iter().collect();
        for earlier in self.spec.phases.iter().rev() {
            if needed.contains(&earlier.id) {
                needed.extend(earlier.depends.iter());
            }
        }
        self.texts.iter().filter(|(id, _)| needed.contains(id)).cloned().collect()
    }

    /// The prompt for one attempt. `baseline` is where the phase's checks stood before any work,
    /// for the phase's first attempt only; a review is told which of the work it depends on was
    /// accepted without evidence, and whether it may run things.
    fn prompt(&self, phase: &PhaseSpec, last_failure: Option<&str>, blockers: &[String], baseline: &[BaselineCheck]) -> String {
        self.prompt_with(phase, last_failure, blockers, baseline, None)
    }

    /// [`Run::prompt`], and for a review that follows a send-back under `later-reviews fix`, the prompt of a review of the fix.
    fn prompt_with(&self, phase: &PhaseSpec, last_failure: Option<&str>, blockers: &[String], baseline: &[BaselineCheck], later: Option<&Later>) -> String {
        let persona = phase.persona.as_deref().and_then(|name| (self.parts.personas)(name));
        let earlier = self.earlier_for(phase);
        let unevidenced = if phase.kind == PhaseKind::Review { self.unevidenced_dependencies(phase) } else { Vec::new() };
        let review_rules = if phase.kind == PhaseKind::Review { crate::head::review_rules_at(&self.ws.path, &self.ws.base_commit) } else { None };
        let input = PromptInput {
            mission_title: &self.spec.title,
            phase,
            persona: persona.as_deref(),
            earlier: &earlier,
            last_failure,
            blockers,
            base_commit: &self.ws.base_commit,
            workdir: &self.ws.path,
            baseline,
            unevidenced: &unevidenced,
            review_rules: review_rules.as_deref(),
        };
        let (access, phase_base, cost) = (self.parts.policy.review_access, self.phase_base(&phase.id), &self.parts.policy.cost);
        match later {
            Some(later) => {
                let on_record = LaterInput {
                    sent_back: &later.sent_back,
                    fix_base: &later.fix_base,
                    open_in_work: &self.open_work,
                    open_elsewhere: &self.open_elsewhere,
                    warnings: &later.warnings,
                };
                build_later_review_prompt(&input, access, phase_base, cost, &on_record)
            }
            None => build_prompt_with_costs(&input, access, phase_base, cost),
        }
    }

    /// The prompt of a retry that goes on in a session: the failure, the acceptance checks and the standing rules.
    fn resume_prompt(&self, phase: &PhaseSpec, failure: &str) -> String {
        let input = PromptInput {
            mission_title: &self.spec.title,
            phase,
            persona: None,
            earlier: &[],
            last_failure: None,
            blockers: &[],
            base_commit: &self.ws.base_commit,
            workdir: &self.ws.path,
            baseline: &[],
            unevidenced: &[],
            review_rules: None,
        };
        build_retry_prompt(&input, self.parts.policy.review_access, self.phase_base(&phase.id), &self.parts.policy.cost, failure)
    }

    /// The session a retry goes on in: the one the attempt before it left, when `resume_retry` is on, that attempt produced
    /// something and left a session id, and this attempt is by Claude on the same model as that one. (Claude only: what
    /// `codex exec resume` does with a session that is gone has not been seen, so a Codex retry never resumes.)
    fn session_to_resume(&self, prior: Option<&Prior>, runtime: Runtime, tier: Tier) -> Option<String> {
        if !self.parts.policy.cost.resume_retry || runtime != Runtime::Claude {
            return None;
        }
        let prior = prior.filter(|p| p.produced && p.runtime == runtime && p.model == self.parts.policy.model(runtime, tier))?;
        prior.session.clone()
    }

    /// The commit the workspace was at when `phase` first started (`NK_PHASE_BASE`): the mission's
    /// base when it is not known, which is the case only for a phase that has not started.
    fn phase_base(&self, phase: &PhaseId) -> &str {
        self.phase_bases.get(phase).map_or(self.ws.base_commit.as_str(), String::as_str)
    }

    fn start_tier(&self, phase: &PhaseSpec) -> Tier {
        phase.tier.unwrap_or(self.parts.policy.default_tier)
    }

    // ------------------------------------------------------------ the worker

    /// Runs the worker once, with `AttemptStarted` and `AttemptFinished` around it. A
    /// fault from the worker becomes a note and a crashed result, never an error.
    fn run_worker(&mut self, phase: &PhaseSpec, plan: Plan) -> Outcome<AttemptResult> {
        let policy = &self.parts.policy;
        let model = policy.model(plan.runtime, plan.tier);
        let id = &phase.id;
        let effort = crate::switches::effort_of(&policy.cost, phase.kind, plan.runtime, self.review_worker.is_some());
        let started = EventKind::AttemptStarted { runtime: plan.runtime, model: model.clone(), tier: plan.tier, effort };
        self.emit(Some(id), Some(plan.attempt), started)?;
        let request = WorkRequest {
            run: self.run.clone(),
            phase: id.clone(),
            attempt: plan.attempt,
            workdir: self.ws.path.clone(),
            prompt: plan.prompt,
            runtime: plan.runtime,
            model,
            tier: plan.tier,
            timeout: Duration::from_secs(phase.timeout_secs.unwrap_or(policy.phase_timeout_secs)),
            may_write: plan.may_write,
            resume_session: plan.resume,
            skills: phase.skills.clone(),
        };
        let watched = Watched { inner: self.sink.as_ref(), spoke: std::sync::atomic::AtomicBool::new(false) };
        let worker = match (&self.review_worker, phase.kind) {
            (Some(reviewer), PhaseKind::Review) => reviewer,
            _ => &self.parts.worker,
        };
        let ran = worker.run(&request, &watched, self.cancel);
        self.spoke = watched.spoke.load(std::sync::atomic::Ordering::SeqCst);
        let result = match ran {
            Ok(result) => result,
            Err(fault) => {
                self.note(id, Level::Error, format!("the worker failed to run: {fault}"))?;
                let exit = if fault.kind == FaultKind::Cancelled {
                    WorkerExit::Cancelled
                } else {
                    WorkerExit::Crashed { exit_code: None, detail: fault.message }
                };
                AttemptResult { exit, usage: Usage::default(), session: None, final_text: String::new() }
            }
        };
        self.tally.add(&result.usage);
        let used = &result.usage;
        let produced = self.spoke
            || !result.final_text.trim().is_empty()
            || used.input_tokens + used.output_tokens + used.cache_read_tokens + used.cache_write_tokens > 0;
        self.last_attempt = Some(Prior { runtime: plan.runtime, model: request.model.clone(), session: result.session.clone(), produced });
        self.emit(Some(id), Some(plan.attempt), EventKind::AttemptFinished { result: result.clone() })?;
        if self.parts.policy.max_cost_cents.is_some() && result.usage.cost_usd.is_none() && !self.unknown_cost_noted {
            self.unknown_cost_noted = true;
            let message = "an attempt reported no cost; attempts with no known cost do not count toward the budget";
            self.note(id, Level::Warn, message.to_string())?;
        }
        Ok(result)
    }

    /// Why a worker run that did not complete counts as failed, or `None` if it completed.
    fn worker_failure(exit: &WorkerExit) -> Option<(FailReason, String)> {
        match exit {
            WorkerExit::Completed => None,
            WorkerExit::TimedOut => Some((FailReason::TimedOut, "The worker ran out of time.".to_string())),
            WorkerExit::Cancelled => Some((FailReason::Cancelled, "The run was cancelled.".to_string())),
            WorkerExit::Crashed { exit_code, detail } => {
                let code = exit_code.map(|c| format!(" (exit {c})")).unwrap_or_default();
                let why = format!("The worker crashed{code}: {detail}");
                Some((FailReason::WorkerFailed { detail: detail.clone() }, why))
            }
        }
    }

    // ------------------------------------------------------------ the budget

    /// Money known to be spent so far, in whole cents (rounded down). Attempts with no known
    /// cost add nothing.
    fn spent_cents(&self) -> u64 {
        (self.tally.total * 100.0).floor().max(0.0) as u64
    }

    /// Run before every attempt, work or review. `None` means go ahead. `Some(reason)` fails
    /// the phase: `OverBudget` when the known cost has reached the limit and no one can be
    /// asked, `Rejected` when a person said stop (and then every later phase stops too, without
    /// being asked again), `Cancelled` when the run was cancelled while asking. When a person
    /// says keep going, the limit goes up by its original amount and the check runs again.
    fn check_budget(&mut self, phase: &PhaseId) -> Outcome<Option<FailReason>> {
        let Some(original) = self.parts.policy.max_cost_cents else { return Ok(None) };
        loop {
            let (limit, spent) = (self.limit_cents, self.spent_cents());
            if spent < limit {
                return Ok(None);
            }
            if let Some(by) = &self.budget_stop {
                return Ok(Some(FailReason::Rejected { by: by.clone() }));
            }
            let title = budget_title(phase);
            let detail = format!(
                "{} is spent of the {} budget (only attempts with a known cost are counted).",
                dollars(spent),
                dollars(limit)
            );
            match self.ask(phase, title, detail, KEEP_GOING)? {
                Answer::Continue => self.limit_cents = limit + original.max(1),
                Answer::Stop(by) => {
                    self.budget_stop = Some(by.clone());
                    return Ok(Some(FailReason::Rejected { by }));
                }
                Answer::Cancelled => return Ok(Some(FailReason::Cancelled)),
                Answer::NoGate => {
                    return Ok(Some(FailReason::OverBudget { limit_cents: limit, spent_cents: spent }));
                }
            }
        }
    }

    // ------------------------------------------------------------ people

    /// Puts a question with the options `[go_on, "stop"]` to the gate, if there is one.
    fn ask(&mut self, phase: &PhaseId, title: String, detail: String, go_on: &str) -> Outcome<Answer> {
        Ok(match self.ask_among(phase, title, detail, &[go_on, STOP])? {
            Chosen::NoGate => Answer::NoGate,
            Chosen::Cancelled => Answer::Cancelled,
            Chosen::Picked { index: Some(0), .. } => Answer::Continue,
            Chosen::Picked { by, .. } => Answer::Stop(by),
        })
    }

    /// Puts a question with the given options to the gate, if there is one. `index` is the
    /// option the answer matched (ignoring case), or `None` for free text.
    fn ask_among(&mut self, phase: &PhaseId, title: String, detail: String, options: &[&str]) -> Outcome<Chosen> {
        let Some(gate) = self.parts.gate.clone() else { return Ok(Chosen::NoGate) };
        // A question to a person is a step: not asked while a rest is asked of the run. The run rests here
        // and asks it again when it is carried on.
        if self.rest_here() {
            return Ok(Chosen::Cancelled);
        }
        self.asks += 1;
        let ask = HumanAsk {
            ask_id: format!("ask-{}", self.asks),
            title,
            detail,
            options: options.iter().map(|o| o.to_string()).collect(),
        };
        self.emit(Some(phase), None, EventKind::HumanAsked { ask: ask.clone() })?;
        let answer = match gate.ask(&self.run, &ask, self.cancel) {
            Ok(answer) => answer,
            // A gate that does not wait asks the token to rest and answers "cancelled": the question stays open in
            // the log and the run is left at rest (core change 13). A real cancel still wins: `rest_here` says no.
            // The gate's answer decides, not the token's rest bit (which the hold's watcher can take back): a gate that
            // answers "cancelled" while the token is not cancelled has put the question to Nanika and left the run at rest.
            Err(fault) if fault.kind == FaultKind::Cancelled => {
                if !self.cancel.is_cancelled() {
                    self.rested = true;
                    self.rested_on_a_question = true;
                }
                return Ok(Chosen::Cancelled);
            }
            Err(fault) => {
                self.note(phase, Level::Error, format!("the question could not be put to a person: {fault}"))?;
                return Ok(Chosen::NoGate);
            }
        };
        if answer.ask_id != ask.ask_id {
            let message = format!("an answer to {} arrived for {}; ignored", answer.ask_id, ask.ask_id);
            self.note(phase, Level::Error, message)?;
            return Ok(Chosen::NoGate);
        }
        self.emit(Some(phase), None, EventKind::HumanAnswered { answer: answer.clone() })?;
        if self.cancel.is_cancelled() {
            return Ok(Chosen::Cancelled);
        }
        let said = answer.answer.trim();
        let index = options.iter().position(|o| said.eq_ignore_ascii_case(o));
        // The answer is recorded and is applied by the caller (the phase accepted without the check, the
        // attempts given, the budget raised); the run rests at the next boundary, before anything starts.
        // The rest is never taken inside the asking: a recorded answer that was not applied would be lost.
        Ok(Chosen::Picked { index, by: answer.by })
    }

    // ------------------------------------------------------------ work phases

    fn work_phase(&mut self, phase: &PhaseSpec) -> Outcome<PhaseOutcome> {
        if phase.checks.is_empty() && !self.spec.allow_unchecked {
            let message = "a work phase has no checks and the mission does not allow that".to_string();
            self.note(&phase.id, Level::Error, message)?;
            return Ok(PhaseOutcome::Failed { why: FailReason::Unchecked });
        }
        let start = self.start_tier(phase);
        // Where the checks stand before any work; under `Require` it can end the phase here.
        if let Some(end) = self.baseline_step(phase)? {
            return Ok(end);
        }
        let outcome = self.finish_work(phase, start, &[], None, true)?;
        self.warn_if_unevidenced(phase, &outcome)?;
        Ok(outcome)
    }

    /// Runs a work phase (or a rework of one) and turns the result into an outcome. `note`
    /// is shown to the first attempt as what went before (an interruption, say).
    /// `show_baseline` is true only for the phase's very first attempt, which is told where the
    /// checks stood before any work (when a baseline was taken); never for a rework.
    fn finish_work(
        &mut self,
        phase: &PhaseSpec,
        start: Tier,
        blockers: &[String],
        note: Option<String>,
        show_baseline: bool,
    ) -> Outcome<PhaseOutcome> {
        Ok(match self.run_work(phase, start, blockers, note, show_baseline)? {
            WorkEnd::Passed { tier, text } => {
                self.last_tier.insert(phase.id.clone(), tier);
                self.set_text(&phase.id, text);
                PhaseOutcome::Passed
            }
            WorkEnd::Failed(why) => PhaseOutcome::Failed { why },
        })
    }

    /// Attempts a work phase until it passes, runs out of attempts, or is stopped. Each
    /// failed attempt moves one tier up and tells the next what failed.
    ///
    /// An attempt that fails for exactly the same reason as the attempt before it in this run
    /// of the phase (the same check with the same output, or the same crash) does not get a
    /// stronger model tried on it: nothing a model does could change a check that is broken or
    /// a task that is impossible. A person is asked, or without one the phase fails at once.
    /// The comparison never spans phases or reworks, never covers the first attempt, and a
    /// timeout never counts as the same.
    fn run_work(
        &mut self,
        phase: &PhaseSpec,
        start: Tier,
        blockers: &[String],
        note: Option<String>,
        show_baseline: bool,
    ) -> Outcome<WorkEnd> {
        let budget = phase.max_attempts.unwrap_or(self.parts.policy.max_attempts).max(1);
        let (mut tier, mut used) = (start, self.resume_used.take().unwrap_or(0));
        let mut carried = self.rejudge.take();
        let mut last: Option<(FailReason, String)> =
            note.map(|text| (FailReason::Internal { detail: "interrupted".to_string() }, text));
        let mut previous: Option<Evidence> = None;
        let mut tell_baseline = show_baseline;
        // What the attempt before this one left behind, and whether the next one must start fresh whatever it left (its session was gone).
        self.last_attempt = None;
        let (mut prior, mut fresh_next): (Option<Prior>, bool) = (None, false);
        // Whether the attempt that ran last was told the baseline: an attempt that could not start is run again with it.
        let mut told_before = show_baseline;
        loop {
            if self.cancel.is_cancelled() {
                return Ok(WorkEnd::Failed(FailReason::Cancelled));
            }
            // An attempt whose question was left open when the run rested, and was answered `accept without it`, is
            // judged again on the other checks: no worker, no new attempt, as if the answer had come at once.
            let mut ended = if let Some(judged) = carried.take() {
                let ended = self.run_checks(phase, judged.attempt, judged.final_text)?;
                self.discard_after_checks(phase, judged.attempt, ended)?
            } else {
                if used >= budget {
                    let (reason, why) = last
                        .clone()
                        .unwrap_or_else(|| (FailReason::Internal { detail: "no attempt ran".to_string() }, String::new()));
                    let title = out_of_attempts_title(&phase.id);
                    let detail = format!("{used} attempts failed. The last one: {why}");
                    match self.ask(&phase.id, title, detail, TRY_AGAIN)? {
                        Answer::Continue => used = 0,
                        Answer::Stop(by) => return Ok(WorkEnd::Failed(FailReason::Rejected { by })),
                        Answer::Cancelled => return Ok(WorkEnd::Failed(FailReason::Cancelled)),
                        Answer::NoGate => return Ok(WorkEnd::Failed(reason)),
                    }
                    continue;
                }
                if let Some(reason) = self.check_budget(&phase.id)? {
                    return Ok(WorkEnd::Failed(reason));
                }
                // The boundary before an attempt (after any question about the budget was answered).
                if self.rest_here() {
                    return Ok(WorkEnd::Failed(FailReason::Cancelled));
                }
                used += 1;
                let attempt = self.next_attempt(&phase.id);
                // Only the first attempt is told where the checks stood; later ones keep "What failed
                // last time" as it is.
                let told = if tell_baseline { self.baseline_for_prompt(phase) } else { Vec::new() };
                told_before = tell_baseline;
                tell_baseline = false;
                let runtime = self.runtime_of(phase);
                // A retry by the same runtime on the same model goes on in the session of the attempt before it
                // (`resume_retry`) and is told only what is new; anything else starts fresh from the whole prompt.
                let resume = if fresh_next { None } else { self.session_to_resume(prior.as_ref(), runtime, tier) };
                fresh_next = false;
                if self.parts.policy.cost.resume_retry && runtime == Runtime::Codex && prior.is_some() && !self.codex_resume_noted {
                    self.codex_resume_noted = true;
                    self.note(&phase.id, Level::Info, "resume-retry is on; a Codex worker does not resume".to_string())?;
                }
                let prompt = match (&resume, &last) {
                    (Some(_), Some((_, why))) => self.resume_prompt(phase, why),
                    _ => self.prompt(phase, last.as_ref().map(|(_, why)| why.as_str()), blockers, &told),
                };
                let plan = Plan { attempt, runtime, tier, prompt, may_write: true, resume };
                let ended = self.work_attempt(phase, plan)?;
                prior = self.last_attempt.take();
                ended
            };
            // A check that fails the same way it did before any work is not the work's fault:
            // a person decides at once, and no stronger model is tried first.
            let mut asked_to_retry = false;
            while let AttemptEnd::Repeat(repeat) = ended {
                match self.settle_repeat(phase, *repeat)? {
                    Repeated::Go(next) => ended = next,
                    Repeated::Again(next) => {
                        ended = next;
                        asked_to_retry = true;
                    }
                    Repeated::End(reason) => return Ok(WorkEnd::Failed(reason)),
                }
            }
            if asked_to_retry {
                // The person asked for another attempt, so one is available whatever was used.
                used = used.min(budget - 1);
            }
            match ended {
                AttemptEnd::Passed(text) => {
                    let text = self.with_set_aside(&phase.id, text);
                    return Ok(WorkEnd::Passed { tier, text });
                }
                AttemptEnd::Cancelled => return Ok(WorkEnd::Failed(FailReason::Cancelled)),
                // The workspace's git pointer was changed: not retried, on any tier, on the same workspace.
                AttemptEnd::Refused { detail } => return Ok(WorkEnd::Failed(FailReason::Internal { detail })),
                // The worker did not start: no tier is climbed and the attempt is given back. A person is asked once.
                AttemptEnd::NotStarted { reason, line, runtime } => match self.ask_not_started(&phase.id, runtime, &line)? {
                    NotStartedAnswer::Go => {
                        used = used.saturating_sub(1);
                        tell_baseline = told_before;
                        continue;
                    }
                    // Nobody to ask: the phase ends here with the worker's own failure. (The log already says, in the
                    // error note of the attempt, that the worker failed to run.)
                    NotStartedAnswer::NoGate => return Ok(WorkEnd::Failed(reason)),
                    NotStartedAnswer::End(why) => return Ok(WorkEnd::Failed(why)),
                },
                // The session that was to be resumed is gone: say so, give the attempt back, and start again from the whole
                // prompt on the same tier. Nobody is asked: nothing is wrong with the runtime.
                AttemptEnd::SessionGone { line } => {
                    let message = format!("the session of the attempt before could not be resumed ({line}); this attempt starts again from the whole prompt");
                    self.note(&phase.id, Level::Warn, message)?;
                    used = used.saturating_sub(1);
                    tell_baseline = told_before;
                    fresh_next = true;
                    continue;
                }
                // Every repeat was settled above; this only keeps the match complete.
                AttemptEnd::Repeat(r) => {
                    let (reason, why) = (r.reason, r.why);
                    last = Some((reason.clone(), why));
                    tier = tier.next();
                    previous = None;
                }
                AttemptEnd::Failed { reason, why, evidence } => {
                    let same = matches!((&previous, &evidence), (Some(p), Some(c)) if p.key == c.key);
                    last = Some((reason.clone(), why));
                    tier = tier.next();
                    if !same {
                        previous = evidence;
                        continue;
                    }
                    let what = evidence.map(|e| e.what).unwrap_or_default();
                    let title = same_twice_title(&phase.id);
                    match self.ask(&phase.id, title, what.clone(), TRY_AGAIN)? {
                        // One more attempt at the next tier, and the comparison starts fresh.
                        Answer::Continue => {
                            previous = None;
                            used = used.min(budget - 1);
                        }
                        Answer::Stop(by) => return Ok(WorkEnd::Failed(FailReason::Rejected { by })),
                        Answer::Cancelled => return Ok(WorkEnd::Failed(FailReason::Cancelled)),
                        Answer::NoGate => {
                            let message = format!(
                                "stopped early because the failure repeated exactly, so more attempts would not help. {what}"
                            );
                            self.note(&phase.id, Level::Warn, message)?;
                            return Ok(WorkEnd::Failed(reason));
                        }
                    }
                }
            }
        }
    }

    /// One attempt: the worker, then the commit, then every check in order, then the clean-up
    /// of what the checks left behind.
    fn work_attempt(&mut self, phase: &PhaseSpec, plan: Plan) -> Outcome<AttemptEnd> {
        let attempt = plan.attempt;
        let runtime = plan.runtime;
        let resumed = plan.resume.is_some();
        let id = &phase.id;
        let result = self.run_worker(phase, plan)?;

        // Record whatever the worker left, even after a crash, so the branch shows what
        // was tried and the workspace never holds uncommitted work.
        let message = format!("nk {}: {} attempt {attempt}", self.run, id);
        let mut record_failure = None;
        // Whether the attempt changed a file in the workspace: a worker that did started, whatever its result says.
        let mut left_changes = false;
        match self.parts.workspaces.record(&self.ws, &message) {
            Ok(Some(change)) => {
                left_changes = true;
                self.head = change.commit.clone();
                let kind = EventKind::ChangeRecorded {
                    commit: change.commit,
                    files_changed: change.files_changed,
                    insertions: change.insertions,
                    deletions: change.deletions,
                };
                self.emit(Some(id), Some(attempt), kind)?;
            }
            Ok(None) => {}
            Err(fault) => {
                self.note(id, Level::Error, format!("could not record the change: {fault}"))?;
                // A pointer the worker changed ends the phase whatever else the attempt did, and is not tried again.
                if pointer_refused(&fault.message) {
                    return Ok(AttemptEnd::Refused { detail: fault.message });
                }
                record_failure = Some(fault.message);
            }
        }

        if let Some((reason, why)) = Self::worker_failure(&result.exit) {
            if reason == FailReason::Cancelled {
                return Ok(AttemptEnd::Cancelled);
            }
            // A worker that produced nothing could not start: that is the runtime's fault, and no stronger model fixes it.
            if !left_changes && self.started_nothing(&result) {
                let line = first_line(crash_detail(&result.exit));
                if resumed {
                    // Only the program's own words say the session is gone; anything else that starts nothing is the
                    // case (not signed in, a usage limit), with a note of its own.
                    if session_is_gone(crash_detail(&result.exit)) {
                        return Ok(AttemptEnd::SessionGone { line });
                    }
                    let message = format!("the attempt that was to go on in the session of the attempt before ended before it produced anything, and not because that session was gone: {line}");
                    self.note(id, Level::Warn, message)?;
                }
                return Ok(AttemptEnd::NotStarted { reason, line, runtime });
            }
            // Only a crash can repeat exactly; a timeout may just have needed more time.
            let evidence = match &result.exit {
                WorkerExit::Crashed { detail, .. } => Some(Evidence::crash(detail)),
                _ => None,
            };
            return Ok(AttemptEnd::Failed { reason, why, evidence });
        }
        if let Some(detail) = record_failure {
            let why = format!("Recording the change failed: {detail}");
            return Ok(AttemptEnd::Failed { reason: FailReason::Internal { detail }, why, evidence: None });
        }
        if self.cancel.is_cancelled() {
            return Ok(AttemptEnd::Cancelled);
        }

        let ended = self.run_checks(phase, attempt, result.final_text)?;
        self.discard_after_checks(phase, attempt, ended)
    }

    /// Runs every check in order, stopping at the first that fails.
    fn run_checks(&mut self, phase: &PhaseSpec, attempt: u32, final_text: String) -> Outcome<AttemptEnd> {
        let id = &phase.id;
        for check in &phase.checks {
            // A check a person agreed to do without is not run again for this phase.
            if self.is_set_aside(id, &check.name) {
                continue;
            }
            let started = EventKind::CheckStarted { check: check.name.clone(), argv: check.argv.clone() };
            self.emit(Some(id), Some(attempt), started)?;
            let (passed, exit_code, duration_ms, timed_out, tail, place) =
                match self.run_check_marked(check, id, Some(attempt))? {
                    Ok(r) => {
                        // What the checker says about how it ran the check comes just before the check's end.
                        self.write_check_notes(id, Some(attempt), &r.notes)?;
                        (r.passed, r.exit_code, r.duration_ms, r.timed_out, r.output_tail, r.place)
                    }
                    Err(fault) => {
                        self.note(id, Level::Error, format!("check {} could not run: {fault}", check.name))?;
                        (false, None, 0, false, fault.message, None)
                    }
                };
            let finished =
                EventKind::CheckFinished { check: check.name.clone(), passed, exit_code, duration_ms, output_tail: tail.clone(), place };
            self.emit(Some(id), Some(attempt), finished)?;
            if passed {
                continue;
            }
            if self.cancel.is_cancelled() {
                return Ok(AttemptEnd::Cancelled);
            }
            let how = if timed_out {
                "timed out".to_string()
            } else {
                exit_code.map_or("was killed".to_string(), |c| format!("exited {c}"))
            };
            let why = format!("Check `{}` failed (it {how}). Its output ended:\n{tail}", check.name);
            let reason = FailReason::CheckFailed { check: check.name.clone() };
            // A check that failed the same way before any work was done is not about the work.
            if !timed_out && let Some(signature) = self.failed_the_same_before(phase, &check.name, &tail) {
                let repeat = Repeat { check: check.name.clone(), attempt, final_text, reason, why, signature };
                return Ok(AttemptEnd::Repeat(Box::new(repeat)));
            }
            // A check that timed out may only need more time, so it is never "the same".
            let evidence = (!timed_out).then(|| Evidence::check(&check.name, &tail));
            return Ok(AttemptEnd::Failed { reason, why, evidence });
        }
        Ok(AttemptEnd::Passed(final_text))
    }

    /// What is accepted is what was committed: once an attempt's checks have run, pass or
    /// fail, files they left behind are thrown away, so a later attempt never commits them and
    /// they never block releasing the workspace. If that cannot be done, a passing attempt
    /// fails (the tree is not known to match what was committed); a failing one stays failed.
    fn discard_after_checks(&mut self, phase: &PhaseSpec, attempt: u32, ended: AttemptEnd) -> Outcome<AttemptEnd> {
        let id = &phase.id;
        match self.parts.workspaces.discard_changes(&self.ws) {
            Ok(false) => Ok(ended),
            Ok(true) => {
                let message = "files left behind by the checks were thrown away".to_string();
                self.emit(Some(id), Some(attempt), EventKind::Note { level: Level::Info, message })?;
                Ok(ended)
            }
            Err(fault) => {
                self.note(id, Level::Error, format!("could not throw away what the checks left behind: {fault}"))?;
                if pointer_refused(&fault.message) {
                    return Ok(AttemptEnd::Refused { detail: fault.message });
                }
                Ok(match ended {
                    AttemptEnd::Passed(_) => {
                        let why = format!("Could not throw away what the checks left behind: {}", fault.message);
                        AttemptEnd::Failed { reason: FailReason::Internal { detail: fault.message }, why, evidence: None }
                    }
                    other => other,
                })
            }
        }
    }

    // ------------------------------------------------------------ review phases

    /// Runs a review to its end. `note` is shown to the reviewer's first run (an interruption).
    ///
    /// Under `later-reviews fix` a review that follows a send-back judges the fix (`later` says what was sent back and from which
    /// commit the fix began); a review that is carried on inside such a round gets `later` from the log. Under `full` it is `None`.
    fn review_phase(&mut self, phase: &PhaseSpec, note: Option<String>, rounds_used: u32, later: Option<Later>) -> Outcome<PhaseOutcome> {
        let spec = self.spec;
        let targets: Vec<&PhaseSpec> =
            spec.phases.iter().filter(|p| p.kind == PhaseKind::Work && phase.depends.contains(&p.id)).collect();
        // A review that is carried on has used the rounds it used (counted from the log).
        let (mut round, mut note) = (rounds_used, note);
        let mut later = later.filter(|_| self.fix_mode());
        loop {
            let verdict = match self.review_round(phase, note.take(), later.as_ref())? {
                ReviewEnd::Verdict(verdict) => verdict,
                ReviewEnd::Failed(why) => return Ok(PhaseOutcome::Failed { why }),
            };
            if verdict.blockers.is_empty() {
                self.set_text(&phase.id, pass_text(&verdict.warnings));
                return Ok(PhaseOutcome::Passed);
            }
            if round >= self.parts.policy.review_rounds || targets.is_empty() {
                return self.unresolved_blockers(phase, verdict.blockers);
            }
            round += 1;
            // Where the workspace is before the fix begins: `git diff <this>` shows the fix alone to the next review.
            let fix_base = self.head.clone();
            for target in &targets {
                let rework = self.rework(target, &verdict.blockers, round)?;
                if let PhaseOutcome::Failed { why } = rework {
                    let why = if why == FailReason::Cancelled {
                        why
                    } else {
                        FailReason::DependencyFailed { phase: target.id.clone() }
                    };
                    return Ok(PhaseOutcome::Failed { why });
                }
            }
            // The warnings of the review before stay with the send-backs: a review of a fix gives none of its own, so the ones of the
            // first review are carried from round to round.
            let mut warnings = later.as_ref().map(|l| l.warnings.clone()).unwrap_or_default();
            for warning in &verdict.warnings {
                if !warnings.contains(warning) {
                    warnings.push(warning.clone());
                }
            }
            later = self.fix_mode().then(|| Later { sent_back: verdict.blockers.clone(), fix_base, warnings });
        }
    }

    /// Sends a work phase back to fix a reviewer's blockers. Its checks must pass again. No
    /// baseline is taken: the work is already done, so the checks could not say anything new.
    ///
    /// Blockers are new information, not a sign the model was too weak, so the first
    /// rework for a review (`round` 1) starts on the tier the work last passed on. Only a
    /// later round for the same review starts one tier above that. Failed attempts inside
    /// the rework still climb, as in any work phase.
    fn rework(&mut self, target: &PhaseSpec, blockers: &[String], round: u32) -> Outcome<PhaseOutcome> {
        self.emit(Some(&target.id), None, EventKind::PhaseStarted { kind: PhaseKind::Work })?;
        let passed_on = self.last_tier.get(&target.id).copied().unwrap_or_else(|| self.start_tier(target));
        let start = if round <= 1 { passed_on } else { passed_on.next() };
        let outcome = self.finish_work(target, start, blockers, None, false)?;
        if self.rested {
            // Stopped at a rest boundary: the rework stays open in the log.
            return Ok(outcome);
        }
        self.finish_phase(&target.id, &outcome)?;
        Ok(outcome)
    }

    /// A review that still has blockers and no rounds left: ask a person, or fail.
    fn unresolved_blockers(&mut self, phase: &PhaseSpec, blockers: Vec<String>) -> Outcome<PhaseOutcome> {
        let title = blockers_title(&phase.id, blockers.len());
        let detail = format!("The reviewer's blockers:\n- {}", blockers.join("\n- "));
        let answer = self.ask(&phase.id, title, detail, ACCEPT)?;
        self.decide_blockers(phase, blockers, answer)
    }

    /// What a person's answer (or no answer) means for a review with unresolved blockers.
    fn decide_blockers(&mut self, phase: &PhaseSpec, blockers: Vec<String>, answer: Answer) -> Outcome<PhaseOutcome> {
        Ok(match answer {
            Answer::Continue => {
                let message = format!("accepted with {} unresolved blocker(s) by a person", blockers.len());
                self.note(&phase.id, Level::Warn, message)?;
                self.set_text(&phase.id, accepted_text(&blockers));
                PhaseOutcome::Passed
            }
            Answer::Stop(by) => PhaseOutcome::Failed { why: FailReason::Rejected { by } },
            Answer::Cancelled => PhaseOutcome::Failed { why: FailReason::Cancelled },
            Answer::NoGate => PhaseOutcome::Failed { why: FailReason::ReviewBlocked { blockers } },
        })
    }

    /// Runs the reviewer, twice at most, until its verdict can be read. Under
    /// `ReviewAccess::MayRun` the reviewer is started as a writer is; either way what it left
    /// in the workspace is dealt with by `settle_reviewer` before its verdict is looked at.
    fn review_round(&mut self, phase: &PhaseSpec, note: Option<String>, later: Option<&Later>) -> Outcome<ReviewEnd> {
        let may_run = self.parts.policy.review_access == ReviewAccess::MayRun;
        let mut tier = self.start_tier(phase);
        let mut last: (FailReason, String) = (FailReason::ReviewUnreadable, note.unwrap_or_default());
        let file = self.ws.path.join(REVIEW_FILE);
        // A reviewer that could not start is asked about and does not use up a try.
        let mut tries = 0;
        while tries < REVIEW_TRIES {
            tries += 1;
            if self.cancel.is_cancelled() {
                return Ok(ReviewEnd::Failed(FailReason::Cancelled));
            }
            if let Some(reason) = self.check_budget(&phase.id)? {
                return Ok(ReviewEnd::Failed(reason));
            }
            // The boundary before a review round (and before a reviewer that is run again).
            if self.rest_here() {
                return Ok(ReviewEnd::Failed(FailReason::Cancelled));
            }
            // A stale verdict must never be read: it has to be gone before the reviewer runs.
            if let Err(why) = clear_verdict(&file) {
                self.note(&phase.id, Level::Error, why.clone())?;
                return Ok(ReviewEnd::Failed(FailReason::Internal { detail: why }));
            }
            let attempt = self.next_attempt(&phase.id);
            let failure = (!last.1.is_empty()).then_some(last.1.as_str());
            let prompt = self.prompt_with(phase, failure, &[], &[], later);
            let runtime = self.runtime_of(phase);
            let result = self.run_worker(phase, Plan { attempt, runtime, tier, prompt, may_write: may_run, resume: None })?;
            let ran_on = tier;
            tier = tier.next();

            match self.settle_reviewer(phase, attempt, &result.exit, &file)? {
                Settled::Clean => {}
                Settled::Retry(hint) => {
                    last = (FailReason::ReviewUnreadable, hint);
                    continue;
                }
                Settled::Fail(reason) => return Ok(ReviewEnd::Failed(reason)),
            }

            if let Some((reason, why)) = Self::worker_failure(&result.exit) {
                if reason == FailReason::Cancelled {
                    return Ok(ReviewEnd::Failed(reason));
                }
                if self.started_nothing(&result) {
                    let line = first_line(crash_detail(&result.exit));
                    match self.ask_not_started(&phase.id, runtime, &line)? {
                        NotStartedAnswer::Go => {
                            tries -= 1;
                            tier = ran_on;
                            continue;
                        }
                        NotStartedAnswer::NoGate => return Ok(ReviewEnd::Failed(reason)),
                        NotStartedAnswer::End(why) => return Ok(ReviewEnd::Failed(why)),
                    }
                }
                last = (reason, format!("The reviewer did not finish. {why}"));
                continue;
            }
            let read = match later {
                None => read_verdict(&result.final_text).map(Read::First),
                Some(later) => read_later_verdict(&result.final_text, later.sent_back.len()).map(Read::Later),
            };
            // Remove the file again so a later commit of the workspace never picks it up.
            if let Err(why) = clear_verdict(&file) {
                self.note(&phase.id, Level::Warn, why)?;
            }
            match read {
                Ok(Read::Later(verdict)) => {
                    if let Some(later) = later {
                        let verdict = self.settle_later(phase, attempt, later, verdict)?;
                        return Ok(ReviewEnd::Verdict(verdict));
                    }
                }
                Ok(Read::First(verdict)) => {
                    let finished = EventKind::ReviewFinished {
                        passed: verdict.blockers.is_empty(),
                        blockers: verdict.blockers.clone(),
                        warnings: verdict.warnings.clone(),
                        earlier: Vec::new(),
                        open_in_work: Vec::new(),
                        open_elsewhere: Vec::new(),
                    };
                    self.emit(Some(&phase.id), Some(attempt), finished)?;
                    return Ok(ReviewEnd::Verdict(verdict));
                }
                Err(why) => {
                    self.note(&phase.id, Level::Warn, format!("review verdict unusable: {why}"))?;
                    let hint = if later.is_some() {
                        format!("Your previous verdict could not be used: {why}. End your final message with the JSON verdict of a review of a fix, as \"How to report\" describes it.")
                    } else {
                        format!("Your previous verdict could not be used: {why}. End your final message with the JSON verdict.")
                    };
                    last = (FailReason::ReviewUnreadable, hint);
                }
            }
        }
        Ok(ReviewEnd::Failed(last.0))
    }

    // ------------------------------------------------------------ resuming

    /// Commits whatever an interrupted attempt left in the workspace, so nothing is lost
    /// and the next attempt starts from a clean tree. A failure is logged, not fatal: the
    /// work is still on disk and the workspace is then left in place instead of released.
    fn record_interrupted(&mut self, phase: &PhaseSpec, attempt: Option<u32>) -> Outcome<()> {
        let message = format!("nk {}: {} work found after interruption", self.run, phase.id);
        match self.parts.workspaces.record(&self.ws, &message) {
            Ok(Some(change)) => {
                self.head = change.commit.clone();
                let kind = EventKind::ChangeRecorded {
                    commit: change.commit,
                    files_changed: change.files_changed,
                    insertions: change.insertions,
                    deletions: change.deletions,
                };
                self.emit(Some(&phase.id), attempt, kind)
            }
            Ok(None) => Ok(()),
            Err(fault) => {
                self.note(&phase.id, Level::Error, format!("could not record work found after the interruption: {fault}"))
            }
        }
    }

    /// Picks up a work phase (or rework) that was started but never finished. A question
    /// that was left unanswered is asked again; otherwise a fresh attempt runs on the tier
    /// of the interrupted one, numbered after the highest attempt seen.
    ///
    /// A phase in which no attempt had started yet died in (or around) its baseline: that
    /// baseline is finished from the results already in the log, and what the interrupted
    /// checks left in the workspace is thrown away, never committed as though it were work.
    fn resume_work(&mut self, phase: &PhaseSpec, r: PhaseResume) -> Outcome<PhaseOutcome> {
        let baseline_pending = r.last_attempt.is_none() && self.baseline_enabled(phase);
        let asked = r.ask.as_ref().map(kind_of);
        let budget = phase.max_attempts.unwrap_or(self.parts.policy.max_attempts).max(1);
        // A run that rested carries on with the attempts it had used (counted since the phase, or its rework, began):
        // out of them, it asks its question. A question left open sets its own number below.
        if r.rested {
            self.resume_used = Some(r.used);
        }
        let held_results = self.baselines.get(&phase.id).is_some_and(|b| !b.is_empty());
        if baseline_pending && held_results {
            match self.parts.workspaces.discard_changes(&self.ws) {
                Ok(false) => {}
                Ok(true) => {
                    let message = "files left behind by the checks were thrown away".to_string();
                    self.note(&phase.id, Level::Info, message)?;
                }
                Err(fault) => {
                    let message = format!("could not throw away what the checks left behind: {fault}");
                    self.note(&phase.id, Level::Error, message)?;
                    return Ok(PhaseOutcome::Failed { why: FailReason::Internal { detail: fault.message } });
                }
            }
        } else {
            self.record_interrupted(phase, r.last_attempt)?;
        }
        let fallback = self.last_tier.get(&phase.id).copied().unwrap_or_else(|| self.start_tier(phase));
        // A rework that had not made an attempt yet starts where the live rule puts it: the first round on the tier the work
        // last passed on, a later round one above it.
        let tier = r.last_tier.unwrap_or(if !r.blockers.is_empty() && r.rework_round >= 2 { fallback.next() } else { fallback });
        let (start, note) = match r.ask {
            // The run died while a person was asked about a worker that could not start: ask it again with its answers.
            // The attempt that could not start is given back, and the next one is on the tier it would have had.
            Some(ask) if asked == Some(Asked::NotStarted) => {
                match self.settle_not_started(&phase.id, ask.title.clone(), ask.detail.clone(), ask.options.clone())? {
                    NotStartedAnswer::Go => {
                        self.resume_used = Some(r.used.saturating_sub(1));
                        (tier, None)
                    }
                    NotStartedAnswer::NoGate => {
                        let detail = "the run died while waiting for a person, and no one can be asked now".to_string();
                        return Ok(PhaseOutcome::Failed { why: FailReason::Internal { detail } });
                    }
                    NotStartedAnswer::End(why) => return Ok(PhaseOutcome::Failed { why }),
                }
            }
            // The run died while a person was asked about a check that fails the same way with or
            // without the work: ask that question again, with its three answers.
            Some(ask) if asked == Some(Asked::SameAsBefore) => {
                let left = proof::Left { attempt: r.last_attempt, final_text: r.final_text.clone(), used: r.used, budget, rested: r.rested };
                match self.resume_repeat(phase, &ask, tier, left)? {
                    Ok(next) => next,
                    Err(outcome) => return Ok(outcome),
                }
            }
            // A budget question is not asked here: the budget check asks it again, before the attempt, as it asked it
            // the first time. `keep going` raises the limit and changes nothing else, so the attempt that was about to
            // start starts, on the tier it would have had (one up when an attempt had failed).
            Some(_) if asked == Some(Asked::Budget) => {
                self.resume_used = Some(r.used);
                (if r.climbs() { tier.next() } else { tier }, None)
            }
            Some(ask) => {
                let go_on = ask.options.first().map_or(TRY_AGAIN, String::as_str);
                match self.ask(&phase.id, ask.title.clone(), ask.detail.clone(), go_on)? {
                    // The earlier attempts failed, so the next one climbs as it would have. The allowance is what the
                    // answer gives: `try again` on "out of attempts" is a fresh one; on "failed the same way twice" what
                    // was used stays, with room for one more attempt.
                    Answer::Continue => {
                        match asked {
                            Some(Asked::OutOfAttempts) => self.resume_used = Some(0),
                            Some(Asked::SameTwice) => self.resume_used = Some(r.used.min(budget - 1)),
                            _ => {}
                        }
                        (
                            tier.next(),
                            Some(format!("Earlier attempts failed and a person asked for another try. {}", ask.detail)),
                        )
                    }
                    Answer::Stop(by) => return Ok(PhaseOutcome::Failed { why: FailReason::Rejected { by } }),
                    Answer::Cancelled => return Ok(PhaseOutcome::Failed { why: FailReason::Cancelled }),
                    Answer::NoGate => {
                        let detail = "the run died while waiting for a person, and no one can be asked now".to_string();
                        return Ok(PhaseOutcome::Failed { why: FailReason::Internal { detail } });
                    }
                }
            }
            // Nothing was interrupted but the baseline, so there is no earlier attempt to mention.
            None if baseline_pending => (tier, None),
            // The run rested before this attempt: nothing was interrupted and nothing is half done.
            // An attempt that had failed climbs as it would have; the first one stays where it is.
            // (`last_tier` is set only by an attempt since the phase, or its rework, started.)
            None if r.rested => (if r.climbs() { tier.next() } else { tier }, None),
            None => (tier, Some(INTERRUPTED.to_string())),
        };
        if baseline_pending && let Some(end) = self.baseline_step(phase)? {
            return Ok(end);
        }
        let outcome = self.finish_work(phase, start, &r.blockers, note, baseline_pending)?;
        // A rework passing again says nothing new about the checks; the first pass already did.
        if r.blockers.is_empty() {
            self.warn_if_unevidenced(phase, &outcome)?;
        }
        Ok(outcome)
    }

    /// A review carried on inside a round that was cut short: each target of the review that was not sent back in that round
    /// is sent back now, in order, with the same blockers and the same round, as `review_phase` would have done before
    /// the reviewer ran again. `Some(outcome)` ends the review (a rework that fails, or a rest, ends it as it does live).
    fn finish_round(&mut self, r: &PhaseResume) -> Outcome<Option<PhaseOutcome>> {
        let spec = self.spec;
        for id in &r.unsent {
            let Some(target) = spec.phases.iter().find(|p| &p.id == id) else { continue };
            let rework = self.rework(target, &r.review_blockers, r.rounds)?;
            if let PhaseOutcome::Failed { why } = rework {
                let why = if why == FailReason::Cancelled { why } else { FailReason::DependencyFailed { phase: target.id.clone() } };
                return Ok(Some(PhaseOutcome::Failed { why }));
            }
        }
        Ok(None)
    }

    /// Picks up a review that was started but never finished: an unanswered question is
    /// asked again, otherwise the review is run again from the start.
    fn resume_review(&mut self, phase: &PhaseSpec, r: PhaseResume) -> Outcome<PhaseOutcome> {
        self.record_interrupted(phase, r.last_attempt)?;
        match r.ask.clone() {
            // A budget question before a review round is not about the review's blockers: the budget check asks it
            // again before the round, and the review is run, as it would have been.
            Some(ask) if kind_of(&ask) == Asked::Budget => {
                if let Some(end) = self.finish_round(&r)? {
                    return Ok(end);
                }
                let later = self.later_of(&r);
                self.review_phase(phase, None, r.rounds, later)
            }
            // A reviewer that could not start: the question is asked again with its answers, and the review is run again.
            Some(ask) if kind_of(&ask) == Asked::NotStarted => {
                match self.settle_not_started(&phase.id, ask.title.clone(), ask.detail.clone(), ask.options.clone())? {
                    NotStartedAnswer::Go => {
                        if let Some(end) = self.finish_round(&r)? {
                            return Ok(end);
                        }
                        let later = self.later_of(&r);
                        self.review_phase(phase, None, r.rounds, later)
                    }
                    NotStartedAnswer::NoGate => {
                        let detail = "the run died while waiting for a person, and no one can be asked now".to_string();
                        Ok(PhaseOutcome::Failed { why: FailReason::Internal { detail } })
                    }
                    NotStartedAnswer::End(why) => Ok(PhaseOutcome::Failed { why }),
                }
            }
            Some(ask) => {
                let go_on = ask.options.first().map_or(ACCEPT, String::as_str);
                let answer = self.ask(&phase.id, ask.title.clone(), ask.detail.clone(), go_on)?;
                self.decide_blockers(phase, r.review_blockers, answer)
            }
            None => {
                if let Some(end) = self.finish_round(&r)? {
                    return Ok(end);
                }
                let note = (!r.rested).then(|| INTERRUPTED.to_string());
                let later = self.later_of(&r);
                self.review_phase(phase, note, r.rounds, later)
            }
        }
    }
}

/// Whether a fault from the workspaces is a refusal `nk-git` gives a workspace whose git pointer cannot be trusted:
/// its `.git` pointer is not what it was made with (`nk_git::POINTER_CHANGED`), or nothing was recorded of it (`nk_git::POINTER_NO_RECORD`,
/// round 3: a workspace made before nk recorded pointers). The words come from `nk-git`, through one function that knows both, so
/// the engine cannot come to miss a refusal when the wording changes (review W7c). Neither is tried again on the same workspace.
pub(crate) fn pointer_refused(message: &str) -> bool {
    nk_git::is_pointer_refusal(message)
}

/// A verdict that was read: the first round's, or a review of a fix's.
enum Read {
    First(ReviewVerdict),
    Later(LaterVerdict),
}

/// The verdict of a review of a fix whose `count` blockers were sent back: ONLY the last verdict object in the reviewer's final
/// message. A `.nk/review.json` is never read, whatever it says.
fn read_later_verdict(final_text: &str, count: usize) -> Result<LaterVerdict, String> {
    find_later_verdict_in_text(final_text, count)
}

/// Reads a reviewer's verdict: ONLY the last verdict object in its final message. A reviewer that may run the
/// project's tests runs the worker's own test code, which can write `.nk/review.json` as it likes, so the file is never read:
/// the verdict is what the reviewer itself said last. `Err` says why no verdict could be used.
fn read_verdict(final_text: &str) -> Result<ReviewVerdict, String> {
    find_verdict_in_text(final_text)
}

/// Removes any verdict file left in the scratch folder. The file is never read (see [`read_verdict`]); it is cleared so that a
/// file a reviewer's tests planted is gone before the next run looks at the workspace. The folder is not made (nothing needs it),
/// and a folder that is a link is refused: the tests of a reviewer, or the work of a writer, can make `.nk` a link, and the
/// engine must not delete a file named `review.json` wherever it leads.
pub(crate) fn clear_verdict(file: &Path) -> Result<(), String> {
    if let Some(dir) = file.parent() {
        match std::fs::symlink_metadata(dir) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("{} is a link; the engine will not follow it to clear the old verdict", dir.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("could not look at {}: {e}", dir.display())),
        }
    }
    match std::fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("could not remove the old verdict {}: {e}", file.display())),
    }
}
