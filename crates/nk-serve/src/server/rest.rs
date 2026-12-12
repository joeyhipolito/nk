//! A run that asks a person rests and gives up its place.
//!
//! A run goes on beside the loop, but there is still one run at a time, and a run that asked a person
//! something kept its place for as long as the person took: its thread sat inside `nika ask --wait`. Now the loop gives
//! each run **its own gate** ([`RestGate`], instead of the Nanika link). Asked something, the gate
//!
//! 1. puts the question to Nanika WITHOUT waiting (`nika ask` with the channel, the thread and `--run`),
//! 2. writes it into the task's entry first (the pause carries it: [`RunAsk`]) and its id after,
//! 3. asks the run's token to rest, and answers "cancelled".
//!
//! The engine leaves the run at rest (core change 13: the question stays open in the log, the phase stays open, the log
//! ends with the rest note), and the loop's `finish_run` keeps the run as a paused one **with a reason**: it is not
//! reported to Nanika as paused for the hold, and the hold does not touch it. It is not in motion, so the next plan may
//! start.
//!
//! **Every turn** ([`Server::poll_rests`]) looks once at the question of each run at rest. Still open: nothing.
//! Answered by someone who may answer: the answer is written into the entry, and the run is carried on when its turn
//! comes (one run in motion at a time, in the order of the answers, behind the gate of the hold). Answered by someone who
//! may not: the thread is told, and the question is asked again. Taken back or cancelled in Nanika: the run is carried on,
//! and asks again. A stop is finished at once (`hold.rs`, with the waiting-run and paused-run road), and its question is
//! taken back.
//!
//! **Carried on, the run is given its answer** (round 2). When the answer is taken the thread is told ("Answered by ...", once,
//! `say_answered`) and the answer is kept in the entry. When the run is carried on, the answer moves to a field of the
//! entry of its own (`Entry::given`), beside the pause, so that a pause written over the entry (a hold that comes on before
//! the run has asked again) cannot lose it. The engine asks the question again (it gets a new number in the log); the gate
//! finds the answer, with the same run and the same title, **writes the entry first** (the answer taken out) and only then
//! hands it over, so nothing that happens afterwards can hand it over a second time. A kill between that write and the
//! engine's own record of the answer asks the person again: that is the safe side. Nothing is put to Nanika and the thread
//! is not told "Waiting for an answer" a second time (`NikaLink::quiet_repeat`). The answer is dropped, with a line in the
//! loop's log, when the run starts an attempt without having asked that question and when it ends (`Recorder`).
//! The gate does not touch the run's token: it answers "cancelled", which the engine takes as the rest while its token is
//! not cancelled.
//!
//! **A limit.** Runs at rest keep their copy of the repository, so at most `rests_ahead` rest at once; a run that asks
//! when the limit is reached waits in place (the Nanika link's `ask --wait`), as before. 0 turns all of this off.

use super::motion::Start;
use super::{Server, names};
use crate::approval::{Approval, ask_args, approvals_args, parse_asked, parse_listed, withdraw_args};
use crate::choices;
use crate::nika::{Task, nika_answered, members_args, parse_members};
use crate::deliver::answer_not_allowed_text;
use super::plans::Looked;
use crate::state::{AnswerOutcome, AnswerRecord, Entry, Given, OwedLook, Pause, RestAnswer, RunAsk, StateFile};
use crate::text;
use nk_core::env::clean;
use nk_core::{CancelToken, Fault, FaultKind, HumanAnswer, HumanAsk, HumanGate, Outcome, RunId, cleaned, now_ms};
use nk_nika::{Arg, NikaCli, NikaLink};
use std::sync::Arc;

/// What a look in a thread for a question that may exist found. "Not there" and "could not look" are two things: a listing
/// that fails says nothing about whether the question is there.
pub(crate) enum Pending {
    /// The question is open in the thread, with this id.
    Found(String),
    /// The listing worked and the question is not in it.
    Gone,
    /// The listing failed: nobody knows.
    Unknown,
}

/// Looks in `thread` for a question with this title that is still open, in the listing the caller made (`listing`): the caller
/// decides how that call is bounded (a stop of the loop ends it, as for a withdraw).
pub(crate) fn find_pending_in(listing: Outcome<String>, thread: &str, title: &str) -> Pending {
    let Ok(out) = listing else { return Pending::Unknown };
    let Ok(listed) = parse_listed(&out) else { return Pending::Unknown };
    // The title the engine made, or that title with the name of a work in front: a question asked before names were put in
    // front is found as one asked after.
    match listed.iter().rev().find(|q| names::is_titled(&q.title, title) && q.status == "pending" && q.thread_root.as_deref() == Some(thread)) {
        Some(question) => Pending::Found(question.id.clone()),
        None => Pending::Gone,
    }
}

