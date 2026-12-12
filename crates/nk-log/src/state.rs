//! Folding a run's events into the state `status` and Nanika show.

use std::path::PathBuf;

use nk_core::{
    AttemptResult, Event, EventKind, FailReason, HumanAnswer, HumanAsk, Level, Named, PhaseId, PhaseKind,
    PhaseOutcome, RunId, RunOutcome, Runtime, Tier,
};
use serde::{Deserialize, Serialize};

/// Where the run as a whole stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// No events yet.
    #[default]
    NotStarted,
    /// Started and not finished. A run whose process died also looks like this, because
    /// the log alone cannot tell a crash from a slow run.
    Running,
    /// A person was asked and has not answered.
    WaitingForHuman,
    /// A `RunFinished` event was seen; see `RunState::outcome`.
    Finished,
}

/// Where one phase stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseStatus {
    #[default]
    Pending,
    Running,
    Passed,
    Failed,
    Skipped,
}

/// Tokens spent by the whole run, over the attempts that finished.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// The isolated copy of the repo the run works in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceState {
    pub path: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

/// Where the run works and where its work is meant to land, from its `PlaceRecorded` event.
/// A field is `None` when it was not known. A run logged before the event existed has no place.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceState {
    /// The repository as the team names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<Named>,
    /// The computer the run is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<Named>,
    /// The name the start commit was taken from: `lead/trunk`, or `origin/lead/trunk`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    /// The branch the work is meant to land in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// That branch's commit when the run started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_commit: Option<String>,
}

/// One acceptance check in one attempt. `passed` is `None` while it is still running.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckState {
    pub name: String,
    pub argv: Vec<String>,
    pub passed: Option<bool>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub output_tail: String,
    /// Where the check ran when that was not this Mac: the machine's name (core change 14). Left out when it ran here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
}

/// The commit made from one attempt's work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeState {
    pub commit: String,
    pub files_changed: u32,
    pub insertions: u32,
    pub deletions: u32,
}

/// One attempt at a phase. The `Option` fields are empty when the log has no
/// `AttemptStarted` for it, or the attempt has not finished.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptState {
    pub number: u32,
    pub runtime: Option<Runtime>,
    pub model: Option<String>,
    pub tier: Option<Tier>,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    /// How the worker ended, its usage and cost, session id and last message.
    pub result: Option<AttemptResult>,
    /// How many tool calls the worker made.
    pub tool_calls: u32,
    pub change: Option<ChangeState>,
    pub checks: Vec<CheckState>,
}

impl AttemptState {
    fn new(number: u32) -> Self {
        Self {
            number,
            runtime: None,
            model: None,
            tier: None,
            started_at_ms: None,
            finished_at_ms: None,
            result: None,
            tool_calls: 0,
            change: None,
            checks: Vec::new(),
        }
    }
}

/// One review verdict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewState {
    pub at_ms: u64,
    pub attempt: Option<u32>,
    pub passed: bool,
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
    /// Whether this verdict is a review of a fix (a review after a send-back): the event holds an `earlier` list. Such a
    /// verdict gives no warnings of its own; a verdict of the whole work (round 1, every round under `--later-reviews full`, every
    /// log written before such reviews existed) is `false`, and the field is left out of the state's JSON then.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fix: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One phase, as far as the log has told us.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PhaseState {
    pub id: PhaseId,
    /// `None` until the phase starts.
    pub kind: Option<PhaseKind>,
    pub status: PhaseStatus,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    /// In the order they started.
    pub attempts: Vec<AttemptState>,
    /// The checks of the most recent attempt that ran any.
    pub last_checks: Vec<CheckState>,
    /// Every review verdict, in order. Empty for work phases.
    pub reviews: Vec<ReviewState>,
    /// Why the phase failed or was skipped. `None` otherwise.
    pub failure: Option<FailReason>,
}

impl PhaseState {
    fn new(id: PhaseId) -> Self {
        Self {
            id,
            kind: None,
            status: PhaseStatus::Pending,
            started_at_ms: None,
            finished_at_ms: None,
            attempts: Vec::new(),
            last_checks: Vec::new(),
            reviews: Vec::new(),
            failure: None,
        }
    }
}

/// A question put to a person, and its answer once there is one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionState {
    pub ask: HumanAsk,
    pub phase: Option<PhaseId>,
    pub attempt: Option<u32>,
    pub asked_at_ms: u64,
    pub answer: Option<HumanAnswer>,
    pub answered_at_ms: Option<u64>,
}

