//! The question about a plan, and everything that waits on it.
//!
//! Asking "Run this plan?" is a step that **ends when the question is asked**. The answer is looked
//! for on every turn, the way delivery questions are (`delivery.rs`), so one unanswered question holds
//! nothing up: the next request is planned and asked about, a delivery answer is taken, a closing is
//! finished, a stop for a paused run is seen. Each task is at one stage, and each stage is written down
//! (in the task's [`Carry`]) before the next begins:
//!
//! 1. **planned**: `carry.plan`, with `said` false;
//! 2. **said**: `said` true, and `carry.asked` begun (the question not put yet);
//! 3. **asked**: `carry.asked.approval`, the question's id;
//! 4. **approved**: `carry.approved` (and when, `approved_at`: plans run in the order of the yes);
//! 5. **running**: the task's entry has a run (see `run_mission`).
//!
//! A restart finds each task at its stage and goes on from there without waiting for anyone.
//!
//! **Never two questions for one plan.** `carry.asked.put` is written before `nika ask` is started. A
//! question that may have been put and whose id was not written (the loop died in between) is looked
//! for in the thread before another is asked; so is a plan an older loop said and asked about, which
//! has no marker at all. A question whose answer was used (feedback, a refusal, a cancel) goes into
//! `carry.spent` and is never taken for the open one.
//!
//! **The gate** (`hold.rs`) stands in front of the steps: making a plan, saying it and asking about
//! it, and running it. Looking for an answer is not a step and is not counted as one. An answer that
//! already stands is taken whatever the hold says (`approved` is written); what it allows waits for
//! the release.
//!
//! **One run at a time**, the plan whose `run` came first first. The run goes on a thread of
//! its own (`motion.rs`): while it goes, answers are taken on every turn, and an approved plan waits for it.

use super::hold::StepGuard;
use super::resume::size_from_word;
use super::{Active, IDLE_NOTE, Server, Shown, compose_goal, names};
use crate::approval::{Approval, approvals_args, ask_args_text, parse_asked, parse_listed};
use crate::nika::{Task, members_args, parse_members, tasks_args, parse_tasks};
use crate::deliver::answer_not_allowed_text;

use crate::state::{Carry, Entry, PlanQuestion, SavedPlan};
use crate::text;
use crate::PlanAsk;
use nk_core::env::{Clean, clean};
use nk_core::{FaultKind, Outcome, cleaned};
use nk_plan::{Plan, PlanRequest};

/// How many stages one call of [`Server::advance`] goes through at most. A question that is answered
/// the moment it is put (only a fake `nika` does that) goes on to the next stage in the same call; the
/// bound keeps a loop of refusals from spinning.
const STAGES_AT_MOST: usize = 16;

/// What one task's stage came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing was done: the question is open, the gate held the step, or Nanika did not answer.
    Idle,
    /// Something was done (a plan made or said, a question put, an answer taken).
    Did,
    /// The task was closed (or its entry is gone).
    Closed,
}

/// What looking at an answered or cancelled question came to.
enum Settled {
    /// Nanika did not answer something this needs (the members): looked at again at the next turn.
    Later,
    /// The answer was taken (written down): the stages go on from there.
    Moved,
    /// The task was closed.
    Closed,
}

/// What a search of the thread for a question that may have been put found.
enum Search {
    Found(String),
    Nothing,
    /// The listing failed: nothing is asked until one works.
    Failed,
}

/// What a search of the thread for a question whose id is saved found.
pub(super) enum Looked {
    /// The question is there, with its status.
    Found(Approval),
    /// Nanika's listing does not have it.
    Gone,
    /// The listing failed: no news this turn.
    Unknown,
}

/// The task's carried state when it is somewhere between its plan and its run (a plan being made,
/// said, asked about or approved). `None` for a task that has a run, is being closed, waits for a
/// delivery answer or a hold's release question, or is being answered as a question.
pub(super) fn before_run(entry: &Entry) -> Option<&Carry> {
    if entry.run.is_some() || entry.closing.is_some() || entry.delivery.is_some() || entry.pause.is_some() {
        return None;
    }
    entry.carry.as_ref().filter(|carry| !carry.answering)
}

/// A plan that waits for an answer: not approved yet.
pub(super) fn waits_for_answer(entry: &Entry) -> bool {
    before_run(entry).is_some_and(|carry| !carry.approved)
}

/// The id of the question that is open for this carried state, when there is one.
pub(super) fn open_question(carry: &Carry) -> Option<&str> {
    carry.asked.as_ref().map(|question| question.approval.as_str()).filter(|id| !id.is_empty())
}

/// The plan the saved one stands for.
pub(super) fn plan_of(saved: &SavedPlan) -> Plan {
    Plan { spec: saved.spec.clone(), text: saved.text.clone(), tries: 1, usage: nk_core::Usage::default(), concerns: saved.concerns.clone() }
}

/// Puts `id` among the questions that were dealt with.
fn spend(carry: &mut Carry, id: &str) {
    if !id.is_empty() && !carry.spent.iter().any(|spent| spent == id) {
        carry.spent.push(id.to_string());
    }
}