/// A debt older than this is dropped (milliseconds).
pub(crate) const OWED_LOOK_LIFE_MS: u64 = 24 * 3_600_000;

/// What paying an owed look came to.
pub(crate) enum Paid {
    /// The debt is over: the question was taken back, or is not there, or the debt was too old. The line is for the loop's log.
    Settled(Option<String>),
    /// The listing failed: nobody knows, the debt stays.
    Owed,
}

/// Pays one owed look: older than a day, it is dropped with a line; otherwise the thread is listed (`list`), a question found
/// there is taken back (`withdraw`), one that is not there ends the debt, and a listing that fails leaves it owed.
pub(crate) fn pay_look(list: &dyn Fn() -> Outcome<String>, withdraw: &dyn Fn(&str), look: &OwedLook, now: u64) -> Paid {
    if look.at_ms != 0 && now.saturating_sub(look.at_ms) > OWED_LOOK_LIFE_MS {
        let run = if look.run.is_empty() { "a run".to_string() } else { format!("run {}", look.run) };
        return Paid::Settled(Some(format!("the owed look for the question \"{}\" of {run} is older than a day; it is dropped", look.title)));
    }
    match find_pending_in(list(), &look.thread, &look.title) {
        Pending::Found(id) => {
            withdraw(&id);
            Paid::Settled(None)
        }
        Pending::Gone => Paid::Settled(None),
        Pending::Unknown => Paid::Owed,
    }
}

/// What putting a question to Nanika came to.
pub(crate) enum Put {
    /// The question is open in Nanika, with this id (written into the entry, or about to be: see `RestCtx::write_id`).
    Open(String),
    /// Nanika could not be reached. The entry says a question may exist; the next try looks in the thread first.
    Unreached,
    /// Nanika answered and refused.
    Refused(String),
    /// The entry could not be written, so nothing was asked.
    Unwritten(String),
}

/// What the loop and the gate both need to put a question for a run and write it down.
#[derive(Clone)]
pub(crate) struct RestCtx {
    pub cli: NikaCli,
    pub state: Arc<StateFile>,
    pub task: String,
    pub channel: String,
    pub thread: String,
    /// Whether this `nika` takes `--run` on `ask` (asked once per loop: `Server::takes_run`).
    pub takes_run: bool,
    /// Whether this `nika` takes `--choices` on `ask` (asked once per loop: `Server::takes_choices`).
    pub takes_choices: bool,
}

/// The pause of a run at rest on a question: written like a pause, but never reported to Nanika as one.
fn rest_pause(run: &str, asked: RunAsk) -> Pause {
    Pause { run: run.to_string(), paused: true, reported: true, said: true, asked: Some(asked), ..Pause::default() }
}

/// Whether `entry` is a run at rest on a question (paused, with a question).
pub(super) fn resting(entry: &Entry) -> Option<(&Pause, &RunAsk)> {
    let pause = entry.pause.as_ref().filter(|pause| pause.paused)?;
    let asked = pause.asked.as_ref()?;
    Some((pause, asked))
}

/// Whether a run at rest is still waiting for its answer (not answered, not taken back).
pub(super) fn waits_for_answer(asked: &RunAsk) -> bool {
    asked.answer.is_none() && asked.lost.is_none()
}

impl RestCtx {
    fn entry(&self) -> Option<Entry> {
        self.state.get(&self.task).ok().flatten()
    }

