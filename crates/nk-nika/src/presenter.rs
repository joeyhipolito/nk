//! Turns run events into the things to do in Nanika. Pure: no processes, no I/O. Every word it
//! produces is [`Clean`] text, made by the message functions, so what is posted or noted has been
//! through the cleaner before it is cut.

use crate::message::{self, CheckLine, PhaseSummary};
use crate::words;
use nk_core::env::Clean;
use nk_core::{Event, EventKind, PhaseId, PhaseKind, RunId, RunOutcome};
use std::collections::HashMap;

/// One thing to do in Nanika.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Post a message. The run's first post (`root`) becomes the thread the rest go in.
    Post { run: RunId, text: Clean, root: bool },
    /// Set the agent's state.
    State { state: &'static str, reason: Option<&'static str>, note: Clean },
}

/// The longest state note we send.
const NOTE_MAX: usize = 200;

fn state(state: &'static str, reason: Option<&'static str>, note: &str) -> Action {
    Action::State { state, reason, note: message::clipped(note, NOTE_MAX) }
}

/// What is known about one run so far.
struct RunView {
    title: String,
    started_ms: u64,
    cost_usd: f64,
    cost_missing: bool,
    phases: HashMap<PhaseId, PhaseSummary>,
    /// The title of a question asked and not yet answered.
    open_question: Option<String>,
    /// The answer to the question now open was handed over by the loop, which already said "Answered by ..." in the thread
    /// when the person gave it: the engine's own record of the same answer is not said a second time.
    answer_said: bool,
    /// The open findings the run's later reviews left, in its work and in code it did not change, each text once.
    open_in_work: Vec<String>,
    open_elsewhere: Vec<String>,
}

/// A question the thread already shows, which the run carried on is about to ask again.
struct Repeat {
    title: String,
    /// The loop already said who answered it and what, when the person answered.
    answer_said: bool,
}

/// Follows every run it is shown and says what to do for each event.
#[derive(Default)]
pub(crate) struct Presenter {
    runs: HashMap<RunId, RunView>,
    /// The title of a question the thread already shows (the run that asked it rested on it and was carried on): the next
    /// question with this title is the same one asked again, and is not announced a second time.
    repeat: Option<Repeat>,
    /// The open findings the history of a run carried on already holds, for a run the presenter has not seen an event of yet:
    /// the run's view takes them when it is made. Seeding is all a catch-up does here; nothing is said.
    seeded: HashMap<RunId, (Vec<String>, Vec<String>)>,
}

/// Adds the findings of one review to the run's two lists, each text once, in the order they came (as `RunState` folds them).
fn fold_open(work: &mut Vec<String>, elsewhere: &mut Vec<String>, new_work: &[String], new_elsewhere: &[String]) {
    for finding in new_work {
        if !work.contains(finding) && !elsewhere.contains(finding) {
            work.push(finding.clone());
        }
    }
    for finding in new_elsewhere {
        if !work.contains(finding) && !elsewhere.contains(finding) {
            elsewhere.push(finding.clone());
        }
    }
}

impl Presenter {
    /// Learns the open findings that the history of a run already holds (a run carried on by `nk resume`, or by `nk serve` after a rest,
    /// has its link made after those reviews were written), so that the sentence at its end counts them. It only seeds the two lists:
    /// no action, no start time, nothing else of the run's view.
    pub(crate) fn seed_open_findings(&mut self, history: &[Event]) {
        for event in history {
            let EventKind::ReviewFinished { open_in_work, open_elsewhere, .. } = &event.kind else { continue };
            match self.runs.get_mut(&event.run) {
                Some(view) => fold_open(&mut view.open_in_work, &mut view.open_elsewhere, open_in_work, open_elsewhere),
                None => {
                    let seeded = self.seeded.entry(event.run.clone()).or_default();
                    fold_open(&mut seeded.0, &mut seeded.1, open_in_work, open_elsewhere);
                }
            }
        }
    }
    /// The next question asked with this title is a repeat of one already said in the thread ("Waiting for an answer"
    /// is not said again). Taken once, by the first question the run asks, whatever its title (a run that asks something
    /// else first is not asking the question that rested). `answer_said` says the loop already told the thread who answered
    /// it: the answer line is then not said again either.
    pub(crate) fn expect_repeat(&mut self, title: &str, answer_said: bool) {
        self.repeat = Some(Repeat { title: title.to_string(), answer_said });
    }

