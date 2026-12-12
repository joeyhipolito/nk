//! The one-line-per-event text that `nk run` and `nk watch` print.
//!
//! [`Narrator`] is a pure state machine: give it events in order and it gives back the line
//! to print (or nothing). It keeps only what a line needs from earlier events, such as when
//! a phase started, so a phase's finish line can say how long it took.

use crate::fmt;
use nk_core::{Event, EventKind, FailReason, Level, PhaseId, PhaseKind, PhaseOutcome, RunOutcome, Runtime, Tier, WorkerExit};
use nk_engine::CostFloor;
use std::collections::HashMap;

/// US cents as dollars: `46` is `$0.46`.
fn dollars(cents: u64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// Why something did not pass, in a short phrase.
pub(crate) fn fail_reason(why: &FailReason) -> String {
    match why {
        FailReason::CheckFailed { check } => format!("check `{check}` failed"),
        FailReason::ReviewBlocked { blockers } => match blockers.first() {
            Some(first) => format!("review blocked, {} unresolved: {}", fmt::count(blockers.len(), "blocker"), fmt::clip(first, 120)),
            None => "review blocked".to_string(),
        },
        FailReason::ReviewUnreadable => "the review could not be read".to_string(),
        FailReason::WorkerFailed { detail } => format!("worker failed: {}", fmt::clip(fmt::first_line(detail), 160)),
        FailReason::TimedOut => "timed out".to_string(),
        FailReason::Cancelled => "cancelled".to_string(),
        FailReason::Rejected { by } => format!("stopped by {by}"),
        FailReason::DependencyFailed { phase } => format!("dependency `{phase}` did not pass"),
        FailReason::Unchecked => "no acceptance check".to_string(),
        FailReason::Internal { detail } => format!("internal error: {}", fmt::clip(fmt::first_line(detail), 160)),
        FailReason::OverBudget { limit_cents, spent_cents } => {
            format!("over budget: {} spent, limit {}", dollars(*spent_cents), dollars(*limit_cents))
        }
        FailReason::NoEvidence { checks } => {
            format!("no evidence: {} already passed before any work", fmt::count(checks.len(), "check"))
        }
    }
}

/// How a run ended, in a short phrase.
pub(crate) fn run_outcome(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::Accepted => "accepted".to_string(),
        RunOutcome::Cancelled => "cancelled".to_string(),
        RunOutcome::Failed { phase: Some(phase), why } => format!("failed at `{phase}`: {}", fail_reason(why)),
        RunOutcome::Failed { phase: None, why } => format!("failed: {}", fail_reason(why)),
    }
}

/// How a run ended, with what reviews of a fix left open: `accepted with 3 open findings (2 in this run's work, 1 in code
/// it did not change)` for an accepted run that has any, and [`run_outcome`] for every other run, so a run with none reads as it did.
pub(crate) fn run_outcome_with_open(outcome: &RunOutcome, open_in_work: usize, open_elsewhere: usize) -> String {
    if matches!(outcome, RunOutcome::Accepted) && open_in_work + open_elsewhere > 0 {
        return format!(
            "accepted with {} ({open_in_work} in this run's work, {open_elsewhere} in code it did not change)",
            fmt::count(open_in_work + open_elsewhere, "open finding")
        );
    }
    run_outcome(outcome)
}

/// How a worker process ended, in a short phrase.
pub(crate) fn exit_text(exit: &WorkerExit) -> String {
    match exit {
        WorkerExit::Completed => "completed".to_string(),
        WorkerExit::Crashed { exit_code: Some(code), detail } => {
            format!("crashed (exit {code}): {}", fmt::clip(fmt::last_line(detail), 120))
        }
        WorkerExit::Crashed { exit_code: None, detail } => format!("crashed: {}", fmt::clip(fmt::last_line(detail), 120)),
        WorkerExit::TimedOut => "timed out".to_string(),
        WorkerExit::Cancelled => "cancelled".to_string(),
    }
}

/// A tier as a lower-case word.
pub(crate) fn tier_word(tier: Tier) -> &'static str {
    match tier {
        Tier::Quick => "quick",
        Tier::Work => "work",
        Tier::Think => "think",
        Tier::Apex => "apex",
    }
}

/// A runtime as a lower-case word.
pub(crate) fn runtime_word(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Claude => "claude",
        Runtime::Codex => "codex",
    }
}

/// The kind of a phase as a word.
pub(crate) fn kind_word(kind: PhaseKind) -> &'static str {
    match kind {
        PhaseKind::Work => "work",
        PhaseKind::Review => "review",
    }
}