    /// Writes the id of the question down (a failure is left for the next turn's look: the entry says a question was put).
    fn write_id(&self, id: &str) {
        let _ = self.state.update(&self.task, |entry| {
            if let Some(asked) = entry.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                asked.approval = id.to_string();
            }
        });
        // The answer record of the question: made once for each question, here, where its id is first known.
        if let Some(run) = self.entry().and_then(|entry| entry.pause.map(|pause| pause.run)) {
            let record = AnswerRecord { question: id.to_string(), task: self.task.clone(), run: Some(run), kind: "rest".to_string(), asked_at: now_ms(), answer: None, by: None, answered_at: None, outcome: None };
            let _ = self.state.answer_asked(record);
        }
    }

    /// A question that was put (its id was not written: the loop died in between): is it open in the thread?
    pub(crate) fn find_pending(&self, title: &str, cancel: Option<&CancelToken>) -> Pending {
        find_pending_in(self.cli.run(&approvals_args(), cancel), &self.thread, title)
    }

    /// The owed looks of this task's thread are settled before a question is asked in it, so that an old debt can never take
    /// back a new question: found, the old question is taken back; gone, or too old, the debt is dropped. False when a look
    /// could not be made (the listing failed): nothing is asked this turn.
    fn owed_looks_settled(&self, cancel: Option<&CancelToken>) -> bool {
        let Ok(meta) = self.state.meta() else { return true };
        for look in meta.owed_looks.into_iter().filter(|look| look.thread == self.thread) {
            let withdraw = |id: &str| match self.cli.run(&withdraw_args(id), cancel) {
                Ok(_) => {}
                Err(fault) if nika_answered(&fault.message) => {}
                Err(_) => {
                    let id = id.to_string();
                    let _ = self.state.update_meta(|meta| {
                        if !meta.owed_withdrawals.contains(&id) {
                            meta.owed_withdrawals.push(id);
                        }
                    });
                }
            };
            match pay_look(&|| self.cli.run(&approvals_args(), cancel), &withdraw, &look, now_ms()) {
                Paid::Settled(_) => {
                    let _ = self.state.update_meta(|meta| meta.owed_looks.retain(|owed| *owed != look));
                }
                Paid::Owed => return false,
            }
        }
        true
    }

    /// `nika ask` with the run named when this `nika` takes the flag; refused for the run, it is asked once more without
    /// it (a question that does not name its run is better than none).
    fn ask_naming_run(&self, args: &[Arg], run: &str, cancel: Option<&CancelToken>) -> Outcome<String> {
        if !self.takes_run {
            return self.cli.run(args, cancel);
        }
        let mut named = args.to_vec();
        named.push(Arg::literal("--run"));
        named.push(Arg::exact(run));
        match self.cli.run(&named, cancel) {
            Err(fault) if nika_answered(&fault.message) => self.cli.run(args, cancel),
            other => other,
        }
    }

    /// Puts the question for `run` to Nanika without waiting. The entry is written first (a question may exist from here),
    /// and the id after. A question that may already exist in the thread (the id of an earlier try was never written) is
    /// taken up, never asked again.
    pub(crate) fn put(&self, run: &str, title: &str, detail: &str, options: &[String], cancel: Option<&CancelToken>) -> Put {
        let Some(entry) = self.entry() else { return Put::Unwritten("the task has no entry".to_string()) };
        let name = names::entry_name(&entry);
        let before = entry.pause.as_ref().filter(|pause| pause.run == run).and_then(|pause| pause.asked.clone());
        let may_exist = before.is_some_and(|asked| asked.put && asked.approval.is_empty() && asked.title == title && waits_for_answer(&asked));
        // A question may exist: look in the thread first. A look that could not be made (the listing failed) says nothing, and
        // asking then is how a second copy gets made exactly when Nanika is flaky: nothing is asked this turn, the entry stays as it
        // is, and the next turn looks again.
        let looked = may_exist.then(|| self.find_pending(title, cancel));
        if matches!(looked, Some(Pending::Unknown)) {
            return Put::Unreached;
        }
        let asked = RunAsk {
            put: true,
            title: title.to_string(),
            detail: detail.to_string(),
            options: options.to_vec(),
            thread: self.thread.clone(),
            channel: self.channel.clone(),
            ..RunAsk::default()
        };
        if let Err(fault) = self.state.update(&self.task, |entry| entry.pause = Some(rest_pause(run, asked))) {
            return Put::Unwritten(fault.message);
        }
        if let Some(Pending::Found(id)) = looked {
            self.write_id(&id);
            return Put::Open(id);
        }
        // The debts of this thread are settled before anything is asked in it: an old debt must never take back a new question.
        // A look that cannot be made leaves the entry as it was written (a question may exist) and asks nothing this turn.
        if !self.owed_looks_settled(cancel) {
            return Put::Unreached;
        }
        let option_refs: Vec<&str> = options.iter().map(String::as_str).collect();
        // What each answer does: told from the engine's own title and options, which the entry, the gate and the log keep. A question
        // this engine does not know, or that a `nika` that does not take the flags is asked, has none.
        let card = self.takes_choices.then(|| nk_engine::question_about(&HumanAsk { ask_id: String::new(), title: title.to_string(), detail: String::new(), options: options.to_vec() }).and_then(|about| choices::run_card(&about, options))).flatten();
        // Nanika is given the name of the work in front of the engine's title; the entry, the gate and the log keep the engine's own.
        let args = ask_args(&names::named(&name, title), &clean(detail).clip(9_000), &option_refs, card.as_ref(), &self.channel, &self.thread);
        match self.ask_naming_run(&args, run, cancel).and_then(|out| parse_asked(&out)) {
            Ok(approval) => {
                self.write_id(&approval.id);
                Put::Open(approval.id)
            }
            Err(fault) if nika_answered(&fault.message) => Put::Refused(fault.message),
            Err(_) => Put::Unreached,
        }
    }
}