/// A warning or error note from the engine. Plain `Info` notes are not kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteState {
    pub seq: u64,
    pub at_ms: u64,
    pub phase: Option<PhaseId>,
    pub level: Level,
    pub message: String,
}

/// Everything about a run that `status` and Nanika show, folded from its events.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunState {
    pub run: Option<RunId>,
    /// The mission's title, from `RunStarted`.
    pub title: Option<String>,
    pub repo: Option<PathBuf>,
    pub status: RunStatus,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    /// When the latest event happened; for "last heard from" displays.
    pub last_event_ms: Option<u64>,
    /// The `seq` of the latest event folded. Resume a [`crate::follow`] from `last_seq + 1`.
    pub last_seq: u64,
    pub workspace: Option<WorkspaceState>,
    /// Where the run works and where its work is meant to land. `None` when the log has no
    /// `PlaceRecorded` event (a run from before it existed, or one that recorded nothing).
    /// When there are several, the first one stands: a place is fixed once the workspace is ready.
    #[serde(default)]
    pub place: Option<PlaceState>,
    /// In the order the mission lists them, then any the log mentions that it did not list.
    pub phases: Vec<PhaseState>,
    /// Every question asked, in order, answered or not.
    pub questions: Vec<QuestionState>,
    /// The question the run is waiting on. `None` once answered, and `None` once the run
    /// has finished.
    pub open_question: Option<QuestionState>,
    /// Warning and error notes, in order.
    pub notes: Vec<NoteState>,
    /// Who asked for the run to be cancelled, if anyone.
    pub cancel_requested_by: Option<String>,
    /// How many attempts have started, over all phases.
    pub attempts: u32,
    /// The sum of every finished attempt's cost. `None` if any finished attempt reported no
    /// cost; it is never counted as zero. Attempts still running are not counted yet.
    pub cost_usd: Option<f64>,
    pub tokens: TokenTotals,
    /// The final outcome, once `RunFinished` has been seen.
    pub outcome: Option<RunOutcome>,
    /// The findings that reviews of a fix left open in this run's work, in order, each text once. Left out of `--json` when empty,
    /// so the state of a run with none is what it was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_in_work: Vec<String>,
    /// The findings left open in code the run did not change, in order, each text once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_elsewhere: Vec<String>,
}

/// Running total of cost while folding.
struct CostSum {
    sum: f64,
    missing: bool,
}

impl RunState {
    /// Folds a run's events, in order, into its state.
    ///
    /// It is a pure function: the same events always give the same state, and it works on
    /// any prefix of a log, so it can show a run that is still going. Events that cannot be
    /// placed (a phase event with no phase, an answer to a question never asked) are
    /// ignored rather than guessed at.
    pub fn fold(events: &[Event]) -> RunState {
        let mut state = RunState::default();
        let mut cost = CostSum { sum: 0.0, missing: false };
        for event in events {
            state.apply(event, &mut cost);
        }
        state.finish(&cost, !events.is_empty());
        state
    }

    /// How long the run took, once it has finished.
    pub fn duration_ms(&self) -> Option<u64> {
        Some(self.finished_at_ms?.saturating_sub(self.started_at_ms?))
    }

    /// The state of one phase, by id.
    pub fn phase(&self, id: &PhaseId) -> Option<&PhaseState> {
        self.phases.iter().find(|p| &p.id == id)
    }

    fn phase_mut(&mut self, id: &PhaseId) -> &mut PhaseState {
        let index = match self.phases.iter().position(|p| &p.id == id) {
            Some(i) => i,
            None => {
                self.phases.push(PhaseState::new(id.clone()));
                self.phases.len() - 1
            }
        };
        &mut self.phases[index]
    }