/// How the engine's note about the follow-up mission begins (`follow-up mission: <path> (read it, then nk check and nk run)`).
const FOLLOW_UP_NOTE: &str = "follow-up mission: ";

/// Turns events into progress lines.
pub(crate) struct Narrator {
    verbose: bool,
    first_ms: Option<u64>,
    phase_started: HashMap<PhaseId, u64>,
    attempts: u32,
    cost: f64,
    /// Finished attempts that reported no cost.
    unknown_costs: u32,
    /// Finished attempts that reported one.
    attempts_priced: u32,
    /// The findings that reviews of a fix left open, as `RunState` folds them (the same text once, in order): in the run's work, and in
    /// code it did not change. They only change the line that ends an accepted run.
    open_in_work: Vec<String>,
    open_elsewhere: Vec<String>,
}

impl Narrator {
    /// A narrator for one run. `verbose` adds worker text, tool events and check starts.
    pub(crate) fn new(verbose: bool) -> Self {
        Self { verbose, first_ms: None, phase_started: HashMap::new(), attempts: 0, cost: 0.0, unknown_costs: 0, attempts_priced: 0, open_in_work: Vec::new(), open_elsewhere: Vec::new() }
    }

    /// The line for this event, or `None` when it is not worth a line. Every line starts
    /// with the time since the first event seen, like `[+1.2s]`. Every event of a run must
    /// be given, in order, even when its line will not be shown: the final line's attempt
    /// count, cost and duration are summed from them.
    pub(crate) fn line(&mut self, event: &Event) -> Option<String> {
        let first = *self.first_ms.get_or_insert(event.at_ms);
        let elapsed = event.at_ms.saturating_sub(first);
        let body = self.body(event, elapsed)?;
        Some(format!("[+{}] {body}", fmt::duration(elapsed)))
    }

