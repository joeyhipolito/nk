//! The questions the engine asks a person: one place for the words of each.
//!
//! A question is made in one place of the loop (`run.rs`, `run/proof.rs`) and recognised in others: when a run is carried
//! on with a question left open it is asked again as the question it was ([`kind_of`]), and `restore` reads a log's
//! answers to count what they gave. A title is made here by a function, and recognised here by the constant words that
//! function uses, so a change of wording cannot make the two disagree. The tests below make each title and read it back.

use nk_core::{HumanAsk, Runtime};
use std::fmt::Display;

/// The answer that lets a phase try again.
pub(crate) const TRY_AGAIN: &str = "try again";
/// The answer that ends the phase.
pub(crate) const STOP: &str = "stop";
/// The answer that accepts a review with its blockers.
pub(crate) const ACCEPT: &str = "accept anyway";
/// The answer that raises the budget.
pub(crate) const KEEP_GOING: &str = "keep going";
/// The answer that sets a check aside and judges the phase on its other checks.
pub(crate) const ACCEPT_WITHOUT: &str = "accept without it";
/// The answer that moves the rest of the run to Claude workers. The words are part of what a person is shown.
pub const USE_CLAUDE_WORKERS: &str = "use Claude workers for this run";
/// The answer that moves the rest of the run to Codex workers.
pub const USE_CODEX_WORKERS: &str = "use Codex workers for this run";

const BUDGET_END: &str = " has reached the budget";
const OUT_OF_ATTEMPTS_END: &str = " is out of attempts";
const SAME_TWICE_END: &str = " failed the same way twice";
const SAME_AS_BEFORE_END: &str = " fails the same way with or without the work";
const CHECK_START: &str = "Check `";
const REVIEW_START: &str = "Review ";
const BLOCKERS_MIDDLE: &str = " still has ";
const BLOCKERS_END: &str = " blocker(s)";
const NOT_STARTED_START: &str = "The ";
const NOT_STARTED_END: &str = " worker could not start";

/// "Phase X has reached the budget".
pub(crate) fn budget_title(phase: impl Display) -> String {
    format!("Phase {phase}{BUDGET_END}")
}

/// "Phase X is out of attempts".
pub(crate) fn out_of_attempts_title(phase: impl Display) -> String {
    format!("Phase {phase}{OUT_OF_ATTEMPTS_END}")
}

/// "Phase X failed the same way twice".
pub(crate) fn same_twice_title(phase: impl Display) -> String {
    format!("Phase {phase}{SAME_TWICE_END}")
}

/// "Check `c` fails the same way with or without the work".
pub(crate) fn same_as_before_title(check: impl Display) -> String {
    format!("{CHECK_START}{check}`{SAME_AS_BEFORE_END}")
}

/// "Review X still has N blocker(s)".
pub(crate) fn blockers_title(phase: impl Display, count: usize) -> String {
    format!("{REVIEW_START}{phase}{BLOCKERS_MIDDLE}{count}{BLOCKERS_END}")
}

/// The name of a runtime in a person's words: "Claude", "Codex".
pub(crate) fn runtime_name(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Claude => "Claude",
        Runtime::Codex => "Codex",
    }
}

/// "The Codex worker could not start": a worker ended before it produced anything.
pub(crate) fn not_started_title(runtime: Runtime) -> String {
    format!("{NOT_STARTED_START}{}{NOT_STARTED_END}", runtime_name(runtime))
}

/// The answer that moves the rest of the run to `runtime`'s workers.
pub(crate) fn use_workers(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Claude => USE_CLAUDE_WORKERS,
        Runtime::Codex => USE_CODEX_WORKERS,
    }
}

/// The runtime a "use X workers for this run" answer names (ignoring case), if it is one.
pub(crate) fn runtime_of_answer(said: &str) -> Option<Runtime> {
    [Runtime::Claude, Runtime::Codex].into_iter().find(|runtime| said.trim().eq_ignore_ascii_case(use_workers(*runtime)))
}

/// The check a same-way question is about, read back from its title.
pub(crate) fn check_in_title(title: &str) -> Option<&str> {
    title.strip_prefix(CHECK_START)?.split('`').next()
}