    fn apply(&mut self, event: &Event, cost: &mut CostSum) {
        if self.run.is_none() {
            self.run = Some(event.run.clone());
        }
        self.last_seq = event.seq;
        self.last_event_ms = Some(event.at_ms);
        match &event.kind {
            EventKind::RunStarted { title, repo, phases, .. } => {
                self.started_at_ms.get_or_insert(event.at_ms);
                self.title = Some(title.clone());
                self.repo = repo.clone();
                for id in phases {
                    self.phase_mut(id);
                }
            }
            EventKind::RunFinished { outcome } => {
                self.finished_at_ms = Some(event.at_ms);
                self.outcome = Some(outcome.clone());
            }
            EventKind::WorkspaceReady { path, branch, base_commit } => {
                self.workspace =
                    Some(WorkspaceState { path: path.clone(), branch: branch.clone(), base_commit: base_commit.clone() });
            }
            EventKind::PlaceRecorded { repository, machine, base_ref, target, target_commit } => {
                // A place is fixed once, when the workspace is ready; a later one is not believed.
                if self.place.is_none() {
                    self.place = Some(PlaceState {
                        repository: repository.clone(),
                        machine: machine.clone(),
                        base_ref: base_ref.clone(),
                        target: target.clone(),
                        target_commit: target_commit.clone(),
                    });
                }
            }
            EventKind::HumanAsked { ask } => self.questions.push(QuestionState {
                ask: ask.clone(),
                phase: event.phase.clone(),
                attempt: event.attempt,
                asked_at_ms: event.at_ms,
                answer: None,
                answered_at_ms: None,
            }),
            EventKind::HumanAnswered { answer } => {
                if let Some(q) = self.questions.iter_mut().rfind(|q| q.answer.is_none() && q.ask.ask_id == answer.ask_id) {
                    q.answer = Some(answer.clone());
                    q.answered_at_ms = Some(event.at_ms);
                }
            }
            EventKind::CancelRequested { by } => self.cancel_requested_by = Some(by.clone()),
            EventKind::Note { level, message } => {
                if *level != Level::Info {
                    self.notes.push(NoteState {
                        seq: event.seq,
                        at_ms: event.at_ms,
                        phase: event.phase.clone(),
                        level: *level,
                        message: message.clone(),
                    });
                }
            }
            _ => self.apply_to_phase(event, cost),
        }
    }

    /// The events that belong to one phase.
    fn apply_to_phase(&mut self, event: &Event, cost: &mut CostSum) {
        let Some(id) = &event.phase else { return };
        if let EventKind::AttemptStarted { .. } = &event.kind {
            self.attempts += 1;
        }
        let at_ms = event.at_ms;
        if let EventKind::ReviewFinished { open_in_work, open_elsewhere, .. } = &event.kind {
            // The open findings of the run: every later round's, in order, the same text once.
            for finding in open_in_work {
                if !self.open_in_work.contains(finding) && !self.open_elsewhere.contains(finding) {
                    self.open_in_work.push(finding.clone());
                }
            }
            for finding in open_elsewhere {
                if !self.open_in_work.contains(finding) && !self.open_elsewhere.contains(finding) {
                    self.open_elsewhere.push(finding.clone());
                }
            }
        }
        let phase = self.phase_mut(id);
        match &event.kind {
            EventKind::PhaseStarted { kind } => {
                phase.kind = Some(*kind);
                phase.status = PhaseStatus::Running;
                phase.started_at_ms.get_or_insert(at_ms);
                phase.finished_at_ms = None;
                phase.failure = None;
            }
            EventKind::PhaseFinished { outcome } => {
                phase.finished_at_ms = Some(at_ms);
                match outcome {
                    PhaseOutcome::Passed => {
                        phase.status = PhaseStatus::Passed;
                        phase.failure = None;
                    }
                    PhaseOutcome::Failed { why } => {
                        phase.status = PhaseStatus::Failed;
                        phase.failure = Some(why.clone());
                    }
                }
            }
            EventKind::PhaseSkipped { why } => {
                phase.status = PhaseStatus::Skipped;
                phase.failure = Some(why.clone());
            }
            EventKind::AttemptStarted { runtime, model, tier, .. } => {
                // An attempt starting means the phase is running, even again after it passed
                // (rework after a review found blockers).
                phase.status = PhaseStatus::Running;
                phase.finished_at_ms = None;
                phase.failure = None;
                let number = event.attempt.unwrap_or(phase.attempts.len() as u32 + 1);
                let mut attempt = AttemptState::new(number);
                attempt.runtime = Some(*runtime);
                attempt.model = Some(model.clone());
                attempt.tier = Some(*tier);
                attempt.started_at_ms = Some(at_ms);
                phase.attempts.push(attempt);
            }
            EventKind::AttemptFinished { result } => {
                if result.usage.cost_usd.is_none() {
                    cost.missing = true;
                }
                cost.sum += result.usage.cost_usd.unwrap_or(0.0);
                let tokens = &result.usage;
                let attempt = attempt_mut(phase, event.attempt);
                attempt.finished_at_ms = Some(at_ms);
                attempt.result = Some(result.clone());
                self.tokens.input += tokens.input_tokens;
                self.tokens.output += tokens.output_tokens;
                self.tokens.cache_read += tokens.cache_read_tokens;
                self.tokens.cache_write += tokens.cache_write_tokens;
            }
            EventKind::ToolCall { .. } => attempt_mut(phase, event.attempt).tool_calls += 1,
            EventKind::ChangeRecorded { commit, files_changed, insertions, deletions } => {
                attempt_mut(phase, event.attempt).change = Some(ChangeState {
                    commit: commit.clone(),
                    files_changed: *files_changed,
                    insertions: *insertions,
                    deletions: *deletions,
                });
            }
            EventKind::CheckStarted { check, argv } => attempt_mut(phase, event.attempt).checks.push(CheckState {
                name: check.clone(),
                argv: argv.clone(),
                passed: None,
                exit_code: None,
                duration_ms: None,
                output_tail: String::new(),
                place: None,
            }),
            EventKind::CheckFinished { check, passed, exit_code, duration_ms, output_tail, place } => {
                let checks = &mut attempt_mut(phase, event.attempt).checks;
                let slot = match checks.iter().rposition(|c| &c.name == check && c.passed.is_none()) {
                    Some(i) => i,
                    None => {
                        checks.push(CheckState {
                            name: check.clone(),
                            argv: Vec::new(),
                            passed: None,
                            exit_code: None,
                            duration_ms: None,
                            output_tail: String::new(),
                            place: None,
                        });
                        checks.len() - 1
                    }
                };
                let c = &mut checks[slot];
                c.passed = Some(*passed);
                c.exit_code = *exit_code;
                c.duration_ms = Some(*duration_ms);
                c.output_tail = output_tail.clone();
                c.place = place.clone();
            }
            EventKind::ReviewFinished { passed, blockers, warnings, earlier, .. } => phase.reviews.push(ReviewState {
                at_ms,
                attempt: event.attempt,
                passed: *passed,
                blockers: blockers.clone(),
                warnings: warnings.clone(),
                fix: !earlier.is_empty(),
            }),
            // Worker chatter is not state; the rest is handled in `apply`.
            _ => {}
        }
    }

