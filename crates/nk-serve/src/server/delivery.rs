//! After an accepted run: ask how to deliver its change, in the task's thread, and do it
//! when an allowed person answers.
//!
//! The question is asked without waiting (`nika ask` with no `--wait`). Its id is kept in
//! the state file with the task, and every poll looks at `nika approvals` for the answer, so
//! other tasks are served meanwhile and a restart picks the question up again. Nothing is
//! merged, pushed or opened until somebody who may ask the agent for work has answered. A
//! delivery that is refused or fails never turns the accepted run into a failed task: the
//! branch stays and the message says how to deliver by hand.

use super::{IDLE_NOTE, Server, names};
use crate::DeliverSetting;
use crate::approval::{Approval, ask_args, parse_asked, withdraw_args};
use crate::choices;
use crate::nika::{Task, members_args, parse_members};
use crate::deliver::{self, Choice, Done};
use crate::state::PendingDelivery;
use nk_core::env::{Clean, clean};
use nk_core::{Event, EventKind, FaultKind, Outcome, RunId, RunSummary, cleaned};
use nk_nika::Arg;
use std::path::Path;

/// The title the delivery question had before names were put in it, and still has when the run's name is not known. The loop
/// keeps the id of a delivery question and finds it by that, never by its title.
pub(super) const DELIVER_TITLE: &str = "Deliver this change?";