/// What a question the engine asked was, told from its title and its first answer. A run that is carried on with a
/// question left open asks it again as the question it was (core change 13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asked {
    /// "Phase X has reached the budget": `keep going` raises the limit and changes nothing else.
    Budget,
    /// "Phase X is out of attempts": `try again` gives a fresh allowance, one tier up.
    OutOfAttempts,
    /// "Phase X failed the same way twice": `try again` gives one more attempt, one tier up.
    SameTwice,
    /// "Check `c` fails the same way with or without the work": `accept without it` sets the check aside.
    SameAsBefore,
    /// "Review X still has N blocker(s)": `accept anyway` accepts the review with its blockers.
    Blockers,
    /// "The Codex worker could not start": the attempt ended before the worker produced anything. `use Claude workers for
    /// this run` (offered only when that runtime is there) moves the rest of the run, `try again` starts the same worker once more.
    NotStarted,
    /// A question this engine does not know.
    Other,
}

/// Which question `ask` is.
pub(crate) fn kind_of(ask: &HumanAsk) -> Asked {
    let first = ask.options.first().map(String::as_str);
    if first == Some(KEEP_GOING) && ask.title.ends_with(BUDGET_END) {
        Asked::Budget
    } else if first == Some(TRY_AGAIN) && ask.title.ends_with(OUT_OF_ATTEMPTS_END) {
        Asked::OutOfAttempts
    } else if first == Some(TRY_AGAIN) && ask.title.ends_with(SAME_TWICE_END) {
        Asked::SameTwice
    } else if first == Some(ACCEPT_WITHOUT) && ask.title.ends_with(SAME_AS_BEFORE_END) {
        Asked::SameAsBefore
    } else if first == Some(ACCEPT) && ask.title.starts_with(REVIEW_START) && ask.title.ends_with(BLOCKERS_END) {
        Asked::Blockers
    } else if ask.title.starts_with(NOT_STARTED_START)
        && ask.title.ends_with(NOT_STARTED_END)
        && first.is_some_and(|go_on| go_on == TRY_AGAIN || runtime_of_answer(go_on).is_some())
    {
        Asked::NotStarted
    } else {
        Asked::Other
    }
}

/// Which of the engine's questions a person was asked (the public face of [`Asked`], without the one that is not known).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionKind {
    /// "Phase X has reached the budget".
    Budget,
    /// "Phase X is out of attempts".
    OutOfAttempts,
    /// "Phase X failed the same way twice".
    SameTwice,
    /// "Check `c` fails the same way with or without the work".
    SameAsBefore,
    /// "Review X still has N blocker(s)".
    Blockers,
    /// "The Codex worker could not start" (or "The Claude worker could not start"): the attempt ended before the worker
    /// produced anything. It names the runtime, not a phase.
    WorkerStart,
}

/// What a question the engine asked is about, for a client that wants to say more of it than its words do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionAbout {
    /// Which of the six questions it is.
    pub kind: QuestionKind,
    /// One lower-case word for what it is about: `budget`, `attempts` or `review` (a worker that could not start is `attempts`).
    pub about: &'static str,
    /// The phase it names (the check, for [`QuestionKind::SameAsBefore`], whose title names a check and not a phase; the runtime, `Codex`
    /// or `Claude`, for [`QuestionKind::WorkerStart`], whose title names a runtime and no phase).
    pub name: String,
}

/// What `ask` is about, when it is one of the six questions this engine asks: told from its title and its first answer
/// exactly as the engine tells them (`kind_of`), so a question asked by an older engine of the same words is known too.
/// `None` for a question this engine does not know. It reads and changes nothing.
pub fn question_about(ask: &HumanAsk) -> Option<QuestionAbout> {
    let (kind, about, name) = match kind_of(ask) {
        Asked::Budget => (QuestionKind::Budget, "budget", phase_in_title(&ask.title, BUDGET_END)),
        Asked::OutOfAttempts => (QuestionKind::OutOfAttempts, "attempts", phase_in_title(&ask.title, OUT_OF_ATTEMPTS_END)),
        Asked::SameTwice => (QuestionKind::SameTwice, "attempts", phase_in_title(&ask.title, SAME_TWICE_END)),
        Asked::SameAsBefore => (QuestionKind::SameAsBefore, "attempts", check_in_title(&ask.title).unwrap_or_default().to_string()),
        Asked::Blockers => {
            let named = ask.title.strip_prefix(REVIEW_START).unwrap_or_default();
            (QuestionKind::Blockers, "review", named.split(BLOCKERS_MIDDLE).next().unwrap_or_default().to_string())
        }
        Asked::NotStarted => {
            let runtime = ask.title.strip_prefix(NOT_STARTED_START).and_then(|rest| rest.strip_suffix(NOT_STARTED_END));
            (QuestionKind::WorkerStart, "attempts", runtime.unwrap_or_default().to_string())
        }
        Asked::Other => return None,
    };
    Some(QuestionAbout { kind, about, name })
}