    /// Fills in what can only be known after every event has been seen.
    fn finish(&mut self, cost: &CostSum, any_events: bool) {
        for phase in &mut self.phases {
            phase.last_checks =
                phase.attempts.iter().rev().find(|a| !a.checks.is_empty()).map(|a| a.checks.clone()).unwrap_or_default();
        }
        self.open_question = match self.outcome {
            Some(_) => None,
            None => self.questions.iter().rfind(|q| q.answer.is_none()).cloned(),
        };
        self.cost_usd = if cost.missing { None } else { Some(cost.sum) };
        self.status = if self.outcome.is_some() {
            RunStatus::Finished
        } else if self.open_question.is_some() {
            RunStatus::WaitingForHuman
        } else if any_events {
            RunStatus::Running
        } else {
            RunStatus::NotStarted
        };
    }
}

/// The attempt an event belongs to: the one with that number, else the latest, else a new
/// bare one. Keeps a log that is missing its `AttemptStarted` readable.
fn attempt_mut(phase: &mut PhaseState, number: Option<u32>) -> &mut AttemptState {
    let found = match number {
        Some(n) => phase.attempts.iter().rposition(|a| a.number == n),
        None => phase.attempts.len().checked_sub(1),
    };
    let index = match found {
        Some(i) => i,
        None => {
            phase.attempts.push(AttemptState::new(number.unwrap_or(1)));
            phase.attempts.len() - 1
        }
    };
    &mut phase.attempts[index]
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{MissionSpec, Usage, WorkerExit};

    /// Builds a log the way the engine would, numbering and timing it as it goes.
    struct Script {
        events: Vec<Event>,
    }

    impl Script {
        fn new() -> Self {
            Self { events: Vec::new() }
        }

        fn push(&mut self, phase: Option<&str>, attempt: Option<u32>, kind: EventKind) {
            let seq = self.events.len() as u64 + 1;
            self.events.push(Event {
                seq,
                at_ms: 1_000 + seq * 100,
                run: RunId::new(1_700_000_000_000, 3),
                phase: phase.map(PhaseId::from),
                attempt,
                kind,
            });
        }
    }

    fn usage(cost: Option<f64>) -> Usage {
        Usage {
            provider: "anthropic".into(),
            model: "sonnet".into(),
            input_tokens: 100,
            output_tokens: 10,
            cache_read_tokens: 5,
            cache_write_tokens: 1,
            cost_usd: cost,
        }
    }

    fn finished(exit: WorkerExit, cost: Option<f64>) -> EventKind {
        EventKind::AttemptFinished {
            result: AttemptResult { exit, usage: usage(cost), session: Some("sess-1".into()), final_text: "done".into() },
        }
    }

    fn check_finished(name: &str, passed: bool, code: i32, tail: &str) -> EventKind {
        EventKind::CheckFinished {
            check: name.into(),
            passed,
            exit_code: Some(code),
            duration_ms: 1_500,
            output_tail: tail.into(),
            place: None,
        }
    }

    fn spec() -> MissionSpec {
        MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: Vec::new() }
    }

    /// A realistic run: `build` fails its check, retries a tier up and passes; `review`
    /// finds a blocker and asks a person, who says to accept; `ship` fails a check with an
    /// attempt that reported no cost; `docs` is skipped because `ship` failed.
    fn realistic_run() -> Script {
        let mut s = Script::new();
        let phases: Vec<PhaseId> = ["build", "review", "ship", "docs"].into_iter().map(PhaseId::from).collect();
        s.push(None, None, EventKind::RunStarted { title: "Add the parser".into(), repo: None, phases, spec: spec(), effort_recorded: false });
        s.push(
            None,
            None,
            EventKind::WorkspaceReady { path: "/tmp/ws".into(), branch: "nk/run".into(), base_commit: "abc123".into() },
        );
        // build, attempt 1: worker completes, check fails.
        s.push(Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work });
        s.push(
            Some("build"),
            Some(1),
            EventKind::AttemptStarted { runtime: Runtime::Claude, model: "sonnet".into(), tier: Tier::Work, effort: None },
        );
        s.push(Some("build"), Some(1), EventKind::WorkerText { text: "working".into() });
        s.push(
            Some("build"),
            Some(1),
            EventKind::ToolCall { call_id: "c1".into(), tool: "Edit".into(), summary: "src/lib.rs".into() },
        );
        s.push(Some("build"), Some(1), EventKind::ToolResult { call_id: "c1".into(), ok: true, summary: "ok".into() });
        s.push(Some("build"), Some(1), finished(WorkerExit::Completed, Some(0.10)));
        s.push(
            Some("build"),
            Some(1),
            EventKind::ChangeRecorded { commit: "c0ffee".into(), files_changed: 2, insertions: 30, deletions: 4 },
        );
        s.push(Some("build"), Some(1), EventKind::CheckStarted { check: "tests".into(), argv: vec!["cargo".into(), "test".into()] });
        s.push(Some("build"), Some(1), check_finished("tests", false, 101, "1 failed"));
        // build, attempt 2: a tier up, passes.
        s.push(
            Some("build"),
            Some(2),
            EventKind::AttemptStarted { runtime: Runtime::Claude, model: "opus".into(), tier: Tier::Think, effort: None },
        );
        s.push(Some("build"), Some(2), finished(WorkerExit::Completed, Some(0.25)));
        s.push(
            Some("build"),
            Some(2),
            EventKind::ChangeRecorded { commit: "beef00".into(), files_changed: 1, insertions: 5, deletions: 5 },
        );
        s.push(Some("build"), Some(2), EventKind::CheckStarted { check: "tests".into(), argv: vec!["cargo".into(), "test".into()] });
        s.push(Some("build"), Some(2), check_finished("tests", true, 0, "ok"));
        s.push(Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        // review: a blocker, a person is asked, accepts.
        s.push(Some("review"), None, EventKind::PhaseStarted { kind: PhaseKind::Review });
        s.push(
            Some("review"),
            Some(1),
            EventKind::AttemptStarted { runtime: Runtime::Codex, model: "gpt".into(), tier: Tier::Work, effort: None },
        );
        s.push(Some("review"), Some(1), finished(WorkerExit::Completed, Some(0.05)));
        s.push(
            Some("review"),
            Some(1),
            EventKind::ReviewFinished {
                passed: false,
                blockers: vec!["no tests for the error path".into()],
                warnings: vec!["naming".into()],
                earlier: Vec::new(),
                open_in_work: Vec::new(),
                open_elsewhere: Vec::new(),
            },
        );
        s.push(
            Some("review"),
            None,
            EventKind::HumanAsked {
                ask: HumanAsk {
                    ask_id: "ask-1".into(),
                    title: "Blockers left".into(),
                    detail: "1 blocker remains".into(),
                    options: vec!["accept anyway".into(), "stop".into()],
                },
            },
        );
        s.push(
            Some("review"),
            None,
            EventKind::HumanAnswered {
                answer: HumanAnswer { ask_id: "ask-1".into(), answer: "accept anyway".into(), by: "joan".into() },
            },
        );
        s.push(Some("review"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        // ship: one attempt with no reported cost, its check fails.
        s.push(Some("ship"), None, EventKind::PhaseStarted { kind: PhaseKind::Work });
        s.push(
            Some("ship"),
            Some(1),
            EventKind::AttemptStarted { runtime: Runtime::Claude, model: "sonnet".into(), tier: Tier::Work, effort: None },
        );
        s.push(None, None, EventKind::Note { level: Level::Warn, message: "fetch failed, working offline".into() });
        s.push(None, None, EventKind::Note { level: Level::Info, message: "just chatter".into() });
        s.push(Some("ship"), Some(1), finished(WorkerExit::Completed, None));
        s.push(Some("ship"), Some(1), EventKind::CheckStarted { check: "lint".into(), argv: vec!["make".into(), "lint".into()] });
        s.push(Some("ship"), Some(1), check_finished("lint", false, 2, "3 warnings"));
        s.push(
            Some("ship"),
            None,
            EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: FailReason::CheckFailed { check: "lint".into() } } },
        );
        s.push(Some("docs"), None, EventKind::PhaseSkipped { why: FailReason::DependencyFailed { phase: "ship".into() } });
        s.push(
            None,
            None,
            EventKind::RunFinished {
                outcome: RunOutcome::Failed {
                    phase: Some("ship".into()),
                    why: FailReason::CheckFailed { check: "lint".into() },
                },
            },
        );
        s
    }

    fn phase<'a>(state: &'a RunState, id: &str) -> &'a PhaseState {
        state.phase(&PhaseId::from(id)).unwrap()
    }

    #[test]
    fn folding_nothing_gives_an_empty_not_started_state() {
        let state = RunState::fold(&[]);
        assert!(state.phases.is_empty() && state.run.is_none() && state.outcome.is_none());
        assert_eq!(state.status, RunStatus::NotStarted);
        assert_eq!(state.cost_usd, Some(0.0));
    }

    #[test]
    fn fold_of_a_realistic_run_gives_every_phase_its_status_and_reason() {
        let state = RunState::fold(&realistic_run().events);
        assert_eq!(state.title.as_deref(), Some("Add the parser"));
        assert_eq!(state.status, RunStatus::Finished);
        assert_eq!(state.last_seq, 34);
        let order: Vec<&str> = state.phases.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(order, ["build", "review", "ship", "docs"]);
        let statuses: Vec<PhaseStatus> = state.phases.iter().map(|p| p.status).collect();
        assert_eq!(statuses, [PhaseStatus::Passed, PhaseStatus::Passed, PhaseStatus::Failed, PhaseStatus::Skipped]);
        assert_eq!(phase(&state, "build").failure, None);
        assert_eq!(phase(&state, "ship").failure, Some(FailReason::CheckFailed { check: "lint".into() }));
        assert_eq!(phase(&state, "docs").failure, Some(FailReason::DependencyFailed { phase: "ship".into() }));
        assert_eq!(phase(&state, "build").kind, Some(PhaseKind::Work));
        assert_eq!(phase(&state, "review").kind, Some(PhaseKind::Review));
        assert_eq!(phase(&state, "docs").kind, None);
        assert_eq!(
            state.outcome,
            Some(RunOutcome::Failed { phase: Some("ship".into()), why: FailReason::CheckFailed { check: "lint".into() } })
        );
        assert_eq!(state.workspace.as_ref().map(|w| w.branch.as_str()), Some("nk/run"));
        assert_eq!(state.duration_ms(), Some(3_300));
    }

    #[test]
    fn fold_records_each_attempt_with_its_tier_and_its_checks() {
        let state = RunState::fold(&realistic_run().events);
        let build = phase(&state, "build");
        assert_eq!(build.attempts.len(), 2);
        assert_eq!(build.attempts[0].tier, Some(Tier::Work));
        assert_eq!(build.attempts[1].tier, Some(Tier::Think));
        assert_eq!(build.attempts[0].tool_calls, 1);
        assert_eq!(build.attempts[0].change.as_ref().map(|c| c.commit.as_str()), Some("c0ffee"));
        let first_check = &build.attempts[0].checks[0];
        assert_eq!(first_check.passed, Some(false));
        assert_eq!(first_check.exit_code, Some(101));
        assert_eq!(first_check.output_tail, "1 failed");
        assert_eq!(first_check.argv, ["cargo", "test"]);
        assert_eq!(build.attempts[1].checks[0].passed, Some(true));
        // `last_checks` is the latest attempt's, so the retry's pass, not the first failure.
        assert_eq!(build.last_checks.len(), 1);
        assert_eq!(build.last_checks[0].passed, Some(true));
        let ship = phase(&state, "ship");
        assert_eq!(ship.last_checks[0].name, "lint");
        assert_eq!(ship.last_checks[0].output_tail, "3 warnings");
        assert_eq!(state.attempts, 4);
    }

    #[test]
    fn fold_keeps_review_verdicts_and_the_answered_question() {
        let state = RunState::fold(&realistic_run().events);
        let review = phase(&state, "review");
        assert_eq!(review.reviews.len(), 1);
        assert!(!review.reviews[0].passed);
        assert_eq!(review.reviews[0].blockers, ["no tests for the error path"]);
        assert_eq!(review.reviews[0].warnings, ["naming"]);
        assert_eq!(state.open_question, None);
        assert_eq!(state.questions.len(), 1);
        let answer = state.questions[0].answer.as_ref().unwrap();
        assert_eq!((answer.answer.as_str(), answer.by.as_str()), ("accept anyway", "joan"));
        assert!(state.questions[0].answered_at_ms.is_some());
    }

    #[test]
    fn fold_shows_the_open_question_and_a_waiting_status_mid_run() {
        let events = realistic_run().events;
        let asked_at = events.iter().position(|e| matches!(e.kind, EventKind::HumanAsked { .. })).unwrap();
        let state = RunState::fold(&events[..=asked_at]);
        assert_eq!(state.status, RunStatus::WaitingForHuman);
        let open = state.open_question.as_ref().unwrap();
        assert_eq!(open.ask.ask_id, "ask-1");
        assert_eq!(open.ask.options, ["accept anyway", "stop"]);
        assert_eq!(open.phase, Some(PhaseId::from("review")));
        assert_eq!(phase(&state, "review").status, PhaseStatus::Running);
        assert_eq!(phase(&state, "ship").status, PhaseStatus::Pending);
        assert_eq!(state.outcome, None);
        assert_eq!(state.duration_ms(), None);
        // The next event to follow from, to pick the run up where this state ends.
        assert_eq!(state.last_seq, asked_at as u64 + 1);
    }

    #[test]
    fn cost_is_none_when_any_finished_attempt_lacked_one() {
        let events = realistic_run().events;
        let state = RunState::fold(&events);
        assert_eq!(state.cost_usd, None);
        // Before `ship`'s attempt finished, every finished attempt had a cost.
        let before_ship = events.iter().position(|e| e.phase.as_ref().is_some_and(|p| p.as_str() == "ship")).unwrap();
        let early = RunState::fold(&events[..before_ship]);
        let total = early.cost_usd.unwrap();
        assert!((total - 0.40).abs() < 1e-9, "{total}");
    }

    #[test]
    fn tokens_are_summed_over_finished_attempts() {
        let state = RunState::fold(&realistic_run().events);
        assert_eq!(state.tokens, TokenTotals { input: 400, output: 40, cache_read: 20, cache_write: 4 });
    }

    #[test]
    fn only_warning_and_error_notes_are_kept() {
        let state = RunState::fold(&realistic_run().events);
        assert_eq!(state.notes.len(), 1);
        assert_eq!(state.notes[0].level, Level::Warn);
        assert_eq!(state.notes[0].message, "fetch failed, working offline");
    }

    #[test]
    fn a_phase_that_starts_again_after_passing_is_running_again() {
        let mut s = Script::new();
        s.push(Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work });
        s.push(Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        s.push(
            Some("build"),
            Some(2),
            EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None },
        );
        let state = RunState::fold(&s.events);
        let build = phase(&state, "build");
        assert_eq!(build.status, PhaseStatus::Running);
        assert_eq!(build.finished_at_ms, None);
        assert_eq!(state.status, RunStatus::Running);
    }

    #[test]
    fn a_cancelled_run_while_asking_has_no_open_question() {
        let mut s = Script::new();
        s.push(
            Some("build"),
            None,
            EventKind::HumanAsked {
                ask: HumanAsk { ask_id: "a".into(), title: "t".into(), detail: String::new(), options: vec!["ok".into()] },
            },
        );
        s.push(None, None, EventKind::CancelRequested { by: "joan".into() });
        s.push(None, None, EventKind::RunFinished { outcome: RunOutcome::Cancelled });
        let state = RunState::fold(&s.events);
        assert_eq!(state.open_question, None);
        assert_eq!(state.cancel_requested_by.as_deref(), Some("joan"));
        assert_eq!(state.status, RunStatus::Finished);
        assert_eq!(state.outcome, Some(RunOutcome::Cancelled));
    }

    #[test]
    fn events_that_cannot_be_placed_are_ignored() {
        let mut s = Script::new();
        s.push(None, None, EventKind::PhaseStarted { kind: PhaseKind::Work });
        s.push(
            None,
            None,
            EventKind::HumanAnswered { answer: HumanAnswer { ask_id: "never".into(), answer: "x".into(), by: "y".into() } },
        );
        let state = RunState::fold(&s.events);
        assert!(state.phases.is_empty());
        assert!(state.questions.is_empty());
        assert_eq!(state.status, RunStatus::Running);
    }

    #[test]
    fn check_events_without_an_attempt_started_still_show() {
        let mut s = Script::new();
        s.push(Some("build"), Some(3), check_finished("tests", true, 0, "ok"));
        let state = RunState::fold(&s.events);
        let build = phase(&state, "build");
        assert_eq!(build.attempts[0].number, 3);
        assert_eq!(build.last_checks[0].passed, Some(true));
    }

    #[test]
    fn state_round_trips_through_json() {
        let state = RunState::fold(&realistic_run().events);
        let json = serde_json::to_string(&state).unwrap();
        let back: RunState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
    }

    #[test]
    fn fold_is_pure_and_repeatable() {
        let events = realistic_run().events;
        assert_eq!(RunState::fold(&events), RunState::fold(&events));
    }

    fn place_event(base_ref: &str, target_commit: Option<&str>) -> EventKind {
        EventKind::PlaceRecorded {
            repository: Some(Named { id: Some("repo_1".into()), name: "crew".into() }),
            machine: Some(Named { id: None, name: "the build Mac".into() }),
            base_ref: Some(base_ref.into()),
            target: Some("lead/trunk".into()),
            target_commit: target_commit.map(str::to_string),
        }
    }

    #[test]
    fn fold_keeps_the_place_a_run_recorded() {
        let mut s = Script::new();
        s.push(None, None, EventKind::WorkspaceReady { path: "/tmp/ws".into(), branch: "nk/run".into(), base_commit: "abc123".into() });
        s.push(None, None, place_event("origin/lead/trunk", Some("a1b2c3d")));
        let state = RunState::fold(&s.events);
        let place = state.place.as_ref().unwrap();
        assert_eq!(place.repository, Some(Named { id: Some("repo_1".into()), name: "crew".into() }));
        assert_eq!(place.machine, Some(Named { id: None, name: "the build Mac".into() }));
        assert_eq!(place.base_ref.as_deref(), Some("origin/lead/trunk"));
        assert_eq!(place.target.as_deref(), Some("lead/trunk"));
        assert_eq!(place.target_commit.as_deref(), Some("a1b2c3d"));
    }

    #[test]
    fn a_run_logged_before_places_existed_has_none() {
        let state = RunState::fold(&realistic_run().events);
        assert_eq!(state.place, None);
        // And state saved before the field existed still reads.
        let mut json: serde_json::Value = serde_json::to_value(&state).unwrap();
        json.as_object_mut().unwrap().remove("place");
        let back: RunState = serde_json::from_value(json).unwrap();
        assert_eq!(back.place, None);
    }

    #[test]
    fn a_place_that_knows_nothing_is_still_a_place_and_the_first_one_stands() {
        let mut s = Script::new();
        s.push(
            None,
            None,
            EventKind::PlaceRecorded { repository: None, machine: None, base_ref: None, target: None, target_commit: None },
        );
        s.push(None, None, place_event("lead/trunk", None));
        let state = RunState::fold(&s.events);
        assert_eq!(state.place, Some(PlaceState::default()));
    }

    #[test]
    fn a_place_survives_the_state_json_round_trip_and_leaves_out_what_is_not_known() {
        let mut s = Script::new();
        s.push(None, None, place_event("lead/trunk", None));
        let state = RunState::fold(&s.events);
        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("\"base_ref\":\"lead/trunk\""), "{json}");
        assert!(!json.contains("target_commit"), "{json}");
        let back: RunState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
    }
}