impl Server<'_> {
    /// How many plans wait for an answer (not approved yet), whatever stage they are at.
    pub(super) fn plans_waiting(&self) -> Outcome<usize> {
        Ok(self.state.all()?.iter().filter(|(_, entry)| waits_for_answer(entry)).count())
    }

    // ------------------------------------------------------------------ every turn

    /// Looks at every task that is between its plan and its run: one read of each open question (no
    /// wait), the answer taken when there is one, and the next stage of each. A task Nanika no longer
    /// lists has its question taken back and its entry removed. True when something was done.
    pub(super) fn poll_plans(&self, listing: &[Task]) -> Outcome<bool> {
        let mut handled = false;
        let mut tasks: Vec<(&Task, Entry)> = Vec::new();
        for (id, entry) in self.state.all()? {
            let listed = listing.iter().find(|task| task.id == id);
            // A request sorted as work that waits for a place, and was cancelled in Nanika meanwhile.
            if entry.sorted.is_some() && entry.carry.is_none() && listed.is_none() {
                self.note(&cleaned!("{id} was closed while it waited for a place among the plans; forgetting it"));
                self.forget_entry(&id, None)?;
                handled = true;
                continue;
            }
            let Some(carry) = before_run(&entry) else { continue };
            // A task with a run in motion is touched by nobody else.
            if self.is_in_motion(&id) {
                continue;
            }
            match listed {
                // Its restart check has not been made (Nanika could not say where its code is): not yet.
                Some(_) if self.unchecked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&id) => {}
                Some(task) => tasks.push((task, entry)),
                None => {
                    // Closed (or cancelled) in Nanika while its question was open or its plan waited. A question
                    // that could not be taken back because Nanika was not reached stays owed.
                    self.note(&cleaned!("{id} was closed while its plan waited; withdrawing its question"));
                    if let Some(question) = open_question(carry) {
                        self.withdraw(question);
                    }
                    self.forget_entry(&id, None)?;
                    self.forget_place_of(&id);
                    self.unchecked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&id);
                    handled = true;
                }
            }
        }
        // In the order the tasks were asked for.
        tasks.sort_by_key(|(task, _)| task.created_at);
        for (task, entry) in tasks {
            if self.nika.cancel.is_cancelled() {
                break;
            }
            handled |= self.plan_turn(task, &entry)?;
        }
        Ok(handled)
    }

    /// One task's turn: look at its open question, then go on from the stage it is at.
    fn plan_turn(&self, task: &Task, entry: &Entry) -> Outcome<bool> {
        let Some(carry) = &entry.carry else { return Ok(false) };
        let mut did = false;
        if let Some(id) = open_question(carry) {
            // One read, never a wait, and not a step: it is taken whatever the hold says.
            let found = match self.look_up(id) {
                Some(Some(approval)) => Some(approval),
                // Nanika answered and has no such question: the thread is searched, and when it is really gone it
                // is a cancelled one (asked once more, then the task is closed with the words).
                Some(None) => match self.search_question(task, id) {
                    Looked::Found(approval) => Some(approval),
                    Looked::Gone => Some(Approval { id: id.to_string(), status: "cancelled".to_string(), answer: None, answered_by: None, answered_at: None }),
                    Looked::Unknown => None,
                },
                None => None,
            };
            if let Some(approval) = found {
                match approval.status.as_str() {
                    "answered" => match self.take_answer(task, carry, &approval)? {
                        Settled::Closed => return Ok(true),
                        Settled::Moved => did = true,
                        Settled::Later => {}
                    },
                    "pending" => {}
                    // Withdrawn or cancelled by Nanika: its person can no longer answer.
                    _ => match self.question_cancelled(task, carry, id)? {
                        Settled::Closed => return Ok(true),
                        Settled::Moved => did = true,
                        Settled::Later => {}
                    },
                }
            }
        }
        match self.advance(task, false)? {
            Step::Closed => Ok(true),
            Step::Did => Ok(true),
            Step::Idle => Ok(did),
        }
    }

    // ------------------------------------------------------------------ the stages

    /// Goes through the stages of one task as far as it can without waiting for anyone: make the plan
    /// (when there is none), say it, ask about it. It ends when the question is open, when the gate
    /// holds a step, when Nanika does not answer, or when the plan is approved. `inside_step` is true when
    /// the caller already holds a counted step (the sorting of a new request).
    pub(crate) fn advance(&self, task: &Task, inside_step: bool) -> Outcome<Step> {
        let mut did = false;
        let mut guard: Option<StepGuard<'_, '_>> = None;
        for _ in 0..STAGES_AT_MOST {
            let Some(entry) = self.state.get(&task.id)? else { return Ok(Step::Closed) };
            if entry.closing.is_some() {
                return Ok(Step::Closed);
            }
            let Some(carry) = entry.carry.clone().filter(|_| before_run(&entry).is_some()) else { return Ok(if did { Step::Did } else { Step::Idle }) };
            let done = if did { Step::Did } else { Step::Idle };
            // An approved plan waits for its turn to run; an open question for its answer. Neither is a step.
            if (carry.approved && carry.plan.is_some()) || (carry.plan.is_some() && open_question(&carry).is_some()) {
                return Ok(done);
            }
            // A loop that drains makes no new plan, says none and asks about none: the task is left as it is.
            if self.draining() {
                return Ok(done);
            }
            // Everything from here is a step: held, the task waits as it is.
            if guard.is_none() && !inside_step {
                match self.gate(None) {
                    Some(step) => guard = Some(step),
                    None => {
                        self.hold_here(task)?;
                        return Ok(done);
                    }
                }
            } else if guard.is_none() && !self.gate_quiet(None) {
                self.hold_here(task)?;
                return Ok(done);
            }
            self.clear_held(task, &entry)?;
            let next = match &carry.plan {
                None => self.make_plan(task, &carry)?,
                Some(saved) if !saved.said => self.say_plan(task, &carry, saved)?,
                Some(saved) => self.ask_plan(task, &carry, saved)?,
            };
            match next {
                Some(Step::Closed) => return Ok(Step::Closed),
                Some(step) => return Ok(if did || step == Step::Did { Step::Did } else { Step::Idle }),
                None => did = true,
            }
        }
        Ok(if did { Step::Did } else { Step::Idle })
    }

    /// Makes the plan with the planner (one call), and writes it down before it is said. `None` to go
    /// on to the next stage.
    fn make_plan(&self, task: &Task, carry: &Carry) -> Outcome<Option<Step>> {
        // The step of making a plan, asked again right before the planner starts.
        if !self.gate_quiet(None) {
            self.hold_here(task)?;
            return Ok(Some(Step::Idle));
        }
        let mut request = PlanRequest::new(compose_goal(&carry.goal, &carry.feedback));
        request.repo = carry.repo.clone();
        // The thread as it was read when the task was sorted, the same for every plan this task has.
        request.thread = carry.thread.clone();
        let size = carry.size.as_deref().and_then(size_from_word);
        let ask = PlanAsk { request, size };
        let mut plan = match (self.plan)(&ask, &self.nika.cancel) {
            Ok(plan) => plan,
            Err(fault) if fault.kind == FaultKind::Cancelled || self.nika.cancel.is_cancelled() => {
                self.stopped_before_run(task)?;
                return Ok(Some(Step::Closed));
            }
            Err(fault) => {
                let say = text::plan_failed_text(&fault.message);
                self.close(task, "error", Some(&say), &say)?;
                return Ok(Some(Step::Closed));
            }
        };
        // When Nanika named the repository and the mission starts from nothing in particular, it starts
        // from the repository's default branch.
        if plan.spec.base.is_none()
            && let Some(path) = carry.repo.as_deref()
            && let Some(branch) = self.default_branch(task, path)
        {
            plan.spec.base = Some(branch);
        }
        let free_text = u32::try_from(carry.feedback.len()).unwrap_or(u32::MAX) < self.config.max_feedback_rounds;
        // Written down before it is said: a stop in between says it on the next start. The plan it
        // replaces took the start it named, and its question, with it, in the same write.
        let saved = SavedPlan { spec: plan.spec.clone(), text: plan.text.clone(), concerns: plan.concerns.clone(), free_text, said: false };
        let written = self.state.update(&task.id, |entry| {
            let carry = entry.carry.get_or_insert_with(Carry::default);
            carry.plan = Some(saved);
            carry.plan_no += 1;
            carry.plan_start = None;
            carry.asked = None;
            carry.approved = false;
            carry.next_said = false;
        });
        if !self.saved(task, "the new plan", written)? {
            return Ok(Some(Step::Closed));
        }
        Ok(None)
    }

    /// Says the saved plan in the thread, and writes down that it was said (and that its question
    /// begins) in one write.
    fn say_plan(&self, task: &Task, carry: &Carry, saved: &SavedPlan) -> Outcome<Option<Step>> {
        // The post goes with an identity made of the task and the count of its plans: sent again, it is never
        // twice. `said` is written only after Nanika took it; a post that did not go through leaves the stage as it
        // was, and nothing is asked about a plan nobody could read.
        let id = format!("plan-{}-{}", task.id, carry.plan_no.max(1));
        match self.show_plan(task, &plan_of(saved), carry.repo.as_deref(), !carry.feedback.is_empty(), saved.free_text, &id)? {
            Shown::Posted => {}
            Shown::Closed => return Ok(Some(Step::Closed)),
            Shown::Held => {
                self.hold_here(task)?;
                return Ok(Some(Step::Idle));
            }
            Shown::Failed => return Ok(Some(Step::Idle)),
        }
        let written = self.state.update(&task.id, |entry| {
            if let Some(carry) = entry.carry.as_mut() {
                if let Some(saved) = carry.plan.as_mut() {
                    saved.said = true;
                }
                if carry.asked.is_none() {
                    carry.asked = Some(PlanQuestion::default());
                }
            }
        });
        if !self.saved(task, "that the plan was shown", written)? {
            return Ok(Some(Step::Closed));
        }
        Ok(None)
    }

    /// Puts the question about the saved plan, once, without waiting, and writes its id down. Before it
    /// is put, a question that may already exist in the thread (the loop died after `nika ask` and before
    /// its id was written, or an older loop asked it) is looked for and taken up instead: never two.
    fn ask_plan(&self, task: &Task, carry: &Carry, saved: &SavedPlan) -> Outcome<Option<Step>> {
        // The step of asking about the plan, asked again right before it: held, the plan stays shown and
        // the task waits.
        if !self.gate_quiet(None) {
            self.hold_here(task)?;
            return Ok(Some(Step::Idle));
        }
        let begun = carry.asked.clone();
        if begun.as_ref().is_none_or(|question| question.put) {
            match self.find_put_question(task, carry) {
                Search::Found(id) => {
                    self.note(&cleaned!("{} has an open question ({id}); waiting on it", task.id));
                    let found_id = id.clone();
                    let written = self.state.update(&task.id, |entry| {
                        if let Some(carry) = entry.carry.as_mut() {
                            let cancelled = carry.asked.as_ref().map_or(0, |question| question.cancelled);
                            carry.asked = Some(PlanQuestion { approval: id, put: true, cancelled });
                        }
                    });
                    if !self.saved(task, "the question about the plan", written)? {
                        return Ok(Some(Step::Closed));
                    }
                    self.log_asked(&task.id, None, "plan", &found_id);
                    return Ok(None);
                }
                Search::Nothing => {}
                Search::Failed => return Ok(Some(Step::Idle)),
            }
        }
        // Written before the question is put: from here on, a question may exist.
        let cancelled = begun.as_ref().map_or(0, |question| question.cancelled);
        let written = self.state.update(&task.id, |entry| {
            if let Some(carry) = entry.carry.as_mut() {
                carry.asked = Some(PlanQuestion { approval: String::new(), put: true, cancelled });
            }
        });
        if !self.saved(task, "that the plan is being asked about", written)? {
            return Ok(Some(Step::Closed));
        }
        // The gate once more, immediately before `nika ask` (the search and the write took time): held, the
        // stage is left as it was.
        if !self.gate_quiet(None) {
            let again = begun.clone();
            let restored = self.state.update(&task.id, |entry| {
                if let Some(carry) = entry.carry.as_mut() {
                    carry.asked = again;
                }
            });
            if !self.saved(task, "that the question was not asked", restored)? {
                return Ok(Some(Step::Closed));
            }
            self.hold_here(task)?;
            return Ok(Some(Step::Idle));
        }
        let card = self.takes_choices().then(crate::choices::plan_card);
        let args = ask_args_text(&names::plan_title(&saved.spec.title), &Clean::empty(), &["run", "stop"], saved.free_text, card.as_ref(), &task.channel_id, &task.thread_root);
        let asked = match self.nika.once(&args).and_then(|out| parse_asked(&out)) {
            Ok(asked) => asked,
            Err(fault) if fault.kind == FaultKind::Cancelled || self.nika.cancel.is_cancelled() => {
                self.stopped_before_run(task)?;
                return Ok(Some(Step::Closed));
            }
            // Nanika answered and refused: asking again would be refused again.
            Err(fault) if crate::nika::nika_answered(&fault.message) => {
                let say = text::ask_failed_text(&self.nika.cli.redact(&fault.message));
                self.close(task, "error", Some(&say), &say)?;
                return Ok(Some(Step::Closed));
            }
            // Nanika could not be reached: one try a turn, no wait inside; the next turn looks in the thread
            // first (the question may have been put) and asks the gate again.
            Err(fault) => {
                self.note(&cleaned!("nika ask failed: {} (the question about the plan of {} is tried again at the next poll)", self.nika.cli.redact(&fault.message), task.id));
                return Ok(Some(Step::Idle));
            }
        };
        let id = asked.id.clone();
        let written = self.state.update(&task.id, |entry| {
            if let Some(question) = entry.carry.as_mut().and_then(|carry| carry.asked.as_mut()) {
                question.approval.clone_from(&id);
            }
        });
        if !self.saved(task, "the question about the plan", written)? {
            return Ok(Some(Step::Closed));
        }
        self.log_asked(&task.id, None, "plan", &id);
        self.note(&cleaned!("{} waits for an answer on whether to run its plan ({id})", task.id));
        // `nika ask` printed the question as it stands: one that is already answered (or cancelled) is taken
        // now, as it would be at the next turn.
        let now = self.state.get(&task.id)?.and_then(|entry| entry.carry);
        let Some(now) = now else { return Ok(Some(Step::Closed)) };
        let settled = match asked.status.as_str() {
            "pending" => return Ok(Some(Step::Did)),
            "answered" => self.take_answer(task, &now, &asked)?,
            _ => self.question_cancelled(task, &now, &id)?,
        };
        match settled {
            Settled::Closed => Ok(Some(Step::Closed)),
            Settled::Moved => Ok(None),
            Settled::Later => Ok(Some(Step::Did)),
        }
    }

    /// Looks in the task's thread for a question about its plan that was put and whose id was not
    /// written down. Newest first; one that was dealt with is never taken for the open one. A search that
    /// fails finds nothing and asks nothing: the next turn tries again.
    fn find_put_question(&self, task: &Task, carry: &Carry) -> Search {
        let listed = match self.nika.once(&approvals_args()).and_then(|out| parse_listed(&out)) {
            Ok(listed) => listed,
            Err(fault) => {
                self.note_limited("plan-search", &cleaned!("could not look for the question about the plan of {}, so it is not asked yet: {}", task.id, self.nika.cli.redact(&fault.message)));
                return Search::Failed;
            }
        };
        // A plan an older loop asked about has no list of spent questions: its feedback is told by its words.
        let by_words = carry.spent.len() < carry.feedback.len();
        let ours = listed.iter().rev().filter(|q| names::is_plan_title(&q.title) && q.thread_root.as_deref() == Some(task.thread_root.as_str()) && !carry.spent.contains(&q.id));
        for question in ours {
            match question.status.as_str() {
                "pending" => return Search::Found(question.id.clone()),
                "answered" => {
                    let answer = question.answer.clone().unwrap_or_default();
                    if by_words && carry.feedback.iter().any(|used| used == answer.trim()) {
                        return Search::Nothing;
                    }
                    return Search::Found(question.id.clone());
                }
                _ => {}
            }
        }
        Search::Nothing
    }

    /// Looks in the thread's listing for the question whose id is saved, when `nika approvals --id` said there
    /// is no such question. A listing that fails says nothing; one that does not have it says it is gone.
    pub(super) fn search_question(&self, task: &Task, id: &str) -> Looked {
        let listed = match self.nika.once(&approvals_args()).and_then(|out| parse_listed(&out)) {
            Ok(listed) => listed,
            Err(fault) => {
                self.note_limited("plan-search", &cleaned!("could not look for the question about the plan of {}: {}", task.id, self.nika.cli.redact(&fault.message)));
                return Looked::Unknown;
            }
        };
        match listed.into_iter().find(|question| question.id == id) {
            Some(q) => Looked::Found(Approval { id: q.id, status: q.status, answer: q.answer, answered_by: q.answered_by, answered_at: q.answered_at }),
            None => Looked::Gone,
        }
    }

    // ------------------------------------------------------------------ an answer

    /// Takes the answer to the question about the plan, only from someone who may ask this agent for work
    /// (the rule the delivery question keeps; the owner may always answer). An answer from anyone else is not
    /// an answer: the thread is told who may answer, the question is spent, and it is asked again. `run`
    /// approves (written down, with when); free text is feedback while it is invited and ends the plan (the
    /// next stage plans again); anything else stops the task. An answer that stands is taken whatever the hold
    /// says: only what it allows waits for the release.
    fn take_answer(&self, task: &Task, carry: &Carry, approval: &Approval) -> Outcome<Settled> {
        let Some(members) = self.fetch(&members_args(), parse_members) else { return Ok(Settled::Later) };
        let agent = self.config.agent.trim_start_matches('@');
        let Some(me) = members.iter().find(|member| member.username == agent) else { return Ok(Settled::Later) };
        let answerer = approval.answered_by.as_ref().and_then(|id| members.iter().find(|member| &member.id == id));
        let Some(who) = answerer.filter(|who| self.may_ask(me, who) || me.owner_id.as_deref() == Some(who.id.as_str())) else {
            let name = answerer.map_or("someone", |member| member.username.as_str());
            self.note(&cleaned!("{} was answered by {name}, who may not answer; asking again", task.id));
            self.say(task, &answer_not_allowed_text(name, &self.allowed_names(&members, me)));
            self.log_answer(&approval.id, approval.answer.as_deref().unwrap_or_default().trim(), name, approval.answered_at);
            self.log_refused(&approval.id, &format!("{name} may not answer for this agent"));
            let id = approval.id.clone();
            let cancelled = carry.asked.as_ref().map_or(0, |question| question.cancelled);
            let written = self.state.update(&task.id, |entry| {
                if let Some(carry) = entry.carry.as_mut() {
                    spend(carry, &id);
                    carry.asked = Some(PlanQuestion { approval: String::new(), put: false, cancelled });
                }
            });
            return Ok(if self.saved(task, "that the answer was refused", written)? { Settled::Moved } else { Settled::Closed });
        };
        let by = who.username.clone();
        let answer = approval.answer.clone().unwrap_or_default();
        let said = answer.trim();
        let id = approval.id.clone();
        self.log_answer(&id, said, &by, approval.answered_at);
        if said.eq_ignore_ascii_case("run") {
            self.note(&cleaned!("{} approved by {by}", task.id));
            let at = approval.answered_at.unwrap_or_else(nk_core::now_ms);
            // Written before the run is started (or waits for the hold): after a restart, or after the
            // release, the plan runs without being asked about again.
            let written = self.state.update(&task.id, |entry| {
                if let Some(carry) = entry.carry.as_mut() {
                    spend(carry, &id);
                    carry.asked = None;
                    carry.approved = true;
                    carry.approved_at = at;
                    carry.next_said = false;
                }
            });
            // Decided at this turn: does the thread have to be told that this yes waits (`tell_waiting`)?
            self.fresh_yes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(task.id.clone());
            return Ok(if self.saved(task, "that the plan was approved", written)? { Settled::Moved } else { Settled::Closed });
        }
        // Free text is feedback only while it is invited. Anything else that is not `run` stops the task:
        // nothing runs unless somebody said run.
        let invited = carry.plan.as_ref().is_some_and(|saved| saved.free_text);
        if !said.is_empty() && !said.eq_ignore_ascii_case("stop") && invited {
            // Planned again: the new plan's question names itself on this record when it is asked (`StateFile::answer_asked`).
            self.log_outcome(&id, crate::state::AnswerOutcome::of("planned_again", nk_core::now_ms()));
            let mut kept = carry.feedback.clone();
            kept.push(said.to_string());
            // The plan that was just answered is spent: the next stage plans again. The plan and the start
            // it named go in the same write, so a failed write can never leave the old start behind for a
            // revised plan. A write that fails is said in the thread before the loop stops.
            let written = self.state.update(&task.id, |entry| {
                let carry = entry.carry.get_or_insert_with(Carry::default);
                spend(carry, &id);
                carry.feedback = kept;
                carry.plan = None;
                carry.plan_start = None;
                carry.approved = false;
                carry.asked = None;
            });
            return Ok(if self.saved(task, "your feedback on the plan", written)? { Settled::Moved } else { Settled::Closed });
        }
        self.log_outcome(&id, crate::state::AnswerOutcome { by: Some(by.clone()), ..crate::state::AnswerOutcome::of("stopped", nk_core::now_ms()) });
        let say = text::stopped_text(&by);
        self.close(task, "cancelled", Some(&say), &say)?;
        Ok(Settled::Closed)
    }


    /// Nanika withdrew or cancelled the question (its person can no longer answer): it is asked once more;
    /// when that one is cancelled too, the task is closed with words that say nobody who may answer could be
    /// asked.
    fn question_cancelled(&self, task: &Task, carry: &Carry, id: &str) -> Outcome<Settled> {
        let cancelled = carry.asked.as_ref().map_or(0, |question| question.cancelled) + 1;
        self.log_unanswered(id);
        if cancelled >= 2 {
            self.note(&cleaned!("{}: Nanika cancelled the question about its plan twice; closing it", task.id));
            let say = text::nobody_to_ask_text();
            self.close(task, "error", Some(&say), &say)?;
            return Ok(Settled::Closed);
        }
        self.note(&cleaned!("{}: Nanika cancelled the question about its plan ({id}); asking once more", task.id));
        let written = self.state.update(&task.id, |entry| {
            if let Some(carry) = entry.carry.as_mut() {
                spend(carry, id);
                carry.asked = Some(PlanQuestion { approval: String::new(), put: false, cancelled });
            }
        });
        Ok(if self.saved(task, "that the question was cancelled", written)? { Settled::Moved } else { Settled::Closed })
    }

    // ------------------------------------------------------------------ the run

    /// When nothing is running, runs the approved plan whose `run` came first (on this thread, to its end).
    /// Held, it waits for the release as it does today. True when a run was done.
    pub(super) fn run_next_approved(&self, listing: &[Task], inside_step: bool) -> Outcome<bool> {
        // A loop that drains starts no run: an approved plan stays approved for the next start.
        if self.draining() {
            return Ok(false);
        }
        let ready = self.approved_in_order(listing)?;
        // An approved plan takes a free place, in the order of the yes: with as many runs in motion as the setting allows it
        // waits for one to end (with 1, that is the one run), and beside another run it also waits for room on this Mac.
        let mut started = false;
        if let Some((_, _, task, entry)) = ready.iter().find(|(_, _, task, _)| !self.is_in_motion(&task.id))
            && !self.cannot_start_now_for(&task.id)
        {
            started = self.start_approved(task, entry, inside_step)?;
        }
        // A yes taken at this turn that has to wait says why, once (the runs in motion, the runs before it, the hold, the Mac).
        self.tell_waiting(&ready)?;
        Ok(started)
    }

    /// The approved plans, in the order of the yes (the time Nanika gives the answer, then when the task was asked
    /// for): the one that runs next first. A plan whose place was not checked after a restart is not among them.
    fn approved_in_order<'t>(&self, listing: &'t [Task]) -> Outcome<Vec<(u64, u64, &'t Task, Entry)>> {
        let mut ready: Vec<(u64, u64, &Task, Entry)> = Vec::new();
        for (id, entry) in self.state.all()? {
            let Some(carry) = before_run(&entry) else { continue };
            if !carry.approved || carry.plan.is_none() {
                continue;
            }
            // A plan whose place has not been checked after a restart is not run from the saved place.
            if self.unchecked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&id) {
                continue;
            }
            if let Some(task) = listing.iter().find(|task| task.id == id) {
                ready.push((carry.approved_at, task.created_at, task, entry.clone()));
            }
        }
        ready.sort_by(|a, b| (a.0, a.1, &a.2.id).cmp(&(b.0, b.1, &b.2.id)));
        Ok(ready)
    }

    /// Starts the approved plan `entry` of `task` (nothing is in motion). True when its run was handed on.
    fn start_approved(&self, task: &Task, entry: &Entry, inside_step: bool) -> Outcome<bool> {
        let Some(carry) = entry.carry.clone() else { return Ok(false) };
        let Some(saved) = carry.plan.clone() else { return Ok(false) };
        // The step of running the plan. Held: the plan stays approved in the entry and runs after the
        // release without asking again.
        let _step = if inside_step {
            if !self.gate_quiet(None) {
                self.hold_here(task)?;
                return Ok(false);
            }
            None
        } else {
            match self.gate(None) {
                Some(step) => Some(step),
                None => {
                    self.hold_here(task)?;
                    return Ok(false);
                }
            }
        };
        self.clear_held(task, entry)?;
        let _active = Active::new(&self.screen);
        self.run_mission(task, &plan_of(&saved), carry.repo.as_deref(), None)?;
        Ok(true)
    }

    /// A yes that has to wait says why in its thread, once, **at the turn it was taken or not at all**: it is never
    /// said later because a run happened to start (`fresh_yes` holds the tasks whose yes was taken since the last
    /// decision; a plan approved before a restart is in no such list). The reason is the true one:
    /// - the hold is on: "Taken. Managed work is held, so this waits for the release." (a hold does not post a
    ///   line of its own for an approved plan, so nothing else is in the thread);
    /// - a run is in motion, or runs and plans come before it: "Taken. This runs next, ..." for the first in line,
    ///   or how many are before it. The runs that wait their turn (carried on at a start) go first and are counted.
    ///
    /// The line goes with the identity `next-<task>-<plan number>` so that it can never appear twice, and what
    /// was said is written down. A plan whose run starts in the same turn says nothing.
    fn tell_waiting(&self, ready: &[(u64, u64, &Task, Entry)]) -> Outcome<()> {
        let held = matches!(self.known(false), super::hold::Known::Hold(record) if record.on);
        // How many places are free: a plan with that many runs and plans before it starts now, the others wait.
        let free = self.places().saturating_sub(self.runs_in_motion());
        // What the Mac said at THIS turn, when a start beside another run was wanted (it is never read here: a read is made only
        // where a start is wanted, `cannot_start_now`).
        let room = self.room_read_this_turn();
        // With more than one place, what waits for a place goes in the order it became ready: a plan's position is its place in that line.
        let line = if self.places() > 1 { self.ready_line() } else { Vec::new() };
        // The runs that wait their turn (carried on at a start, or at rest and answered) go before any plan.
        let mut before = self.queued_runs() + self.rests_ready();
        for (_, _, task, entry) in ready {
            if self.is_in_motion(&task.id) {
                // Its run starts at the turn its yes was taken: nothing to say.
                self.fresh_yes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&task.id);
                continue;
            }
            let Some(carry) = entry.carry.as_ref() else { continue };
            let position = line.iter().position(|ready| ready.task == task.id).unwrap_or(before);
            before += 1;
            let fresh = self.fresh_yes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&task.id);
            if !fresh {
                continue;
            }
            let due = held || position >= free || room.is_some();
            if !due || carry.next_said {
                // With one place a yes that is not due now is never told (as it always was). With more, a yes that would start at the
                // next turn stays fresh until it has started or been told: if the Mac goes bad, or a run that became ready first takes
                // the place, it is told then, and not left to wait in silence.
                if self.places() == 1 || carry.next_said {
                    self.fresh_yes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&task.id);
                }
                continue;
            }
            let id = format!("next-{}-{}", task.id, carry.plan_no.max(1));
            let line = if held {
                text::yes_held_text()
            } else if self.places() == 1 {
                // The words of the loop that keeps one run in motion, to the letter.
                text::yes_waits_text(position)
            } else if position >= free {
                text::yes_waits_for_place_text(self.runs_in_motion(), position)
            } else if let Some(why) = &room {
                text::yes_waits_for_room_text(why, position)
            } else {
                text::yes_waits_for_place_text(self.runs_in_motion(), position)
            };
            if self.say_with_id(task, &line, &id) {
                self.state.update(&task.id, |own| {
                    if let Some(carry) = own.carry.as_mut() {
                        carry.next_said = true;
                    }
                })?;
                self.fresh_yes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&task.id);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ what the agent says

    /// The agent's note while only questions wait: `blocked`, with how many plans wait for an answer. When
    /// none do any more, the note this set is replaced by the idle one. While a run goes on the note is
    /// the run's (this is only called at the end of a turn), and a hold that cannot be read keeps its own.
    pub(super) fn say_plans_wait(&self) {
        let Ok(all) = self.state.all() else { return };
        let open = all.iter().filter(|(_, entry)| waits_for_answer(entry) && before_run(entry).is_some_and(|carry| open_question(carry).is_some())).count();
        // The runs that rest on a question they asked and wait for its answer.
        let resting = self.runs_waiting_for_answer();
        // While a run is in motion the state is the run's, and the note carries the run's words and, after them,
        // how many plans wait and how many runs wait for an answer (`motion.rs`).
        if let Some(words) = self.motion_words() {
            if self.draining() {
                self.say_draining_note(words);
                return;
            }
            // The approved plans that wait for their turn (the run in motion is not one of them).
            let next = all.iter().filter(|(id, entry)| !self.is_in_motion(id) && before_run(entry).is_some_and(|carry| carry.approved && carry.plan.is_some())).count();
            self.say_motion_note(words, open, next, resting);
            return;
        }
        // The note of a paused run (or of a hold that cannot be read) is the one a person needs: it is never replaced.
        // A run at rest on a question is not paused for the hold: its words are below.
        if all.iter().any(|(_, entry)| entry.pause.as_ref().is_some_and(|pause| pause.paused && pause.asked.is_none())) {
            return;
        }
        // Nothing in motion and a run at rest on a question: `blocked` with the reason `question`, and the question, as
        // the Nanika link says it while a run waits; the plans that wait for an answer are added to it.
        if resting > 0
            && let Some(title) = self.first_resting_title()
        {
            let mut note = cleaned!("waiting for an answer: {title}");
            if resting > 1 {
                note = cleaned!("{note}; {}", text::runs_wait_text(resting));
            }
            if open > 0 {
                note = cleaned!("{note}; {}", text::plans_wait_text(open));
            }
            let note = note.clip(super::NOTE_MAX);
            let told = self.agent_told.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            let have = matches!(&told, Some((state, said)) if state == "blocked" && *said == note.as_str());
            let cannot_read = matches!(&told, Some((_, said)) if said.starts_with("cannot read the hold"));
            if !have && !cannot_read {
                self.agent_send("blocked", Some("question"), &note, None, None);
            }
            return;
        }
        // Managed work is held and nothing is in motion: the note says what waits for the release, when something does (an
        // approved plan, or a run at rest whose answer came), and is given back as the idle note when nothing does any more.
        let told = self.agent_told.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let held = matches!(self.known(false), super::hold::Known::Hold(record) if record.on);
        let waiting_plans = all.iter().filter(|(id, entry)| !self.is_in_motion(id) && before_run(entry).is_some_and(|carry| carry.approved && carry.plan.is_some())).count();
        let waiting_runs = self.rests_ready();
        if held && waiting_plans + waiting_runs > 0 {
            let note = text::held_wait_text(waiting_plans, waiting_runs).clip(super::NOTE_MAX);
            if !matches!(&told, Some((state, said)) if state == "idle" && *said == note.as_str()) {
                self.agent("idle", &note, None);
            }
            return;
        }
        if let Some((state, said)) = &told
            && state == "idle"
            && said.starts_with(text::HELD_WAIT_START)
            && !said.starts_with("managed work is held; run ")
        {
            self.agent("idle", &clean(IDLE_NOTE), None);
            return;
        }
        let ours = |said: &str| said.ends_with("for an answer") || said.starts_with("waiting for an answer:") || said.contains("wait for an answer") || said.contains("waits for an answer");
        if open > 0 {
            let note = text::plans_wait_text(open).clip(super::NOTE_MAX);
            match &told {
                Some((state, said)) if state == "blocked" && *said == note.as_str() => {}
                Some((_, said)) if said.starts_with("cannot read the hold") || said.starts_with("managed work is held") => {}
                _ => self.agent("blocked", &note, None),
            }
        } else if let Some((state, said)) = &told
            && state == "blocked"
            && ours(said)
        {
            self.agent("idle", &clean(IDLE_NOTE), None);
        }
    }

    // ------------------------------------------------------------------ a loop that is stopped

    /// A loop that cannot carry tasks over a restart (no way to resume a run) closes, when it is stopped,
    /// every task that waits between its plan and its run, and takes its question back: nothing is left
    /// open for a loop that will not look for it again. One that carries tasks on leaves them as they are.
    pub(crate) fn wind_down(&self) {
        if self.carry() {
            return;
        }
        let Ok(all) = self.state.all() else { return };
        let waiting: Vec<(String, Entry)> = all.into_iter().filter(|(_, entry)| before_run(entry).is_some()).collect();
        if waiting.is_empty() {
            return;
        }
        let Some(listing) = self.fetch(&tasks_args(), parse_tasks) else { return };
        for (id, entry) in waiting {
            let Some(task) = listing.iter().find(|task| task.id == id) else { continue };
            if let Some(question) = entry.carry.as_ref().and_then(open_question) {
                self.withdraw(question);
            }
            let _ = self.stopped_before_run(task);
        }
    }

    /// Takes the open question of a plan back, and puts it among the spent ones (the plan is dropped).
    pub(super) fn drop_plan_question(&self, task: &Task, carry: &Carry) -> Outcome<()> {
        if let Some(question) = open_question(carry) {
            self.withdraw(question);
        }
        let open = open_question(carry).map(str::to_string);
        self.state.update(&task.id, |entry| {
            if let Some(carry) = entry.carry.as_mut() {
                if let Some(id) = &open {
                    spend(carry, id);
                }
                carry.asked = None;
                carry.approved = false;
                carry.approved_at = 0;
            }
        })
    }
}