impl Server<'_> {
    /// Called with the closing message of an accepted run. When the run left a change and the
    /// settings allow delivering it, takes the task from here and returns true: the task is
    /// either closed (a patch was written, nothing could be offered) or parked, blocked,
    /// waiting for an answer. Returns false when the caller should close the task as before.
    pub(super) fn after_accepted(&self, task: &Task, summary: &RunSummary, result: &Clean) -> Outcome<bool> {
        if self.config.deliver == DeliverSetting::Never {
            return Ok(false);
        }
        let Some(branch) = recorded_branch(&summary.log_path) else { return Ok(false) };
        let run = summary.run.to_string();
        let log = summary.log_path.clone();

        if self.config.deliver == DeliverSetting::Patch {
            // The patch is a delivery step: it is owed (written down first) and done behind the gate, now or
            // after the release.
            let pending = PendingDelivery {
                approval: String::new(),
                run,
                log,
                branch,
                summary: result.to_string(),
                offer: String::new(),
                offered: Vec::new(),
                asked_at_ms: nk_core::now_ms(),
                auto: true,
            };
            self.state.update(&task.id, |entry| {
                entry.delivery = Some(pending.clone());
                entry.delivery_words = None;
            })?;
            self.say(task, result);
            self.settle(task, &pending)?;
            return Ok(true);
        }

        let offer = deliver::assess(&log, &self.config.delivery);
        if offer.available.is_empty() {
            let line = deliver::nothing_to_offer_text(&offer, &run);
            self.say(task, result);
            self.say(task, &line);
            self.close(task, "done", None, &deliver::with_delivery(result, &line))?;
            return Ok(true);
        }
        let answerers = self.answerer_names();
        let words = deliver::words_of(&offer, &answerers);
        let pending = PendingDelivery {
            approval: String::new(),
            run,
            log,
            branch,
            summary: result.to_string(),
            offer: deliver::offer_text(&offer, &answerers).to_string(),
            offered: offer.buttons(),
            asked_at_ms: nk_core::now_ms(),
            auto: false,
        };
        // Written down first: whatever happens next, a restart finds the task waiting.
        self.state.update(&task.id, |entry| {
            entry.delivery = Some(pending);
            entry.delivery_words = Some(words);
        })?;
        self.say(task, result);
        self.mark(&task.id, "blocked", None);
        self.ask_delivery(task)?;
        self.agent("idle", &clean(IDLE_NOTE), None);
        Ok(true)
    }

    /// The usernames who may answer, for the words in the question.
    fn answerer_names(&self) -> Vec<String> {
        let agent = self.config.agent.trim_start_matches('@');
        match self.fetch(&members_args(), parse_members) {
            Some(members) => match members.iter().find(|m| m.username == agent) {
                Some(me) => self.allowed_names(&members, me),
                None => self.config.allow.clone(),
            },
            None => self.config.allow.clone(),
        }
    }

    /// Puts the delivery question for `task`: asks without waiting, keeps the question's id,
    /// and says in the thread, in one short line, what the task waits for (the card holds what each
    /// choice would do). True when it was asked. When Nanika does not answer
    /// the id stays empty and the next poll tries again. (A stop that arrives while the
    /// question is being made can leave one open question that nobody listens to: it is
    /// harmless, and a restart asks a fresh one.)
    fn ask_delivery(&self, task: &Task) -> Outcome<bool> {
        let Some(entry) = self.state.get(&task.id)? else { return Ok(false) };
        let name = names::entry_name(&entry);
        let words = entry.delivery_words.clone();
        let Some(pending) = entry.delivery else { return Ok(false) };
        // The delivery question is a step: held, it stays unasked (the id empty) and each poll looks again.
        if !self.gate_quiet(Some(&pending.run)) {
            return Ok(false);
        }
        let labels: Vec<&str> = pending.offered.iter().map(|choice| choice.label()).collect();
        // What the state file kept is text again: it is cleaned before it is sent.
        let offer = clean(&pending.offer);
        // What each way does, from the words kept with the entry; an entry an older loop wrote has none, and a `nika` that does not
        // take the flags is not sent them.
        let card = words.and_then(|words| choices::delivery_card(&pending.offered, &words)).filter(|_| self.takes_choices());
        let args = ask_args(&names::delivery_title(&name), &offer.clip(9_000), &labels, card.as_ref(), &task.channel_id, &task.thread_root);
        // One try a turn with no wait inside (the gate was asked just above): a failure is tried again at the
        // next poll, which asks the gate again.
        let asked = match self.ask_naming_run(&args, &pending.run).and_then(|out| parse_asked(&out)) {
            Ok(asked) => asked,
            Err(fault) => {
                self.note(&cleaned!("nika ask failed: {} (the delivery question of {} is tried again at the next poll)", self.nika.cli.redact(&fault.message), task.id));
                return Ok(false);
            }
        };
        self.state.update(&task.id, |entry| {
            if let Some(delivery) = entry.delivery.as_mut() {
                delivery.approval.clone_from(&asked.id);
            }
        })?;
        self.log_asked(&task.id, Some(&pending.run), "delivery", &asked.id);
        // The card is the only place the offer is said. The thread gets one short line, so that anyone
        // reading it knows what the task waits for.
        self.say(task, &deliver::waiting_text(&self.answerer_names()));
        self.note(&cleaned!("{} is waiting for an answer on how to deliver run {}", task.id, pending.run));
        Ok(true)
    }

    /// Puts a question about `run` (one try, no wait): with `--run <id>` when this `nika` takes the flag
    /// (asked once at the start), so the phone shows the question under that run. When Nanika refuses the run
    /// (not found, not this agent's), the same question is asked once more without it, and the log says so: a
    /// question that does not name its run is better than none. A Nanika that cannot be reached is not a refusal.
    pub(super) fn ask_naming_run(&self, args: &[Arg], run: &str) -> Outcome<String> {
        let takes = self.takes_run();
        if !takes {
            return self.nika.once(args);
        }
        let mut named = args.to_vec();
        named.push(Arg::literal("--run"));
        named.push(Arg::exact(run));
        match self.nika.once(&named) {
            Err(fault) if crate::nika::nika_answered(&fault.message) => {
                self.note(&cleaned!("Nanika refused the run {run} for a question ({}); asking it without the run", self.nika.cli.redact(&fault.message)));
                self.nika.once(args)
            }
            other => other,
        }
    }

    /// Whether this `nika` takes `--run` on `ask`: the program is asked once (its help), and the answer is kept for the
    /// life of the loop.
    pub(super) fn takes_run(&self) -> bool {
        self.ask_flags().run
    }

    /// Whether this `nika` takes `--choices` (with `--summary` and `--about`) on `ask`, from the same single look at its help.
    /// One that does not is asked as it was without choice cards: no flag is sent.
    pub(super) fn takes_choices(&self) -> bool {
        self.ask_flags().choices
    }

    /// What `ask` takes of the flags this loop adds to a question: the program is asked once (its help), the answer is kept for the
    /// life of the loop, and the log says once what the loop will do about each.
    fn ask_flags(&self) -> nk_nika::AskFlags {
        *self.ask_run.get_or_init(|| {
            let flags = self.nika.cli.ask_flags();
            self.note(&cleaned!("{}", if flags.run { "this nika takes --run on ask: delivery, release and run questions name their run" } else { "this nika does not take --run on ask: questions do not name their run" }));
            self.note(&cleaned!(
                "{}",
                if flags.choices {
                    "this nika takes --choices on ask: questions say what each answer does"
                } else {
                    "this nika does not take --choices on ask: questions are asked as before, without what each answer does"
                }
            ));
            flags
        })
    }

    /// Asks the question again after an answer that could not be used.
    fn ask_again(&self, task: &Task) -> Outcome<bool> {
        self.state.update(&task.id, |entry| {
            if let Some(delivery) = entry.delivery.as_mut() {
                delivery.approval.clear();
            }
        })?;
        self.ask_delivery(task)?;
        Ok(true)
    }

    /// One look at every delivery question that is open: settles the ones that were answered
    /// and drops the ones whose task is gone. True when something was settled or asked.
    pub(super) fn poll_deliveries(&self, listing: &[Task]) -> Outcome<bool> {
        let mut waiting = Vec::new();
        for (id, entry) in self.state.all()? {
            let Some(pending) = entry.delivery else { continue };
            match listing.iter().find(|task| task.id == id) {
                Some(task) => waiting.push((task, pending)),
                None => {
                    self.note(&cleaned!("{id} was closed while its delivery question was open; withdrawing the question"));
                    if !pending.approval.is_empty() {
                        let _ = self.send_command(&withdraw_args(&pending.approval));
                        self.log_unanswered(&pending.approval);
                    }
                    self.forget_entry(&id, None)?;
                }
            }
        }
        let mut handled = false;
        for (task, pending) in &waiting {
            handled |= self.settle(task, pending)?;
        }
        Ok(handled)
    }

    /// What to do about one open question: ask it if it was never asked, give up on it when it
    /// is too old, or look at what Nanika says about it.
    fn settle(&self, task: &Task, pending: &PendingDelivery) -> Outcome<bool> {
        // Settling an answer, and acting on it, are steps: held, nothing is looked at or done, and the
        // question does not run out meanwhile (the time it waited under the hold is given back when the
        // hold is released). A run someone let carry on is not held.
        let Some(_step) = self.gate(Some(&pending.run)) else { return Ok(false) };
        // The gate may have read the release of the hold just now, which credits the time the question waited
        // under it: what is judged is the question as it is in the state file after that, not the snapshot
        // this look began with.
        let Some(pending) = &self.state.get(&task.id)?.and_then(|entry| entry.delivery) else { return Ok(false) };
        if pending.auto {
            // The patch the settings ask for by themselves: no question, and nothing that runs out.
            let done = deliver::carry_out(&pending.log, Choice::Patch, &pending.run, &pending.branch, &self.config.delivery);
            self.record(&RunId::from(pending.run.as_str()), &done);
            return self.finish_delivery(task, pending, &done.line);
        }
        if pending.asked_at_ms == 0 {
            // Written by an older loop: its age is counted from now.
            let now = nk_core::now_ms();
            self.state.update(&task.id, |entry| {
                if let Some(delivery) = entry.delivery.as_mut() {
                    delivery.asked_at_ms = now;
                }
            })?;
        } else if self.too_old(pending) {
            return self.expire(task, pending);
        }
        if pending.approval.is_empty() {
            return self.ask_delivery(task);
        }
        let Some(found) = self.look_up(&pending.approval) else { return Ok(false) };
        let Some(approval) = found else { return Ok(false) };
        match approval.status.as_str() {
            "pending" => Ok(false),
            "answered" => self.answered(task, pending, &approval),
            // Cancelled or withdrawn: nobody will answer it.
            _ => {
                self.log_unanswered(&pending.approval);
                self.finish_delivery(task, pending, &deliver::closed_unanswered_text(&pending.run, &pending.branch))
            }
        }
    }

    /// Whether the question has been open longer than the loop waits for an answer.
    fn too_old(&self, pending: &PendingDelivery) -> bool {
        let waited = nk_core::now_ms().saturating_sub(pending.asked_at_ms);
        u128::from(waited) > self.config.deliver_wait.as_millis()
    }

    /// Nobody answered in time: the question is withdrawn, the thread is told the change stays
    /// on its branch (and how to deliver it by hand), and the task is closed done.
    fn expire(&self, task: &Task, pending: &PendingDelivery) -> Outcome<bool> {
        self.note(&cleaned!("{} waited too long for a delivery answer; withdrawing the question", task.id));
        if !pending.approval.is_empty() {
            let _ = self.send_command(&withdraw_args(&pending.approval));
            self.log_outcome(&pending.approval, crate::state::AnswerOutcome::of("expired", nk_core::now_ms()));
        }
        let hours = self.config.deliver_wait.as_secs() / 3600;
        self.finish_delivery(task, pending, &deliver::expired_text(&pending.run, &pending.branch, hours))
    }

    /// Acts on an answer: only from somebody who may ask the agent for work, and only one of
    /// the offered choices. Anything else gets a short reply and the question is asked again.
    fn answered(&self, task: &Task, pending: &PendingDelivery, approval: &Approval) -> Outcome<bool> {
        let Some(members) = self.fetch(&members_args(), parse_members) else { return Ok(false) };
        let agent = self.config.agent.trim_start_matches('@');
        let Some(me) = members.iter().find(|m| m.username == agent) else { return Ok(false) };
        let answerer = approval.answered_by.as_ref().and_then(|id| members.iter().find(|m| &m.id == id));
        let Some(who) = answerer.filter(|who| self.may_ask(me, who)) else {
            let name = answerer.map_or("someone", |m| m.username.as_str());
            self.note(&cleaned!("{} was answered by {name}, who may not answer; asking again", task.id));
            self.say(task, &deliver::answer_not_allowed_text(name, &self.allowed_names(&members, me)));
            self.log_answer(&approval.id, approval.answer.as_deref().unwrap_or_default().trim(), name, approval.answered_at);
            self.log_refused(&approval.id, &format!("{name} may not answer for this agent"));
            return self.ask_again(task);
        };
        let answer = approval.answer.clone().unwrap_or_default();
        self.log_answer(&approval.id, answer.trim(), &who.username, approval.answered_at);
        let Some(choice) = Choice::from_answer(&answer, &pending.offered) else {
            self.say(task, &deliver::answer_not_understood_text(&answer));
            self.log_refused(&approval.id, "not one of the answers offered");
            return self.ask_again(task);
        };
        self.note(&cleaned!("{} delivery: {} chose {}", task.id, who.username, choice.label()));
        let done = deliver::carry_out(&pending.log, choice, &pending.run, &pending.branch, &self.config.delivery);
        self.log_came(&approval.id, &done.came);
        self.record(&RunId::from(pending.run.as_str()), &done);
        self.finish_delivery(task, pending, &done.line)
    }

    /// Says what happened in the thread and closes the task as done, with the same line in
    /// its result. The run was accepted, so the task is done whatever the delivery did.
    fn finish_delivery(&self, task: &Task, pending: &PendingDelivery, line: &Clean) -> Outcome<bool> {
        self.say(task, line);
        self.close(task, "done", None, &deliver::with_delivery(&pending.summary, line))?;
        Ok(true)
    }

    /// Tells the Nanika server how the run was delivered (`nika run delivered`). Only when runs
    /// are uploaded, since otherwise the server does not know the run. A `nika` without the
    /// command gives one warning and nothing else changes; an outage is retried.
    fn record(&self, run: &RunId, done: &Done) {
        let Some(record) = &done.record else { return };
        if !self.config.upload {
            return;
        }
        let mut tries = 0;
        loop {
            match self.nika.cli.record_delivery(run, record.how, record.target.as_deref(), record.address.as_ref()) {
                Ok(()) => return,
                Err(fault) => {
                    let message = self.nika.cli.redact(&fault.message);
                    let too_old = message.to_lowercase().contains("unknown run command");
                    if too_old || fault.kind == FaultKind::Cancelled || tries >= self.config.retries {
                        let why = if too_old { clean("this `nika` program has no `run delivered` command (it is too old)") } else { message };
                        self.note(&cleaned!("could not record the delivery of {run} in Nanika: {why}"));
                        return;
                    }
                    tries += 1;
                    if !self.nika.sleep(self.nika.pause) {
                        return;
                    }
                }
            }
        }
    }
}