/// The gate the loop gives a run: it puts a question to Nanika without waiting and asks the run to rest, or hands over
/// the answer a run that was carried on is waiting for. Over the limit it waits in place, through the Nanika link.
pub(crate) struct RestGate {
    pub link: Arc<NikaLink>,
    pub ctx: RestCtx,
    /// At most this many runs rest on a question at once. 0 means only that no NEW question rests: a run that was carried
    /// on is still handed its answer.
    pub rests_ahead: usize,
    /// The loop's drain: while it is asked, a question rests whatever `rests_ahead` says, so that the
    /// run does not hold the drain; a question that must wait in place is counted, so that the loop can say the drain waits for it.
    pub drain: Arc<super::drain::DrainFlags>,
}

/// Whether a new question waits in place instead of resting: `others` runs already rest and the limit is `rests_ahead` (0 means no new
/// question rests). While the loop drains (`draining`) none does: a run that rests holds nothing up, and one that waits here would hold
/// the drain until a person answers.
pub(crate) fn waits_in_place(others: usize, rests_ahead: usize, draining: bool) -> bool {
    others >= rests_ahead && !draining
}

/// What the gate did with a question.
enum Did {
    Answer(HumanAnswer),
    Rested,
    WaitHere,
}

impl RestGate {
    fn try_rest(&self, run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Did {
        let Some(entry) = self.ctx.entry() else { return Did::WaitHere };
        // A run that was carried on after its question was answered: the first question it asks with the same title is
        // given the stored answer and nothing is put to Nanika. The entry is written (the answer taken out) BEFORE the
        // engine is given it, so that nothing that happens afterwards can hand it over a second time. A write that fails
        // hands over nothing: the run waits in place and the person is asked again (the safe side).
        if let Some(given) = entry.given.as_ref().filter(|given| given.run == run.as_str() && given.title == ask.title) {
            let answer = HumanAnswer { ask_id: ask.ask_id.clone(), answer: given.answer.clone(), by: given.by.clone() };
            // The write is tried twice. When it still fails the answer is not handed over and the run waits in place (through the
            // link). The thread was told to expect the same question again (`quiet_repeat`), and the question that now waits is a
            // new one for the person: the repeat is taken back (so the answer that comes is said), and the waiting line is said here.
            if self.ctx.state.update(&self.ctx.task, |own| own.given = None).is_ok() || self.ctx.state.update(&self.ctx.task, |own| own.given = None).is_ok() {
                return Did::Answer(answer);
            }
            self.link.forget_repeat();
            self.link.say(&nk_nika::words::waiting(ask));
            return Did::WaitHere;
        }
        // The limit: runs at rest keep their copy of the repository. Over it, the run waits in place. The count of the runs at rest and
        // this run's place among them are taken in ONE step under one lock (shared by every run's gate): with several runs, two that ask
        // at the same moment would otherwise each count the other as not at rest yet, and both would rest past `rests_ahead`.
        // While the loop drains, the limit does not apply: a question that rests holds nothing up, one that waits here holds the drain.
        let at_rest = self.ctx.state.all().ok().map(|all| all.iter().filter(|(id, entry)| *id != self.ctx.task && resting(entry).is_some()).map(|(id, _)| id.clone()).collect::<Vec<String>>());
        if self.drain.reserve_rest(&self.ctx.task, at_rest, self.rests_ahead) {
            return Did::WaitHere;
        }
        let put = self.ctx.put(run.as_str(), &ask.title, &ask.detail, &ask.options, Some(cancel));
        // The pause is written (or nothing came of it): from here the state file counts this run, and the reservation is given back.
        self.drain.rested(&self.ctx.task);
        match put {
            // The run rests: the gate answers "cancelled" and the engine, whose token is not cancelled, leaves the run at
            // rest. Nanika not reached is the same: the entry keeps "a question may exist" as it was written before the call, and
            // the next turn looks in the thread first and puts the question only when none is there.
            Put::Open(_) | Put::Unreached => Did::Rested,
            // Nothing was asked, or Nanika would not take it: nothing rests, and the run waits in place as before.
            Put::Refused(_) | Put::Unwritten(_) => {
                let _ = self.ctx.state.update(&self.ctx.task, |entry| {
                    if entry.pause.as_ref().is_some_and(|pause| pause.asked.as_ref().is_some_and(|asked| asked.approval.is_empty() && waits_for_answer(asked))) {
                        entry.pause = None;
                    }
                });
                Did::WaitHere
            }
        }
    }
}

impl HumanGate for RestGate {
    fn ask(&self, run: &RunId, ask: &HumanAsk, cancel: &CancelToken) -> Outcome<HumanAnswer> {
        match self.try_rest(run, ask, cancel) {
            Did::Answer(answer) => Ok(answer),
            Did::Rested => Err(Fault::new(FaultKind::Cancelled, "the run rests on its question")),
            Did::WaitHere => {
                // Counted for the drain for as long as the run waits here for the person.
                let _waiting = self.drain.waiting_in_place();
                self.link.ask(run, ask, cancel)
            }
        }
    }
}

impl Server<'_> {
    /// The tools the loop and a task's gate share for putting a question to Nanika.
    pub(super) fn rest_ctx(&self, task: &Task) -> RestCtx {
        RestCtx {
            cli: self.nika.cli.clone(),
            state: Arc::clone(&self.state),
            task: task.id.clone(),
            channel: task.channel_id.clone(),
            thread: task.thread_root.clone(),
            takes_run: self.takes_run(),
            takes_choices: self.takes_choices(),
        }
    }

