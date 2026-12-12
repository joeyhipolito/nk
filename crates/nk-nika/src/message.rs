//! The words Nanika shows. Every message is built by one pure function here, and every message is
//! [`Clean`] text: the text of an event is cleaned **before** it is cut short (a long failure
//! detail cut to 200 characters first could leave a piece of a password at the cut), and the
//! message as a whole is cleaned once more when it is put together.

use nk_core::env::{Clean, clean};
use nk_core::{FailReason, HumanAnswer, HumanAsk, PhaseId, PhaseKind, PhaseOutcome, RunId, RunOutcome, cleaned};

/// What one check did in a phase's latest attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CheckLine {
    pub name: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    /// The last non-empty line of the check's output, for failed checks.
    pub last_line: String,
}

/// Everything the phase-result message needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PhaseSummary {
    pub id: PhaseId,
    pub kind: PhaseKind,
    pub attempts: u32,
    pub checks: Vec<CheckLine>,
    pub blockers: Vec<String>,
    pub warnings: usize,
}

/// Cuts cleaned `text` to at most `max` characters, ending in `…` when cut.
pub(crate) fn clip(text: &Clean, max: usize) -> Clean {
    text.clip(max)
}

/// `text` cleaned first and then cut to at most `max` characters, ending in `…` when cut. The way
/// to shorten text that came from an event or from a program: never cut it first.
pub(crate) fn clipped(text: &str, max: usize) -> Clean {
    clean(text).clip(max)
}

/// `850ms`, `12.3s`, `4m 05s`, `1h 02m`.
pub(crate) fn format_duration(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let secs = ms / 1_000;
    if secs < 60 {
        return format!("{}.{}s", secs, (ms % 1_000) / 100);
    }
    if secs < 3_600 {
        return format!("{}m {:02}s", secs / 60, secs % 60);
    }
    format!("{}h {:02}m", secs / 3_600, (secs % 3_600) / 60)
}

/// `$0.42`, or `cost unknown` when any attempt had no reported cost.
pub(crate) fn format_cost(cost: Option<f64>) -> String {
    match cost {
        Some(usd) => format!("${usd:.2}"),
        None => "cost unknown".to_string(),
    }
}

/// A failure reason in plain words.
pub(crate) fn describe_reason(reason: &FailReason) -> Clean {
    match reason {
        FailReason::CheckFailed { check } => cleaned!("check {check} failed"),
        FailReason::ReviewBlocked { blockers } => cleaned!("review blockers were not resolved: {}", list_blockers(blockers)),
        FailReason::ReviewUnreadable => cleaned!("the review verdict could not be read"),
        FailReason::WorkerFailed { detail } => cleaned!("the worker failed: {}", clipped(detail, 200)),
        FailReason::TimedOut => cleaned!("it timed out"),
        FailReason::Cancelled => cleaned!("it was cancelled"),
        FailReason::Rejected { by } => cleaned!("{by} said stop"),
        FailReason::DependencyFailed { phase } => cleaned!("it depends on {phase}, which did not pass"),
        FailReason::Unchecked => cleaned!("it has no acceptance check"),
        FailReason::Internal { detail } => cleaned!("internal error: {}", clipped(detail, 200)),
        // Put in by the lead with core change 2.
        FailReason::OverBudget { limit_cents, spent_cents } => cleaned!(
            "it reached its spending limit of ${}.{:02} (spent ${}.{:02})",
            limit_cents / 100,
            limit_cents % 100,
            spent_cents / 100,
            spent_cents % 100
        ),
        // Put in by the lead with core change 3.
        FailReason::NoEvidence { checks } => cleaned!(
            "every check already passed before any work was done, so passing {} again would prove nothing",
            if checks.len() == 1 { "it".to_string() } else { format!("all {}", checks.len()) }
        ),
    }
}

/// The first three blockers, each cut short (after it is cleaned), with a count of the rest.
fn list_blockers(blockers: &[String]) -> Clean {
    let mut shown: Vec<Clean> = blockers.iter().take(3).map(|b| clipped(b, 120)).collect();
    if blockers.len() > 3 {
        shown.push(cleaned!("and {} more", blockers.len() - 3));
    }
    Clean::join(&shown, "; ")
}

fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn check_line_text(check: &CheckLine) -> Clean {
    if check.passed {
        return cleaned!("{} ok", check.name);
    }
    let how = match check.exit_code {
        Some(code) => format!("failed, exit {code}"),
        None => "failed, killed or timed out".to_string(),
    };
    if check.last_line.is_empty() {
        cleaned!("{} {how}", check.name)
    } else {
        cleaned!("{} {how} ({})", check.name, clipped(&check.last_line, 160))
    }
}

/// The first message of a run: its title and phase list.
pub(crate) fn run_started_text(run: &RunId, title: &str, phases: &[PhaseId]) -> Clean {
    let names: Vec<&str> = phases.iter().map(PhaseId::as_str).collect();
    cleaned!("Run started: {title}\n{run}\nPhases: {}", names.join(", "))
}

/// One short message for a finished phase: result, attempts, checks, and why it failed.
pub(crate) fn phase_result_text(summary: &PhaseSummary, outcome: &PhaseOutcome) -> Clean {
    let name = &summary.id;
    let mut text = match outcome {
        PhaseOutcome::Passed if summary.attempts > 1 => {
            format!("{name} passed after {}.", plural(summary.attempts, "attempt", "attempts"))
        }
        PhaseOutcome::Passed => format!("{name} passed."),
        PhaseOutcome::Failed { why } if summary.attempts > 0 => {
            format!("{name} FAILED after {}: {}.", plural(summary.attempts, "attempt", "attempts"), describe_reason(why))
        }
        PhaseOutcome::Failed { why } => format!("{name} FAILED: {}.", describe_reason(why)),
    };
    if !summary.checks.is_empty() {
        let checks: Vec<Clean> = summary.checks.iter().map(check_line_text).collect();
        text.push_str(&format!(" Checks: {}.", Clean::join(&checks, "; ")));
    }
    if summary.kind == PhaseKind::Review {
        if summary.warnings > 0 {
            text.push_str(&format!(" Warnings: {}.", summary.warnings));
        }
        let unresolved = matches!(outcome, PhaseOutcome::Failed { why: FailReason::ReviewBlocked { .. } });
        if !summary.blockers.is_empty() && !unresolved {
            text.push_str(&format!(" Blockers: {}.", list_blockers(&summary.blockers)));
        }
    }
    clean(&text)
}

/// A phase that never started because something it needs did not pass.
pub(crate) fn phase_skipped_text(phase: &PhaseId, why: &FailReason) -> Clean {
    cleaned!("{phase} skipped: {}.", describe_reason(why))
}

/// The question posted in the thread while the run waits for a person.
pub(crate) fn question_text(ask: &HumanAsk) -> Clean {
    let mut text = format!("Waiting for an answer: {}", ask.title);
    if !ask.options.is_empty() {
        text.push_str(&format!("\nOptions: {}", ask.options.join(", ")));
    }
    clean(&text)
}

/// The answer posted in the thread once a person has replied.
pub(crate) fn answer_text(answer: &HumanAnswer) -> Clean {
    cleaned!("Answered by {}: {}", answer.by, clipped(&answer.answer, 200))
}

/// Posted when a run ends while its question is still open. Nanika's `nika` program cannot
/// withdraw an approval, so the question stays in the person's list; this says it is dead.
pub(crate) fn abandoned_question_text(title: &str) -> Clean {
    cleaned!("The question \"{}\" was not answered before the run ended. Nobody is waiting for it, so answering it in Nanika now has no effect.", clipped(title, 200))
}

/// The last message of a run: outcome, duration and cost.
#[cfg(test)]
pub(crate) fn run_finished_text(outcome: &RunOutcome, duration_ms: u64, cost: Option<f64>) -> Clean {
    run_finished_with_open(outcome, duration_ms, cost, 0, 0)
}

/// `3 open findings (2 in this run's work, 1 in code it did not change)`; `1 open finding (1 in this run's work)`.
pub(crate) fn open_findings_text(in_work: usize, elsewhere: usize) -> String {
    let total = in_work + elsewhere;
    let mut parts = Vec::new();
    if in_work > 0 {
        parts.push(format!("{in_work} in this run's work"));
    }
    if elsewhere > 0 {
        parts.push(format!("{elsewhere} in code it did not change"));
    }
    format!("{total} open finding{} ({})", if total == 1 { "" } else { "s" }, parts.join(", "))
}