    /// The question that was expected again will not come (the run began an attempt without asking it, or ended).
    pub(crate) fn forget_repeat(&mut self) {
        self.repeat = None;
        // What was assumed said for a question that is open (its answer line) is not: the answer that comes is said.
        for view in self.runs.values_mut() {
            view.answer_said = false;
        }
    }

    /// The actions for one event, in order. Worker chatter gives none.
    pub(crate) fn handle(&mut self, event: &Event) -> Vec<Action> {
        // A question that is the same one asked again (see `expect_repeat`) is not said again; its state is still set.
        // The first question the run asks takes the expectation, whatever its title.
        let taken = if matches!(&event.kind, EventKind::HumanAsked { .. }) { self.repeat.take() } else { None };
        let quiet = matches!((&event.kind, &taken), (EventKind::HumanAsked { ask }, Some(repeat)) if repeat.title == ask.title);
        let answer_said = quiet && taken.as_ref().is_some_and(|repeat| repeat.answer_said);
        let run = &event.run;
        let (seeded_work, seeded_elsewhere) = self.seeded.remove(run).unwrap_or_default();
        let view = self.runs.entry(run.clone()).or_insert_with(|| RunView {
            title: String::new(),
            started_ms: event.at_ms,
            cost_usd: 0.0,
            cost_missing: false,
            phases: HashMap::new(),
            open_question: None,
            answer_said: false,
            open_in_work: seeded_work,
            open_elsewhere: seeded_elsewhere,
        });
        let phase = event.phase.clone();
        match &event.kind {
            EventKind::RunStarted { title, phases, .. } => {
                view.title.clone_from(title);
                view.started_ms = event.at_ms;
                vec![
                    Action::Post { run: run.clone(), text: message::run_started_text(run, title, phases), root: true },
                    state("working", None, &format!("starting {title}")),
                ]
            }
            EventKind::PhaseStarted { kind } => {
                if let Some(id) = phase {
                    view.phases.insert(id.clone(), PhaseSummary { id, kind: *kind, attempts: 0, checks: vec![], blockers: vec![], warnings: 0 });
                }
                vec![]
            }
            EventKind::AttemptStarted { model, .. } => {
                let Some(id) = phase else { return vec![] };
                let summary = Self::summary(view, &id);
                summary.attempts += 1;
                summary.checks.clear();
                let verb = if summary.kind == PhaseKind::Review { "reviewing" } else { "working on" };
                let note = format!("{verb} {id}, attempt {} on {model}", summary.attempts);
                vec![state("working", None, &note)]
            }
            EventKind::AttemptFinished { result } => {
                match result.usage.cost_usd {
                    Some(usd) => view.cost_usd += usd,
                    None => view.cost_missing = true,
                }
                vec![]
            }
            EventKind::CheckFinished { check, passed, exit_code, output_tail, .. } => {
                if let Some(id) = phase {
                    let last_line = if *passed { String::new() } else { last_line(output_tail) };
                    Self::summary(view, &id).checks.push(CheckLine { name: check.clone(), passed: *passed, exit_code: *exit_code, last_line });
                }
                vec![]
            }
            EventKind::ReviewFinished { blockers, warnings, open_in_work, open_elsewhere, .. } => {
                // The run's open findings, each text once, in the order they came (as `RunState` folds them).
                fold_open(&mut view.open_in_work, &mut view.open_elsewhere, open_in_work, open_elsewhere);
                if let Some(id) = phase {
                    let summary = Self::summary(view, &id);
                    summary.blockers.clone_from(blockers);
                    summary.warnings = warnings.len();
                }
                vec![]
            }
            EventKind::PhaseFinished { outcome } => {
                let Some(id) = phase else { return vec![] };
                let text = message::phase_result_text(Self::summary(view, &id), outcome);
                vec![Action::Post { run: run.clone(), text, root: false }]
            }
            EventKind::PhaseSkipped { why } => {
                let Some(id) = phase else { return vec![] };
                let text = message::phase_skipped_text(&id, why);
                vec![Action::Post { run: run.clone(), text, root: false }]
            }
            EventKind::HumanAsked { ask } => {
                view.open_question = Some(ask.title.clone());
                view.answer_said = answer_said;
                let waiting = state("blocked", Some("question"), &format!("waiting for an answer: {}", ask.title));
                if quiet {
                    return vec![waiting];
                }
                vec![Action::Post { run: run.clone(), text: message::question_text(ask), root: false }, waiting]
            }
            EventKind::HumanAnswered { answer } => {
                view.open_question = None;
                let now = state("working", None, &format!("continuing after an answer from {}", answer.by));
                // The loop said who answered when the person did: the same answer is not said again, its state is still set.
                if std::mem::take(&mut view.answer_said) {
                    return vec![now];
                }
                vec![Action::Post { run: run.clone(), text: message::answer_text(answer), root: false }, now]
            }
            EventKind::RunFinished { outcome } => {
                let duration = event.at_ms.saturating_sub(view.started_ms);
                let cost = (!view.cost_missing).then_some(view.cost_usd);
                let text = message::run_finished_with_open(outcome, duration, cost, view.open_in_work.len(), view.open_elsewhere.len());
                let (name, note) = match outcome {
                    RunOutcome::Accepted => ("done", "run accepted".to_string()),
                    RunOutcome::Cancelled => ("idle", "run cancelled".to_string()),
                    RunOutcome::Failed { .. } => ("error", format!("run failed: {}", view.title)),
                };
                let mut actions = Vec::new();
                if let Some(title) = view.open_question.take() {
                    actions.push(Action::Post { run: run.clone(), text: message::abandoned_question_text(&title), root: false });
                }
                actions.push(Action::Post { run: run.clone(), text, root: false });
                actions.push(state(name, None, &note));
                self.runs.remove(run);
                actions
            }
            _ => vec![],
        }
    }