    fn body(&mut self, event: &Event, elapsed: u64) -> Option<String> {
        let phase = event.phase.as_ref().map(PhaseId::as_str).unwrap_or("-");
        let attempt = event.attempt.unwrap_or(0);
        Some(match &event.kind {
            EventKind::RunStarted { title, phases, .. } => {
                format!("run started: {title} ({})", fmt::count(phases.len(), "phase"))
            }
            EventKind::RunFinished { outcome } => {
                let floor = CostFloor { known_usd: self.cost, priced_attempts: self.attempts_priced, unknown_attempts: self.unknown_costs };
                let cost = if self.unknown_costs > 0 { None } else { Some(self.cost) };
                format!(
                    "run finished: {} in {}, {}, {}",
                    run_outcome_with_open(outcome, self.open_in_work.len(), self.open_elsewhere.len()),
                    fmt::duration(elapsed),
                    fmt::count(self.attempts as usize, "attempt"),
                    fmt::cost_or_floor(cost, Some(&floor))
                )
            }
            EventKind::WorkspaceReady { path, branch, .. } => {
                if branch.is_empty() {
                    format!("workspace ready: {}", path.display())
                } else {
                    format!("workspace ready: branch {branch} in {}", path.display())
                }
            }
            EventKind::PlaceRecorded { repository, machine, base_ref, target, target_commit } => {
                let mut parts = Vec::new();
                if let Some(repository) = repository {
                    parts.push(format!("in {}", repository.name));
                }
                if let Some(base) = base_ref {
                    parts.push(format!("from {base}"));
                }
                if let Some(machine) = machine {
                    parts.push(format!("on {}", machine.name));
                }
                if let Some(target) = target {
                    parts.push(match target_commit {
                        Some(commit) => format!("to land in {target} (now at {})", fmt::short_commit(commit)),
                        None => format!("to land in {target}"),
                    });
                }
                if parts.is_empty() {
                    return None;
                }
                format!("works {}", parts.join(", "))
            }
            EventKind::PhaseStarted { kind } => {
                if let Some(id) = &event.phase {
                    self.phase_started.insert(id.clone(), event.at_ms);
                }
                format!("phase {phase} started ({})", kind_word(*kind))
            }
            EventKind::PhaseFinished { outcome } => {
                let took = event
                    .phase
                    .as_ref()
                    .and_then(|id| self.phase_started.get(id))
                    .map(|start| format!(" in {}", fmt::duration(event.at_ms.saturating_sub(*start))))
                    .unwrap_or_default();
                match outcome {
                    PhaseOutcome::Passed => format!("phase {phase} passed{took}"),
                    PhaseOutcome::Failed { why } => format!("phase {phase} FAILED{took}: {}", fail_reason(why)),
                }
            }
            EventKind::PhaseSkipped { why } => format!("phase {phase} skipped: {}", fail_reason(why)),
            EventKind::AttemptStarted { runtime, model, tier, .. } => {
                self.attempts += 1;
                let model = if model.is_empty() { "default model" } else { model.as_str() };
                format!("attempt {attempt} of {phase}: {model} ({}, {})", tier_word(*tier), runtime_word(*runtime))
            }
            EventKind::AttemptFinished { result } => {
                match result.usage.cost_usd {
                    Some(cost) => {
                        self.cost += cost;
                        self.attempts_priced += 1;
                    }
                    None => self.unknown_costs += 1,
                }
                format!("attempt {attempt} of {phase} ended: {}, {}", exit_text(&result.exit), fmt::cost(result.usage.cost_usd))
            }
            EventKind::ChangeRecorded { commit, files_changed, insertions, deletions } => format!(
                "change recorded: {}, {}, +{insertions} -{deletions}",
                fmt::short_commit(commit),
                fmt::count(*files_changed as usize, "file")
            ),
            EventKind::CheckStarted { check, argv } => {
                if !self.verbose {
                    return None;
                }
                format!("check {check} started: {}", fmt::clip(&fmt::command_text(argv), 160))
            }
            EventKind::CheckFinished { check, passed, exit_code, duration_ms, output_tail, .. } => {
                if *passed {
                    format!("check {check} passed ({})", fmt::duration(*duration_ms))
                } else {
                    let code = exit_code.map(|c| format!("exit {c}")).unwrap_or_else(|| "no exit code".to_string());
                    let last = fmt::last_line(output_tail);
                    let tail = if last.is_empty() { String::new() } else { format!(": {}", fmt::clip(last, 160)) };
                    format!("check {check} FAILED ({code}, {}){tail}", fmt::duration(*duration_ms))
                }
            }
            EventKind::BaselineFinished { check, passed, duration_ms, .. } => {
                if *passed {
                    format!("before any work, check {check} already passes ({})", fmt::duration(*duration_ms))
                } else {
                    format!("before any work, check {check} fails ({}): the work has to make it pass", fmt::duration(*duration_ms))
                }
            }
            EventKind::ReviewFinished { passed, blockers, warnings, open_in_work, open_elsewhere, .. } => {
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
                if *passed {
                    format!("review passed ({})", fmt::count(warnings.len(), "warning"))
                } else {
                    let first = blockers.first().map(|b| format!(": {}", fmt::clip(b, 160))).unwrap_or_default();
                    format!("review found {}{first}", fmt::count(blockers.len(), "blocker"))
                }
            }
            EventKind::HumanAsked { ask } => format!("question: {} [{}]", ask.title, ask.options.join(" / ")),
            EventKind::HumanAnswered { answer } => format!("answer: {} (by {})", answer.answer, answer.by),
            EventKind::CancelRequested { by } => format!("cancel requested by {by}"),
            // Written down so that a later start can end the program; said only when asked for everything.
            EventKind::ProcessStarted { pid, role, .. } => {
                if !self.verbose {
                    return None;
                }
                let what = match role {
                    nk_core::ProcessRole::Worker => "the agent",
                    nk_core::ProcessRole::Check => "a check's command",
                };
                // The first record of a program is written before it is started, with the process id 0.
                if *pid == 0 {
                    format!("{what} is about to start ({phase}, attempt {attempt})")
                } else {
                    format!("{what} runs as process {pid} ({phase}, attempt {attempt})")
                }
            }
            EventKind::Note { level, message } => match level {
                // The note that names the follow-up mission is the one Info note a person needs without asking for everything.
                Level::Info if !self.verbose && !message.starts_with(FOLLOW_UP_NOTE) => return None,
                Level::Info => format!("note: {message}"),
                Level::Warn => format!("warning: {message}"),
                Level::Error => format!("error: {message}"),
            },
            EventKind::WorkerText { text } => {
                if !self.verbose {
                    return None;
                }
                format!("worker: {}", fmt::clip(fmt::first_line(text), 200))
            }
            EventKind::ToolCall { tool, summary, .. } => {
                if !self.verbose {
                    return None;
                }
                format!("tool {tool}: {}", fmt::clip(summary, 200))
            }
            EventKind::ToolResult { ok, summary, .. } => {
                if !self.verbose {
                    return None;
                }
                format!("tool result {}: {}", if *ok { "ok" } else { "failed" }, fmt::clip(summary, 200))
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use nk_core::{AttemptResult, HumanAnswer, HumanAsk, MissionSpec, Usage};

    /// A hand-made event for tests in this crate.
    pub(crate) fn event(seq: u64, at_ms: u64, phase: Option<&str>, attempt: Option<u32>, kind: EventKind) -> Event {
        Event { seq, at_ms, run: "run_x".into(), phase: phase.map(PhaseId::from), attempt, kind }
    }

    fn spec() -> MissionSpec {
        MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: false, phases: vec![] }
    }

    pub(crate) fn finished(cost: Option<f64>, exit: WorkerExit) -> EventKind {
        EventKind::AttemptFinished {
            result: AttemptResult { exit, usage: Usage { cost_usd: cost, ..Usage::default() }, session: None, final_text: String::new() },
        }
    }

    fn narrate(verbose: bool, events: &[Event]) -> Vec<String> {
        let mut narrator = Narrator::new(verbose);
        events.iter().filter_map(|e| narrator.line(e)).collect()
    }

    /// One phase, two attempts (the first fails its check), then accepted.
    pub(crate) fn scripted_run() -> Vec<Event> {
        vec![
            event(1, 1_000, None, None, EventKind::RunStarted { title: "Build it".into(), repo: None, phases: vec!["build".into()], spec: spec(), effort_recorded: false }),
            event(2, 1_100, None, None, EventKind::WorkspaceReady { path: "/w/run".into(), branch: "nk/run".into(), base_commit: "abc".into() }),
            event(3, 1_200, Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work }),
            event(4, 1_300, Some("build"), Some(1), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "claude-sonnet-5-5".into(), tier: Tier::Work, effort: None }),
            event(5, 1_350, Some("build"), Some(1), EventKind::WorkerText { text: "thinking about it".into() }),
            event(6, 4_300, Some("build"), Some(1), finished(Some(0.25), WorkerExit::Completed)),
            event(7, 4_400, Some("build"), Some(1), EventKind::ChangeRecorded { commit: "0123456789abcdef".into(), files_changed: 1, insertions: 4, deletions: 0 }),
            event(8, 4_410, Some("build"), Some(1), EventKind::CheckStarted { check: "tests".into(), argv: vec!["true".into()] }),
            event(9, 5_610, Some("build"), Some(1), EventKind::CheckFinished { check: "tests".into(), passed: false, exit_code: Some(1), duration_ms: 1_200, output_tail: "ran\n1 failed\n".into(), place: None }),
            event(10, 5_700, Some("build"), Some(2), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "claude-opus-5-5".into(), tier: Tier::Think, effort: None }),
            event(11, 8_700, Some("build"), Some(2), finished(Some(0.5), WorkerExit::Completed)),
            event(12, 9_000, Some("build"), Some(2), EventKind::CheckFinished { check: "tests".into(), passed: true, exit_code: Some(0), duration_ms: 250, output_tail: String::new(), place: None }),
            event(13, 9_100, Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
            event(14, 66_000, None, None, EventKind::RunFinished { outcome: RunOutcome::Accepted }),
        ]
    }

    #[test]
    fn a_whole_run_reads_as_plain_lines_without_worker_chatter() {
        let expected = [
            "[+0ms] run started: Build it (1 phase)",
            "[+100ms] workspace ready: branch nk/run in /w/run",
            "[+200ms] phase build started (work)",
            "[+300ms] attempt 1 of build: claude-sonnet-5-5 (work, claude)",
            "[+3.3s] attempt 1 of build ended: completed, $0.2500",
            "[+3.4s] change recorded: 01234567, 1 file, +4 -0",
            "[+4.6s] check tests FAILED (exit 1, 1.2s): 1 failed",
            "[+4.7s] attempt 2 of build: claude-opus-5-5 (think, claude)",
            "[+7.7s] attempt 2 of build ended: completed, $0.5000",
            "[+8.0s] check tests passed (250ms)",
            "[+8.1s] phase build passed in 7.9s",
            "[+1m05s] run finished: accepted in 1m05s, 2 attempts, $0.7500",
        ];
        assert_eq!(narrate(false, &scripted_run()), expected);
    }

    #[test]
    fn the_record_written_before_a_program_starts_is_about_to_start_never_a_process_0() {
        let before = event(5, 1_300, Some("build"), Some(1), EventKind::ProcessStarted { pid: 0, started: 0, tag: 9, role: nk_core::ProcessRole::Worker });
        let after = event(6, 1_310, Some("build"), Some(1), EventKind::ProcessStarted { pid: 4242, started: 7, tag: 9, role: nk_core::ProcessRole::Check });
        assert!(narrate(false, &[before.clone(), after.clone()]).is_empty(), "said only when asked for everything");
        let lines = narrate(true, &[before, after]);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("the agent is about to start (build, attempt 1)") && !lines[0].contains("process 0"), "{}", lines[0]);
        assert!(lines[1].ends_with("a check's command runs as process 4242 (build, attempt 1)"), "{}", lines[1]);
    }