/// [`run_finished_text`], and for a run that ended accepted with open findings the count of them: `Run accepted with 3 open
/// findings (2 in this run's work, 1 in code it did not change). Took ...`. With none, or for a run that did not end accepted, it is
/// the text it was. The outcome the server is told stays `accepted`; only these words say more.
pub(crate) fn run_finished_with_open(outcome: &RunOutcome, duration_ms: u64, cost: Option<f64>, in_work: usize, elsewhere: usize) -> Clean {
    let tail = format!("Took {}, {}.", format_duration(duration_ms), format_cost(cost));
    match outcome {
        RunOutcome::Accepted if in_work + elsewhere > 0 => cleaned!("Run accepted with {}. {tail}", open_findings_text(in_work, elsewhere)),
        RunOutcome::Accepted => cleaned!("Run accepted. {tail}"),
        RunOutcome::Cancelled => cleaned!("Run cancelled. {tail}"),
        RunOutcome::Failed { phase: Some(phase), why } => cleaned!("Run failed at {phase}: {}. {tail}", describe_reason(why)),
        RunOutcome::Failed { phase: None, why } => cleaned!("Run failed: {}. {tail}", describe_reason(why)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(kind: PhaseKind, attempts: u32) -> PhaseSummary {
        PhaseSummary { id: "build".into(), kind, attempts, checks: vec![], blockers: vec![], warnings: 0 }
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(format_duration(850), "850ms");
        assert_eq!(format_duration(12_340), "12.3s");
        assert_eq!(format_duration(245_000), "4m 05s");
        assert_eq!(format_duration(3_720_000), "1h 02m");
    }

    #[test]
    fn cost_is_never_guessed() {
        assert_eq!(format_cost(Some(0.4249)), "$0.42");
        assert_eq!(format_cost(None), "cost unknown");
    }

    #[test]
    fn clip_cuts_on_a_character_boundary() {
        assert_eq!(clip(&clean("héllo wörld"), 6), "héllo…");
        assert_eq!(clip(&clean("short"), 10), "short");
        assert_eq!(clipped("héllo wörld", 6), "héllo…");
    }

    #[test]
    fn started_message_names_title_run_and_phases() {
        let text = run_started_text(&RunId::from("run_1"), "Add parser", &["plan".into(), "build".into()]);
        assert_eq!(text, "Run started: Add parser\nrun_1\nPhases: plan, build");
    }

    #[test]
    fn passed_phase_with_one_attempt_is_one_short_line() {
        let mut s = summary(PhaseKind::Work, 1);
        s.checks = vec![CheckLine { name: "tests".into(), passed: true, exit_code: Some(0), last_line: String::new() }];
        assert_eq!(phase_result_text(&s, &PhaseOutcome::Passed), "build passed. Checks: tests ok.");
    }

    #[test]
    fn passed_after_retry_says_how_many_attempts() {
        let s = summary(PhaseKind::Work, 2);
        assert_eq!(phase_result_text(&s, &PhaseOutcome::Passed), "build passed after 2 attempts.");
    }

    #[test]
    fn failed_phase_says_why_and_shows_the_failing_check() {
        let mut s = summary(PhaseKind::Work, 3);
        s.checks = vec![
            CheckLine { name: "lint".into(), passed: true, exit_code: Some(0), last_line: String::new() },
            CheckLine { name: "tests".into(), passed: false, exit_code: Some(101), last_line: "1 failed".into() },
        ];
        let why = FailReason::CheckFailed { check: "tests".into() };
        assert_eq!(
            phase_result_text(&s, &PhaseOutcome::Failed { why }),
            "build FAILED after 3 attempts: check tests failed. Checks: lint ok; tests failed, exit 101 (1 failed)."
        );
    }

    #[test]
    fn a_check_killed_by_timeout_has_no_exit_code() {
        let mut s = summary(PhaseKind::Work, 1);
        s.checks = vec![CheckLine { name: "slow".into(), passed: false, exit_code: None, last_line: String::new() }];
        let text = phase_result_text(&s, &PhaseOutcome::Failed { why: FailReason::TimedOut });
        assert!(text.ends_with("Checks: slow failed, killed or timed out."), "{text}");
    }

    #[test]
    fn blocked_review_lists_the_first_three_blockers() {
        let mut s = summary(PhaseKind::Review, 1);
        s.warnings = 2;
        let blockers: Vec<String> = (1..=5).map(|n| format!("b{n}")).collect();
        let text = phase_result_text(&s, &PhaseOutcome::Failed { why: FailReason::ReviewBlocked { blockers } });
        assert_eq!(text, "build FAILED after 1 attempt: review blockers were not resolved: b1; b2; b3; and 2 more. Warnings: 2.");
    }

    #[test]
    fn skipped_phase_names_the_dependency() {
        let text = phase_skipped_text(&"ship".into(), &FailReason::DependencyFailed { phase: "build".into() });
        assert_eq!(text, "ship skipped: it depends on build, which did not pass.");
    }

    #[test]
    fn question_and_answer_texts() {
        let ask = HumanAsk { ask_id: "a".into(), title: "Out of attempts".into(), detail: "x".into(), options: vec!["try again".into(), "stop".into()] };
        assert_eq!(question_text(&ask), "Waiting for an answer: Out of attempts\nOptions: try again, stop");
        let answer = HumanAnswer { ask_id: "a".into(), answer: "try again".into(), by: "joan".into() };
        assert_eq!(answer_text(&answer), "Answered by joan: try again");
    }

    #[test]
    fn an_abandoned_question_says_answering_it_does_nothing() {
        assert_eq!(
            abandoned_question_text("Phase build is out of attempts"),
            "The question \"Phase build is out of attempts\" was not answered before the run ended. Nobody is waiting for it, so answering it in Nanika now has no effect."
        );
    }

    #[test]
    fn finished_message_carries_outcome_duration_and_cost() {
        assert_eq!(run_finished_text(&RunOutcome::Accepted, 245_000, Some(1.5)), "Run accepted. Took 4m 05s, $1.50.");
        let failed = RunOutcome::Failed { phase: Some("build".into()), why: FailReason::TimedOut };
        assert_eq!(run_finished_text(&failed, 900, None), "Run failed at build: it timed out. Took 900ms, cost unknown.");
        assert_eq!(run_finished_text(&RunOutcome::Cancelled, 1_000, Some(0.0)), "Run cancelled. Took 1.0s, $0.00.");
    }

    // ------------------------------------------------- round 8: cleaned before it is cut

    #[test]
    fn a_failure_detail_with_a_password_is_cleaned_before_it_is_cut_so_no_piece_of_it_is_left() {
        // The review's scenario: the cut to 200 characters falls inside the password.
        for pad in 150..200 {
            let detail = format!("{} https://u:hunter2@host.example/x.git was refused", "e".repeat(pad));
            for why in [FailReason::Internal { detail: detail.clone() }, FailReason::WorkerFailed { detail }] {
                let said = describe_reason(&why);
                assert!(!said.contains("hunte") && !said.contains("hunter"), "pad {pad}: {said}");
                let finished = run_finished_text(&RunOutcome::Failed { phase: None, why }, 1_000, None);
                assert!(!finished.contains("hunte"), "pad {pad}: {finished}");
            }
        }
    }

    #[test]
    fn a_blocker_a_check_line_and_an_answer_are_cleaned_before_they_are_cut() {
        let long = |tail: &str| format!("{} {tail}", "b".repeat(112));
        let blocked = FailReason::ReviewBlocked { blockers: vec![long("https://u:hunter2@h/x")] };
        assert!(!describe_reason(&blocked).contains("hunte"));
        let mut s = summary(PhaseKind::Work, 1);
        s.checks = vec![CheckLine { name: "t".into(), passed: false, exit_code: Some(1), last_line: format!("{} https://u:hunter2@h/x", "c".repeat(150)) }];
        assert!(!phase_result_text(&s, &PhaseOutcome::Passed).contains("hunte"));
        let answer = HumanAnswer { ask_id: "a".into(), answer: format!("{} https://u:hunter2@h/x", "d".repeat(190)), by: "joan".into() };
        assert!(!answer_text(&answer).contains("hunte"));
        assert!(!abandoned_question_text(&format!("{} https://u:hunter2@h/x", "q".repeat(190))).contains("hunte"));
    }
}