/// The phase in "Phase X{end}".
fn phase_in_title(title: &str, end: &str) -> String {
    title.strip_prefix("Phase ").and_then(|rest| rest.strip_suffix(end)).unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(title: String, options: &[&str]) -> HumanAsk {
        HumanAsk { ask_id: "ask-1".into(), title, detail: String::new(), options: options.iter().map(|o| o.to_string()).collect() }
    }

    #[test]
    fn every_title_that_is_made_is_recognised_as_the_question_it_is() {
        assert_eq!(kind_of(&ask(budget_title("build"), &[KEEP_GOING, STOP])), Asked::Budget);
        assert_eq!(kind_of(&ask(out_of_attempts_title("build"), &[TRY_AGAIN, STOP])), Asked::OutOfAttempts);
        assert_eq!(kind_of(&ask(same_twice_title("build"), &[TRY_AGAIN, STOP])), Asked::SameTwice);
        assert_eq!(kind_of(&ask(same_as_before_title("suite"), &[ACCEPT_WITHOUT, TRY_AGAIN, STOP])), Asked::SameAsBefore);
        assert_eq!(kind_of(&ask(blockers_title("review", 2), &[ACCEPT, STOP])), Asked::Blockers);
        assert_eq!(kind_of(&ask("Something else?".into(), &["yes"])), Asked::Other);
    }

    #[test]
    fn the_wording_is_what_people_have_read_so_far() {
        assert_eq!(budget_title("p"), "Phase p has reached the budget");
        assert_eq!(out_of_attempts_title("p"), "Phase p is out of attempts");
        assert_eq!(same_twice_title("p"), "Phase p failed the same way twice");
        assert_eq!(same_as_before_title("suite"), "Check `suite` fails the same way with or without the work");
        assert_eq!(blockers_title("r", 1), "Review r still has 1 blocker(s)");
    }

    #[test]
    fn a_question_says_what_it_is_about_and_the_phase_or_check_it_names() {
        let about = |ask: &HumanAsk| question_about(ask).map(|q| (q.kind, q.about, q.name));
        assert_eq!(about(&ask(budget_title("build"), &[KEEP_GOING, STOP])), Some((QuestionKind::Budget, "budget", "build".to_string())));
        assert_eq!(about(&ask(out_of_attempts_title("build"), &[TRY_AGAIN, STOP])), Some((QuestionKind::OutOfAttempts, "attempts", "build".to_string())));
        assert_eq!(about(&ask(same_twice_title("fix-2"), &[TRY_AGAIN, STOP])), Some((QuestionKind::SameTwice, "attempts", "fix-2".to_string())));
        assert_eq!(
            about(&ask(same_as_before_title("suite"), &[ACCEPT_WITHOUT, TRY_AGAIN, STOP])),
            Some((QuestionKind::SameAsBefore, "attempts", "suite".to_string())),
            "a check is named, not a phase"
        );
        assert_eq!(about(&ask(blockers_title("review", 2), &[ACCEPT, STOP])), Some((QuestionKind::Blockers, "review", "review".to_string())));
        assert_eq!(about(&ask("Something else?".into(), &["yes"])), None, "a question this engine does not know is about nothing it can say");
        assert_eq!(about(&ask(budget_title("build"), &["yes"])), None, "the title alone does not make it the budget's question: kind_of reads the first answer too");
    }

    #[test]
    fn the_check_a_same_way_question_is_about_is_read_back_from_its_title() {
        assert_eq!(check_in_title(&same_as_before_title("suite")), Some("suite"));
        assert_eq!(check_in_title(&out_of_attempts_title("p")), None);
    }
}