    /// The run's open question was taken back in Nanika (the run was cancelled while it
    /// waited). Says so in the thread, and the run's end no longer calls the question dead.
    pub(crate) fn withdrawn(&mut self, run: &RunId) -> Vec<Action> {
        let Some(view) = self.runs.get_mut(run) else { return vec![] };
        match view.open_question.take() {
            Some(title) => vec![Action::Post { run: run.clone(), text: words::withdrawn_question_text(&title), root: false }],
            None => vec![],
        }
    }

    /// The phase's summary, created on the spot when its `PhaseStarted` was missed.
    fn summary<'a>(view: &'a mut RunView, id: &PhaseId) -> &'a mut PhaseSummary {
        view.phases.entry(id.clone()).or_insert_with(|| PhaseSummary { id: id.clone(), kind: PhaseKind::Work, attempts: 0, checks: vec![], blockers: vec![], warnings: 0 })
    }
}

/// The last non-empty line of a check's output.
fn last_line(output: &str) -> String {
    output.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::env::clean;
    use nk_core::{AttemptResult, FailReason, HumanAnswer, HumanAsk, MissionSpec, PhaseOutcome, Runtime, Tier, Usage, WorkerExit};

    fn event(seq: u64, phase: Option<&str>, kind: EventKind) -> Event {
        Event { seq, at_ms: 1_000 + seq * 1_000, run: RunId::from("run_1"), phase: phase.map(PhaseId::from), attempt: None, kind }
    }

    fn attempt_done(cost: Option<f64>) -> EventKind {
        let usage = Usage { cost_usd: cost, ..Usage::default() };
        EventKind::AttemptFinished { result: AttemptResult { exit: WorkerExit::Completed, usage, session: None, final_text: String::new() } }
    }

    fn started() -> EventKind {
        let spec = MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        EventKind::RunStarted { title: "T".into(), repo: None, phases: vec!["build".into()], spec, effort_recorded: false }
    }

    fn asked() -> EventKind {
        let ask = HumanAsk { ask_id: "a".into(), title: "Retry?".into(), detail: String::new(), options: vec!["try again".into(), "stop".into()] };
        EventKind::HumanAsked { ask }
    }

    #[test]
    fn run_start_posts_the_root_and_sets_working() {
        let mut p = Presenter::default();
        let actions = p.handle(&event(1, None, started()));
        assert!(matches!(&actions[0], Action::Post { root: true, .. }));
        assert_eq!(actions[1], Action::State { state: "working", reason: None, note: clean("starting T") });
    }

    #[test]
    fn worker_chatter_produces_nothing() {
        let mut p = Presenter::default();
        assert!(p.handle(&event(1, Some("build"), EventKind::WorkerText { text: "hi".into() })).is_empty());
        assert!(p.handle(&event(2, Some("build"), EventKind::ToolCall { call_id: "1".into(), tool: "Bash".into(), summary: "ls".into() })).is_empty());
        assert!(p.handle(&event(3, Some("build"), EventKind::ToolResult { call_id: "1".into(), ok: true, summary: "ok".into() })).is_empty());
    }

    #[test]
    fn a_phase_result_uses_only_the_latest_attempts_checks() {
        let mut p = Presenter::default();
        p.handle(&event(1, None, started()));
        p.handle(&event(2, Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work }));
        for n in 1..=2u64 {
            p.handle(&event(10 * n, Some("build"), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None }));
            let passed = n == 2;
            p.handle(&event(10 * n + 1, Some("build"), EventKind::CheckFinished { check: "tests".into(), passed, exit_code: Some(i32::from(!passed)), duration_ms: 1, output_tail: "x\n1 failed\n".into(), place: None }));
        }
        let actions = p.handle(&event(50, Some("build"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }));
        assert_eq!(actions, vec![Action::Post { run: "run_1".into(), text: clean("build passed after 2 attempts. Checks: tests ok."), root: false }]);
    }

    #[test]
    fn a_question_blocks_the_agent_and_the_answer_unblocks_it() {
        let mut p = Presenter::default();
        let asked = p.handle(&event(1, Some("build"), asked()));
        assert_eq!(asked[1], Action::State { state: "blocked", reason: Some("question"), note: clean("waiting for an answer: Retry?") });
        let answer = HumanAnswer { ask_id: "a".into(), answer: "stop".into(), by: "joan".into() };
        let answered = p.handle(&event(2, Some("build"), EventKind::HumanAnswered { answer }));
        assert!(matches!(&answered[1], Action::State { state: "working", .. }));
    }

    #[test]
    fn finishing_reports_duration_and_summed_cost() {
        let mut p = Presenter::default();
        p.handle(&event(1, None, started()));
        p.handle(&event(2, Some("build"), attempt_done(Some(0.25))));
        p.handle(&event(3, Some("build"), attempt_done(Some(0.5))));
        let actions = p.handle(&event(5, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }));
        assert_eq!(actions[0], Action::Post { run: "run_1".into(), text: clean("Run accepted. Took 4.0s, $0.75."), root: false });
        assert_eq!(actions[1], Action::State { state: "done", reason: None, note: clean("run accepted") });
    }

    #[test]
    fn one_missing_cost_makes_the_total_unknown() {
        let mut p = Presenter::default();
        p.handle(&event(1, None, started()));
        p.handle(&event(2, Some("build"), attempt_done(Some(0.25))));
        p.handle(&event(3, Some("build"), attempt_done(None)));
        let failed = RunOutcome::Failed { phase: Some("build".into()), why: FailReason::TimedOut };
        let actions = p.handle(&event(4, None, EventKind::RunFinished { outcome: failed }));
        assert!(matches!(&actions[0], Action::Post { text, .. } if text.ends_with("cost unknown.")));
        assert!(matches!(&actions[1], Action::State { state: "error", .. }));
    }

    #[test]
    fn a_cancelled_run_leaves_the_agent_idle() {
        let mut p = Presenter::default();
        let actions = p.handle(&event(1, None, EventKind::RunFinished { outcome: RunOutcome::Cancelled }));
        assert!(matches!(&actions[1], Action::State { state: "idle", .. }));
    }

    #[test]
    fn a_run_that_ends_during_a_question_says_the_question_is_dead() {
        let mut p = Presenter::default();
        p.handle(&event(1, None, started()));
        p.handle(&event(2, Some("build"), asked()));
        let actions = p.handle(&event(3, None, EventKind::RunFinished { outcome: RunOutcome::Cancelled }));
        assert_eq!(actions.len(), 3, "{actions:?}");
        assert!(matches!(&actions[0], Action::Post { text, .. } if text.starts_with("The question \"Retry?\" was not answered")), "{actions:?}");
        assert!(matches!(&actions[1], Action::Post { text, .. } if text.starts_with("Run cancelled.")), "{actions:?}");
        assert!(matches!(&actions[2], Action::State { state: "idle", .. }));
    }

    #[test]
    fn a_withdrawn_question_is_announced_and_the_run_end_does_not_call_it_dead() {
        let mut p = Presenter::default();
        let run = RunId::from("run_1");
        p.handle(&event(1, None, started()));
        p.handle(&event(2, Some("build"), asked()));
        let withdrawn = p.withdrawn(&run);
        assert_eq!(withdrawn.len(), 1, "{withdrawn:?}");
        assert!(matches!(&withdrawn[0], Action::Post { text, root: false, .. } if text.starts_with("The question \"Retry?\" was withdrawn")), "{withdrawn:?}");
        let actions = p.handle(&event(3, None, EventKind::RunFinished { outcome: RunOutcome::Cancelled }));
        assert_eq!(actions.len(), 2, "{actions:?}");
        assert!(matches!(&actions[0], Action::Post { text, .. } if text.starts_with("Run cancelled.")), "{actions:?}");
    }

    #[test]
    fn withdrawing_when_nothing_is_open_does_nothing() {
        let mut p = Presenter::default();
        let run = RunId::from("run_1");
        assert!(p.withdrawn(&run).is_empty());
        p.handle(&event(1, None, started()));
        assert!(p.withdrawn(&run).is_empty());
    }

    #[test]
    fn an_answered_question_leaves_nothing_to_report_at_the_end() {
        let mut p = Presenter::default();
        p.handle(&event(1, None, started()));
        p.handle(&event(2, Some("build"), asked()));
        let answer = HumanAnswer { ask_id: "a".into(), answer: "try again".into(), by: "joan".into() };
        p.handle(&event(3, Some("build"), EventKind::HumanAnswered { answer }));
        let actions = p.handle(&event(4, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }));
        assert_eq!(actions.len(), 2, "{actions:?}");
    }

    // ---- a run that rested on a question and was carried on asks it again

    #[test]
    fn a_question_that_is_the_same_one_asked_again_is_not_announced_a_second_time_but_still_sets_the_state() {
        let mut p = Presenter::default();
        p.expect_repeat("Retry?", false);
        let actions = p.handle(&event(1, Some("build"), asked()));
        assert_eq!(actions, vec![Action::State { state: "blocked", reason: Some("question"), note: clean("waiting for an answer: Retry?") }], "no `Waiting for an answer` post");
        // The answer is still said, and the run's end does not call the question dead.
        let answer = HumanAnswer { ask_id: "a".into(), answer: "try again".into(), by: "joan".into() };
        let answered = p.handle(&event(2, Some("build"), EventKind::HumanAnswered { answer }));
        assert!(matches!(&answered[0], Action::Post { text, .. } if text.as_str() == "Answered by joan: try again"), "{answered:?}");
    }

    #[test]
    fn an_answer_the_loop_already_said_is_not_said_a_second_time_but_still_sets_the_state() {
        let mut p = Presenter::default();
        p.expect_repeat("Retry?", true);
        p.handle(&event(1, Some("build"), asked()));
        let answer = HumanAnswer { ask_id: "a".into(), answer: "try again".into(), by: "joan".into() };
        let answered = p.handle(&event(2, Some("build"), EventKind::HumanAnswered { answer: answer.clone() }));
        assert_eq!(answered, vec![Action::State { state: "working", reason: None, note: clean("continuing after an answer from joan") }], "{answered:?}");
        // Only for that one: the next question and its answer are said as always.
        p.handle(&event(3, Some("build"), asked()));
        let next = p.handle(&event(4, Some("build"), EventKind::HumanAnswered { answer }));
        assert!(matches!(&next[0], Action::Post { text, .. } if text.as_str() == "Answered by joan: try again"), "{next:?}");
    }

    #[test]
    fn a_repeat_taken_back_after_its_question_was_asked_makes_the_answer_that_comes_be_said_after_all() {
        // The loop could not take the answer out of its entry, so the question is put again (the gate waits in place) and the
        // loop says the waiting line itself and takes the repeat back: the person's new answer must be said.
        let mut p = Presenter::default();
        p.expect_repeat("Retry?", true);
        p.handle(&event(1, Some("build"), asked()));
        p.forget_repeat();
        let answer = HumanAnswer { ask_id: "a".into(), answer: "try again".into(), by: "joan".into() };
        let answered = p.handle(&event(2, Some("build"), EventKind::HumanAnswered { answer }));
        assert!(matches!(&answered[0], Action::Post { text, .. } if text.as_str() == "Answered by joan: try again"), "{answered:?}");
    }

    #[test]
    fn a_repeat_that_never_came_is_forgotten_and_a_later_question_with_the_same_title_is_announced() {
        let mut p = Presenter::default();
        p.expect_repeat("Retry?", false);
        p.forget_repeat();
        let actions = p.handle(&event(1, Some("build"), asked()));
        assert!(matches!(&actions[0], Action::Post { text, .. } if text.starts_with("Waiting for an answer: Retry?")), "{actions:?}");
    }

    #[test]
    fn a_repeat_that_the_first_question_with_another_title_took_does_not_silence_a_later_one_with_its_title() {
        let mut p = Presenter::default();
        p.expect_repeat("Retry?", false);
        let other = HumanAsk { ask_id: "b".into(), title: "Another?".into(), detail: String::new(), options: vec!["go".into()] };
        let first = p.handle(&event(1, Some("build"), EventKind::HumanAsked { ask: other }));
        assert!(matches!(&first[0], Action::Post { .. }), "{first:?}");
        let later = p.handle(&event(2, Some("build"), asked()));
        assert!(matches!(&later[0], Action::Post { text, .. } if text.starts_with("Waiting for an answer: Retry?")), "{later:?}");
    }

    #[test]
    fn a_repeat_is_taken_once_and_only_for_the_title_it_was_given() {
        let mut p = Presenter::default();
        p.expect_repeat("Another?", false);
        // A question with another title is announced as always, and it takes the expectation: the question that rested is
        // not the one being asked.
        let first = p.handle(&event(1, Some("build"), asked()));
        assert!(matches!(&first[0], Action::Post { text, .. } if text.starts_with("Waiting for an answer: Retry?")), "{first:?}");
        let ask = HumanAsk { ask_id: "b".into(), title: "Another?".into(), detail: String::new(), options: vec!["go".into()] };
        let later = p.handle(&event(2, Some("build"), EventKind::HumanAsked { ask: ask.clone() }));
        assert!(matches!(&later[0], Action::Post { .. }), "taken by the first question, so a later one with the same title is announced: {later:?}");
        p.expect_repeat("Another?", false);
        let quiet = p.handle(&event(3, Some("build"), EventKind::HumanAsked { ask: ask.clone() }));
        assert_eq!(quiet.len(), 1, "{quiet:?}");
        // Taken: the same title asked again is announced.
        let again = p.handle(&event(4, Some("build"), EventKind::HumanAsked { ask }));
        assert!(matches!(&again[0], Action::Post { .. }), "{again:?}");
    }
}