/// The branch a run's change is on, when its log shows a workspace on a branch and at least
/// one recorded change. `None` for a run that changed nothing or had no repo.
fn recorded_branch(log: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(log).ok()?;
    let mut branch = None;
    let mut changed = false;
    for event in contents.lines().filter_map(|line| serde_json::from_str::<Event>(line).ok()) {
        match event.kind {
            EventKind::WorkspaceReady { branch: b, .. } if !b.is_empty() => branch = Some(b),
            EventKind::ChangeRecorded { .. } => changed = true,
            _ => {}
        }
    }
    if changed { branch } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{Event, EventKind};

    fn write(dir: &Path, kinds: Vec<EventKind>) -> std::path::PathBuf {
        let log = dir.join("events.jsonl");
        let lines: Vec<String> = kinds
            .into_iter()
            .enumerate()
            .map(|(i, kind)| {
                serde_json::to_string(&Event { seq: i as u64 + 1, at_ms: 1, run: "run_1".into(), phase: None, attempt: None, kind }).unwrap()
            })
            .collect();
        std::fs::write(&log, lines.join("\n")).unwrap();
        log
    }

    fn workspace(branch: &str) -> EventKind {
        EventKind::WorkspaceReady { path: "/wt".into(), branch: branch.into(), base_commit: "abc".into() }
    }

    fn change() -> EventKind {
        EventKind::ChangeRecorded { commit: "def".into(), files_changed: 1, insertions: 1, deletions: 0 }
    }

    #[test]
    fn a_change_is_only_found_in_a_run_that_recorded_one_on_a_branch() {
        let dir = tempfile::tempdir().unwrap();
        let with = write(dir.path(), vec![workspace("nk/run_1"), change()]);
        assert_eq!(recorded_branch(&with), Some("nk/run_1".to_string()));
        let none = write(dir.path(), vec![workspace("nk/run_1")]);
        assert_eq!(recorded_branch(&none), None, "a run that changed nothing has nothing to deliver");
        let no_repo = write(dir.path(), vec![workspace(""), change()]);
        assert_eq!(recorded_branch(&no_repo), None, "a run with no branch has nothing to deliver");
        assert_eq!(recorded_branch(&dir.path().join("missing.jsonl")), None);
    }
}