    /// Whether the loop gives its runs a gate that rests: the setting is not 0 and a run can be carried on.
    pub(super) fn rests_on(&self) -> bool {
        self.config.rests_ahead > 0 && self.carry()
    }

    /// How many runs rest on a question and wait for its answer, for the agent's note.
    pub(super) fn runs_waiting_for_answer(&self) -> usize {
        self.state.all().map_or(0, |all| all.iter().filter(|(_, entry)| resting(entry).is_some_and(|(_, asked)| waits_for_answer(asked))).count())
    }

    /// The title of the first run that rests on a question and waits for its answer, for the agent's note.
    pub(super) fn first_resting_title(&self) -> Option<String> {
        let all = self.state.all().ok()?;
        all.iter().find_map(|(_, entry)| resting(entry).filter(|(_, asked)| waits_for_answer(asked)).map(|(_, asked)| asked.title.clone()))
    }

    /// How many runs at rest were answered (or had their question taken back) and wait for their turn.
    pub(super) fn rests_ready(&self) -> usize {
        self.state.all().map_or(0, |all| all.iter().filter(|(_, entry)| resting(entry).is_some_and(|(_, asked)| !waits_for_answer(asked))).count())
    }

    /// Takes the question of a run at rest back, once, when it is still open (the run ended or was stopped, or its task
    /// was closed): see [`Server::take_back_asked`].
    ///
    /// **Once:** the entry is read again, and when its question was taken back already it is left; when this call takes it back
    /// (withdrawn, found gone, or written down as owed) it leaves its mark (`RunAsk::taken_back`), so that whoever comes next
    /// finds nothing to do and every road may call this.
    pub(super) fn take_back_rest(&self, id: &str, task: Option<&Task>) {
        let Ok(Some(entry)) = self.state.get(id) else { return };
        let Some(pause) = entry.pause.as_ref() else { return };
        let Some(asked) = pause.asked.as_ref().filter(|asked| !asked.taken_back && waits_for_answer(asked)) else { return };
        self.take_back_asked(task, &pause.run, asked);
        let _ = self.state.update_if_present(id, |own| {
            if let Some(asked) = own.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                asked.taken_back = true;
            }
        });
    }

    /// Takes a question that a run rested on back, when it is still open. A question whose id was never written (the loop
    /// died, or Nanika was not reached, between putting it and writing its id) is looked for in its thread first (kept in the
    /// question when it was put, so the task need not be there), and the one found is taken back. When the look could not be
    /// made the take-back is owed: kept with the owed withdrawals and tried each turn (`pay_owed_withdrawals`).
    fn take_back_asked(&self, task: Option<&Task>, run: &str, asked: &RunAsk) {
        if !waits_for_answer(asked) {
            return;
        }
        if !asked.approval.is_empty() {
            self.withdraw(&asked.approval.clone());
            return;
        }
        if !asked.put {
            return;
        }
        let thread = if asked.thread.is_empty() { task.map(|task| task.thread_root.clone()).unwrap_or_default() } else { asked.thread.clone() };
        if thread.is_empty() {
            return;
        }
        match find_pending_in(self.listing_bounded(), &thread, &asked.title) {
            Pending::Found(id) => self.withdraw(&id),
            Pending::Gone => {}
            Pending::Unknown => {
                let owed = OwedLook { title: asked.title.clone(), thread, run: run.to_string(), at_ms: now_ms() };
                let _ = self.state.update_meta(|meta| {
                    if !meta.owed_looks.contains(&owed) {
                        meta.owed_looks.push(owed);
                    }
                });
            }
        }
    }

    /// Forgets a task's entry. The one place every removal of an entry goes through: a question its run rested on that is
    /// still open is taken back first, whatever way the entry goes (the run ended, was stopped, the engine failed, the task was
    /// closed in Nanika).
    pub(super) fn forget_entry(&self, id: &str, task: Option<&Task>) -> Outcome<()> {
        self.take_back_rest(id, task);
        self.state.remove(id)
    }

    /// The listing of a thread's questions, bounded as a withdraw is: one try that a stop of the loop ends at once; once the
    /// loop is being stopped, one that is let run to the command limit (the last words are still said).
    pub(super) fn listing_bounded(&self) -> Outcome<String> {
        if self.nika.cancel.is_cancelled() { self.nika.once_ignoring_cancel(&approvals_args()) } else { self.nika.once(&approvals_args()) }
    }

    /// The first look of a turn at every run at rest: its question is read once (never waited for); an answer is taken
    /// when it comes from someone who may answer; and the run that is first in line is carried on when nothing is in
    /// motion and the gate allows. True when something was done.
    pub(super) fn poll_rests(&self, listing: &[Task]) -> Outcome<bool> {
        let mut handled = false;
        let mut ready: Vec<(u64, &Task)> = Vec::new();
        for (id, entry) in self.state.all()? {
            let Some((_, asked)) = resting(&entry) else { continue };
            // A task that is being closed gives its question back (`close_with`) and is not carried on, whatever is answered.
            if entry.closing.is_some() {
                continue;
            }
            if self.is_in_motion(&id) {
                continue;
            }
            let Some(task) = listing.iter().find(|task| task.id == id) else {
                // Closed in Nanika while its run rested: its question is taken back and the task forgotten.
                self.note(&cleaned!("{id} was closed while its run rested on a question; forgetting it"));
                self.forget_entry(&id, None)?;
                handled = true;
                continue;
            };
            let asked = asked.clone();
            if waits_for_answer(&asked) {
                handled |= if asked.approval.is_empty() { self.reput_question(task, &entry, &asked) } else { self.look_at_rest(task, &asked)? };
            }
            // Read again: what was just written decides whether the run is ready.
            let Some(now) = self.state.get(&id)? else { continue };
            if let Some((_, asked)) = resting(&now)
                && !waits_for_answer(asked)
            {
                // The thread is told who answered (once), before it is told that the run waits for its turn.
                if asked.answer.is_some() && !asked.said_answer {
                    self.say_answered(task)?;
                }
                let at = asked.answer.as_ref().map(|said| said.at).or(asked.lost).unwrap_or(0);
                ready.push((at, task));
            }
        }
        ready.sort_by_key(|(at, task)| (*at, task.created_at));
        // One run in motion at a time, in the order of the answers.
        for (_, task) in &ready {
            let Some(entry) = self.state.get(&task.id)? else { continue };
            if self.nika.cancel.is_cancelled() {
                break;
            }
            handled |= self.carry_on_rest(task, &entry)?;
            if !self.place_free() {
                // The others wait their turn: each is told once.
                for (_, other) in ready.iter().filter(|(_, other)| other.id != task.id) {
                    self.tell_rest_waits(other)?;
                }
                break;
            }
        }
        Ok(handled)
    }

    /// The question of a run at rest was put and its id was not written (or it was asked again): put it, taking up a
    /// question that exists already. One try a turn.
    fn reput_question(&self, task: &Task, entry: &Entry, asked: &RunAsk) -> bool {
        let Some((pause, _)) = resting(entry) else { return false };
        let Some(_step) = self.gate(None) else { return false };
        match self.rest_ctx(task).put(&pause.run, &asked.title, &asked.detail, &asked.options, Some(&self.nika.cancel)) {
            Put::Open(id) => {
                self.note(&cleaned!("{} asks again on behalf of run {} ({id})", task.id, pause.run));
                true
            }
            Put::Unreached => {
                self.note_limited("rest-ask", &cleaned!("could not put the question of run {} to Nanika; it is tried again at the next turn", pause.run));
                false
            }
            Put::Refused(why) => {
                self.note_limited("rest-ask", &cleaned!("Nanika refused the question of run {}: {}", pause.run, self.nika.cli.redact(&why)));
                false
            }
            Put::Unwritten(why) => {
                self.note_limited("rest-ask", &cleaned!("could not write down the question of run {}: {}", pause.run, self.nika.cli.redact(&why)));
                false
            }
        }
    }

    /// One read of the question a run rests on. True when something was written.
    fn look_at_rest(&self, task: &Task, asked: &RunAsk) -> Outcome<bool> {
        // A question Nanika does not list by its id is looked for in the thread, as the plan question is: found there, it is
        // used; really gone, it counts as taken back (the run is carried on and asks again); not known (the listing failed),
        // it is looked at again at the next turn.
        let question: Approval = match self.look_up(&asked.approval) {
            None => return Ok(false),
            Some(Some(question)) => question,
            Some(None) => match self.search_question(task, &asked.approval) {
                Looked::Found(question) => question,
                Looked::Gone => Approval { id: asked.approval.clone(), status: "cancelled".to_string(), answer: None, answered_by: None, answered_at: None },
                Looked::Unknown => return Ok(false),
            },
        };
        match question.status.as_str() {
            "pending" => Ok(false),
            "answered" => {
                let Some(members) = self.fetch(&members_args(), parse_members) else { return Ok(false) };
                let agent = self.config.agent.trim_start_matches('@');
                let Some(me) = members.iter().find(|member| member.username == agent) else { return Ok(false) };
                let answerer = question.answered_by.as_ref().and_then(|id| members.iter().find(|member| &member.id == id));
                let Some(who) = answerer.filter(|who| self.may_ask(me, who) || me.owner_id.as_deref() == Some(who.id.as_str())) else {
                    let name = answerer.map_or("someone", |member| member.username.as_str());
                    self.note(&cleaned!("{}: the question of its run was answered by {name}, who may not answer; asking again", task.id));
                    self.say(task, &answer_not_allowed_text(name, &self.allowed_names(&members, me)));
                    self.log_answer(&asked.approval, question.answer.as_deref().unwrap_or_default().trim(), name, question.answered_at);
                    self.log_refused(&asked.approval, &format!("{name} may not answer for this agent"));
                    // Asked again by the next look: the id is cleared, the title and the options stay.
                    self.state.update(&task.id, |entry| {
                        if let Some(asked) = entry.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                            asked.approval.clear();
                            asked.put = false;
                        }
                    })?;
                    return Ok(true);
                };
                let said = question.answer.clone().unwrap_or_default();
                // The option that was offered, as the engine offered it (Nanika has commas turned to semicolons).
                let answer = asked.options.iter().find(|option| option.replace(',', ";") == said.trim()).cloned().unwrap_or_else(|| said.trim().to_string());
                let stored = RestAnswer { answer, by: who.username.clone(), at: question.answered_at.unwrap_or_else(now_ms) };
                self.log_answer(&asked.approval, &stored.answer, &stored.by, Some(stored.at));
                self.note(&cleaned!("{}: {} answered the question of its run: {}", task.id, who.username, stored.answer));
                self.state.update(&task.id, |entry| {
                    if let Some(asked) = entry.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                        asked.answer = Some(stored);
                    }
                })?;
                // The thread is told who answered, now, when the answer is taken (not later, when the run is carried on).
                self.say_answered(task)?;
                Ok(true)
            }
            // Taken back or cancelled in Nanika (its person can no longer answer): the run is carried on and asks again.
            _ => {
                self.note(&cleaned!("{}: the question of its run was taken back in Nanika; the run carries on and asks again", task.id));
                self.log_unanswered(&asked.approval);
                self.state.update(&task.id, |entry| {
                    if let Some(asked) = entry.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                        asked.lost = Some(now_ms());
                        asked.approval.clear();
                    }
                })?;
                Ok(true)
            }
        }
    }

    /// Carries a run at rest on, when nothing is in motion and the gate of the hold allows. Otherwise says why it waits,
    /// once. True when the run was handed on.
    pub(crate) fn carry_on_rest(&self, task: &Task, entry: &Entry) -> Outcome<bool> {
        let Some((pause, _)) = resting(entry) else { return Ok(false) };
        let run = pause.run.clone();
        // A loop that drains carries no run on, an answered rest included: it is carried on at the next start.
        if self.draining() {
            return Ok(false);
        }
        match self.place_to_start_for(&task.id) {
            Start::Free => {}
            // Every place is taken (or runs that became ready before it go first): the thread is told once that the run carries on
            // when one is free.
            Start::Full => {
                self.tell_rest_waits(task)?;
                return Ok(false);
            }
            // A place is free, but the Mac has no room beside the runs that go: the loop says so in its log, and the thread is told
            // once, with the reason; the run waits.
            Start::Room(why) => {
                self.say_room_waits(&why);
                self.tell_rest_room(task, &why)?;
                return Ok(false);
            }
        }
        // Behind the gate of the hold: held, the answer is kept and the run carries on after the release.
        let Some(_step) = self.gate(Some(&run)) else {
            if matches!(self.known(false), super::hold::Known::Hold(record) if record.on) {
                self.tell_rest_held(task)?;
            }
            return Ok(false);
        };
        // Written down before anything of the run starts: it is no longer at rest. The answer moves to a field of the entry of
        // its own, beside the pause (a pause that is written over the entry, by a hold that comes on before the run has asked
        // again, cannot take it), and stays there until the gate hands it over, the run starts an attempt without asking, or
        // the run ends.
        self.state.update(&task.id, |own| {
            if let Some(pause) = own.pause.take()
                && let Some(asked) = pause.asked
                && let Some(said) = asked.answer
            {
                own.given = Some(Given { run: pause.run, title: asked.title, answer: said.answer, by: said.by, at: said.at, said: asked.said_answer });
            }
            own.held = false;
        })?;
        // The question it rested on was answered, and the run carries on with the answer.
        if let Some((_, asked)) = resting(entry)
            && asked.answer.is_some()
        {
            self.log_outcome(&asked.approval, AnswerOutcome::of("carried_on", now_ms()));
        }
        self.note(&cleaned!("{}: carrying on run {run} after the question it rested on", task.id));
        self.carry_run(task, &run, entry.carry.as_ref(), None, true)
    }

    /// Says once, in the thread, who answered the question a run rests on, and what ("Answered by joan: keep going"): when
    /// the answer is taken, before any line about its turn or the hold. The identity is made from the task, the run and the
    /// question, so a post that is sent again is never twice; the flag is written after Nanika took the line, and a line Nanika
    /// did not take is said again at the next turn (a carry-on that finds it unsaid leaves it to the run's own link).
    fn say_answered(&self, task: &Task) -> Outcome<()> {
        let Some(entry) = self.state.get(&task.id)? else { return Ok(()) };
        let Some((pause, asked)) = resting(&entry) else { return Ok(()) };
        let Some(said) = asked.answer.as_ref().filter(|_| !asked.said_answer) else { return Ok(()) };
        let id = format!("rest-answered-{}-{}-{}", task.id, pause.run, asked.approval);
        let line = nk_nika::words::answered(&said.by, &said.answer);
        if self.say_with_id(task, &line, &id) {
            self.state.update(&task.id, |own| {
                if let Some(asked) = own.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                    asked.said_answer = true;
                }
            })?;
        }
        Ok(())
    }

    /// Says once, in the thread, that the run carries on when the run that is going now has ended (with more than one place:
    /// when a place is free, and what is going).
    fn tell_rest_waits(&self, task: &Task) -> Outcome<()> {
        if self.places() > 1 {
            // A place is free but what became ready before this run goes first: it is told when every place is taken, with the true count.
            if self.place_free() {
                return Ok(());
            }
            return self.tell_rest_once(task, "next", &text::rest_waits_for_place_text(self.runs_in_motion()), |asked| &mut asked.said_next);
        }
        self.tell_rest_once(task, "next", &text::rest_next_text(), |asked| &mut asked.said_next)
    }

    /// Says once, in the thread, that the run carries on when this Mac has room, with the reason .
    fn tell_rest_room(&self, task: &Task, why: &str) -> Outcome<()> {
        self.tell_rest_once(task, "room", &text::rest_waits_for_room_text(why), |asked| &mut asked.said_room)
    }

    /// Says once, in the thread, that managed work is held, so the run carries on after the release.
    fn tell_rest_held(&self, task: &Task) -> Outcome<()> {
        self.tell_rest_once(task, "held", &text::rest_held_text(), |asked| &mut asked.said_held)
    }

    /// One line of the loop's in the thread of a run at rest, said once (the flag is written after Nanika took it).
    fn tell_rest_once(&self, task: &Task, kind: &str, line: &nk_core::env::Clean, flag: fn(&mut RunAsk) -> &mut bool) -> Outcome<()> {
        let Some(entry) = self.state.get(&task.id)? else { return Ok(()) };
        let Some((pause, asked)) = resting(&entry) else { return Ok(()) };
        let mut probe = asked.clone();
        if *flag(&mut probe) {
            return Ok(());
        }
        let id = format!("rest-{kind}-{}-{}", task.id, pause.run);
        if self.say_with_id(task, line, &id) {
            self.state.update(&task.id, |own| {
                if let Some(asked) = own.pause.as_mut().and_then(|pause| pause.asked.as_mut()) {
                    *flag(asked) = true;
                }
            })?;
        }
        Ok(())
    }
}