    #[test]
    fn verbose_adds_worker_text_check_starts_with_their_command_and_tools() {
        let mut events = scripted_run();
        events.push(event(15, 66_100, Some("build"), Some(1), EventKind::ToolCall { call_id: "c".into(), tool: "Bash".into(), summary: "cargo test".into() }));
        events.push(event(16, 66_200, Some("build"), Some(1), EventKind::ToolResult { call_id: "c".into(), ok: false, summary: "12 lines".into() }));
        let lines = narrate(true, &events);
        assert!(lines.contains(&"[+350ms] worker: thinking about it".to_string()), "{lines:?}");
        assert!(lines.contains(&"[+3.4s] check tests started: true".to_string()), "{lines:?}");
        assert!(lines.iter().any(|l| l.ends_with("tool Bash: cargo test")));
        assert!(lines.iter().any(|l| l.ends_with("tool result failed: 12 lines")));
        assert_eq!(lines.len(), 12 + 1 + 1 + 2);
    }

    #[test]
    fn a_check_start_shows_the_script_alone_for_a_shell_argv_and_quoted_argv_otherwise() {
        let started = |argv: &[&str]| {
            let kind = EventKind::CheckStarted { check: "c".into(), argv: argv.iter().map(|a| a.to_string()).collect() };
            narrate(true, &[event(1, 0, Some("a"), Some(1), kind)])
        };
        assert_eq!(started(&["bash", "-o", "pipefail", "-c", "cargo test | tail"]), ["[+0ms] check c started: cargo test | tail"]);
        assert_eq!(started(&["sh", "-c", "make check"]), ["[+0ms] check c started: make check"]);
        assert_eq!(started(&["grep", "a b", "f"]), ["[+0ms] check c started: grep 'a b' f"]);
    }

    #[test]
    fn a_missing_attempt_cost_makes_the_run_cost_unknown() {
        let events = vec![
            event(1, 0, Some("a"), Some(1), EventKind::AttemptStarted { runtime: Runtime::Codex, model: String::new(), tier: Tier::Quick, effort: None }),
            event(2, 10, Some("a"), Some(1), finished(None, WorkerExit::Crashed { exit_code: Some(3), detail: "boom\nfatal: no".into() })),
            event(3, 20, None, None, EventKind::RunFinished { outcome: RunOutcome::Failed { phase: Some("a".into()), why: FailReason::WorkerFailed { detail: "boom".into() } } }),
        ];
        assert_eq!(
            narrate(false, &events),
            [
                "[+0ms] attempt 1 of a: default model (quick, codex)",
                "[+10ms] attempt 1 of a ended: crashed (exit 3): fatal: no, cost unknown",
                "[+20ms] run finished: failed at `a`: worker failed: boom in 20ms, 1 attempt, cost unknown",
            ]
        );
    }

    #[test]
    fn the_closing_line_counts_what_was_reported_and_what_was_not() {
        let events = vec![
            event(1, 0, Some("a"), Some(1), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: None }),
            event(2, 10, Some("a"), Some(1), finished(Some(0.25), WorkerExit::Completed)),
            event(3, 15, Some("a"), Some(2), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Think, effort: None }),
            event(4, 20, Some("a"), Some(2), finished(None, WorkerExit::Cancelled)),
            event(5, 25, Some("a"), Some(3), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "m".into(), tier: Tier::Think, effort: None }),
            event(6, 30, Some("a"), Some(3), finished(None, WorkerExit::Cancelled)),
            event(7, 40, None, None, EventKind::RunFinished { outcome: RunOutcome::Cancelled }),
        ];
        let lines = narrate(false, &events);
        assert_eq!(lines.last().map(String::as_str), Some("[+40ms] run finished: cancelled in 40ms, 3 attempts, at least $0.2500 (2 attempts with no cost reported)"));
    }

    #[test]
    fn questions_answers_cancels_and_notes_are_shown() {
        let ask = HumanAsk { ask_id: "ask-1".into(), title: "Try again?".into(), detail: String::new(), options: vec!["try again".into(), "stop".into()] };
        let answer = HumanAnswer { ask_id: "ask-1".into(), answer: "stop".into(), by: "joan".into() };
        let events = vec![
            event(1, 0, Some("a"), None, EventKind::HumanAsked { ask }),
            event(2, 5, Some("a"), None, EventKind::HumanAnswered { answer }),
            event(3, 6, None, None, EventKind::CancelRequested { by: "ctrl-c".into() }),
            event(4, 7, None, None, EventKind::Note { level: Level::Info, message: "quiet".into() }),
            event(5, 8, None, None, EventKind::Note { level: Level::Warn, message: "fetch failed".into() }),
            event(6, 9, None, None, EventKind::Note { level: Level::Error, message: "bad".into() }),
        ];
        assert_eq!(
            narrate(false, &events),
            [
                "[+0ms] question: Try again? [try again / stop]",
                "[+5ms] answer: stop (by joan)",
                "[+6ms] cancel requested by ctrl-c",
                "[+8ms] warning: fetch failed",
                "[+9ms] error: bad",
            ]
        );
        assert_eq!(narrate(true, &events).len(), 6);
    }

    #[test]
    fn reviews_skips_and_failures_name_their_reason() {
        let events = vec![
            event(1, 0, Some("r"), Some(1), EventKind::ReviewFinished { passed: true, blockers: vec![], warnings: vec!["w".into()], earlier: Vec::new(), open_in_work: Vec::new(), open_elsewhere: Vec::new() }),
            event(2, 1, Some("r"), Some(2), EventKind::ReviewFinished { passed: false, blockers: vec!["null deref".into(), "x".into()], warnings: vec![], earlier: Vec::new(), open_in_work: Vec::new(), open_elsewhere: Vec::new() }),
            event(3, 2, Some("d"), None, EventKind::PhaseSkipped { why: FailReason::DependencyFailed { phase: "b".into() } }),
            event(4, 3, Some("b"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: FailReason::CheckFailed { check: "tests".into() } } }),
        ];
        assert_eq!(
            narrate(false, &events),
            [
                "[+0ms] review passed (1 warning)",
                "[+1ms] review found 2 blockers: null deref",
                "[+2ms] phase d skipped: dependency `b` did not pass",
                "[+3ms] phase b FAILED: check `tests` failed",
            ]
        );
    }

    #[test]
    fn reasons_and_outcomes_have_short_phrases() {
        assert_eq!(fail_reason(&FailReason::ReviewUnreadable), "the review could not be read");
        assert_eq!(fail_reason(&FailReason::Rejected { by: "joan".into() }), "stopped by joan");
        assert_eq!(fail_reason(&FailReason::Unchecked), "no acceptance check");
        assert_eq!(run_outcome(&RunOutcome::Cancelled), "cancelled");
        assert_eq!(run_outcome(&RunOutcome::Failed { phase: None, why: FailReason::TimedOut }), "failed: timed out");
        assert_eq!(exit_text(&WorkerExit::TimedOut), "timed out");
    }

    #[test]
    fn running_out_of_budget_reads_plainly_in_every_line_it_appears_in() {
        let over = FailReason::OverBudget { limit_cents: 40, spent_cents: 46 };
        assert_eq!(fail_reason(&over), "over budget: $0.46 spent, limit $0.40");
        assert_eq!(fail_reason(&FailReason::OverBudget { limit_cents: 1_050, spent_cents: 1_234 }), "over budget: $12.34 spent, limit $10.50");
        assert_eq!(fail_reason(&FailReason::OverBudget { limit_cents: 5, spent_cents: 0 }), "over budget: $0.00 spent, limit $0.05");
        let events = vec![
            event(1, 0, Some("build"), None, EventKind::PhaseStarted { kind: PhaseKind::Work }),
            event(2, 900, Some("build"), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: over.clone() } }),
            event(3, 1_000, None, None, EventKind::RunFinished { outcome: RunOutcome::Failed { phase: Some("build".into()), why: over } }),
        ];
        assert_eq!(
            narrate(false, &events),
            [
                "[+0ms] phase build started (work)",
                "[+900ms] phase build FAILED in 900ms: over budget: $0.46 spent, limit $0.40",
                "[+1.0s] run finished: failed at `build`: over budget: $0.46 spent, limit $0.40 in 1.0s, 0 attempts, $0.0000",
            ]
        );
    }
}
