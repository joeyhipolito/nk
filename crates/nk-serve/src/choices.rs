//! What each answer does, said to Nanika with a question.
//!
//! `nika ask` takes `--choices` (for each option, in order: the words on the button, one line of what the answer does, whether it is a
//! risk), `--summary` (what a client that draws the choices shows in place of the detail) and `--about` (one lower-case word that says
//! what the question is about, which Needs you sorts by). **This file is the one place that holds the table**: for a question's kind and
//! option, the label, the sentence and the risk. A person reads these sentences next to a button, so each says what really happens
//! (`nk-engine/src/run.rs`, `run/proof.rs`, `server/hold.rs`, `server/stop.rs`); where the brief's table and the code differed, the code won:
//!
//! - `try again` on "out of attempts" starts a fresh round (`used = 0`), not one more attempt.
//! - `accept anyway` on a review's blockers makes the review pass with them open; whether the run is accepted still depends on the rest.
//! - The same-way-with-or-without-the-work question names a check, not a phase, so its `try again` says "this phase".
//! - A worker that could not start names neither: its `use X workers for this run` moves this phase and every phase after it
//!   (the plan's own pins are set aside), its `try again` starts the same worker once more on the same model and climbs nothing, and
//!   its `stop` fails the phase and so the run. Which runtime the question is about is told from its title.
//!
//! An option's words and the answer a client sends do not change: a label is never an answer. A question whose kind or whose option the
//! table does not know has no card and is asked as it was before choice cards existed.

use crate::deliver::Choice;
use crate::state::DeliveryWords;
use nk_core::env::{Clean, clean};
use nk_nika::Arg;
use nk_engine::{QuestionAbout, QuestionKind, USE_CLAUDE_WORKERS, USE_CODEX_WORKERS};
use serde::Serialize;

/// The longest label Nanika takes, in characters.
pub(crate) const MAX_LABEL: usize = 60;
/// The longest sentence Nanika takes for what an answer does, in characters.
pub(crate) const MAX_DOES: usize = 300;

/// One option as a person sees it: the words on its button, what it does, and whether it is a risk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Button {
    pub label: Clean,
    pub does: Clean,
    pub risky: bool,
}

impl Button {
    /// A button from plain words: both are made one line (every run of white space is one space), cleaned, and cut to what Nanika takes.
    fn new(label: &str, does: &str, risky: bool) -> Self {
        Self { label: one_line(label, MAX_LABEL), does: one_line(does, MAX_DOES), risky }
    }
}

/// `text` on one line, cleaned before it is cut, cut to `max` characters ending in `…` when it was longer.
fn one_line(text: &str, max: usize) -> Clean {
    clean(&text.split_whitespace().collect::<Vec<_>>().join(" ")).clip(max)
}

/// What a question says beyond its words: a button for each option, in the order of the options, the word it is about, and for the delivery
/// the summary a client that draws choices shows in place of the detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Card {
    pub about: &'static str,
    pub buttons: Vec<Button>,
    pub summary: Option<Clean>,
}

/// One entry of the JSON `--choices` takes. The keys are written in this order.
#[derive(Serialize)]
struct Wire<'a> {
    label: &'a str,
    does: &'a str,
    risky: bool,
}

impl Card {
    /// `--choices <json> [--summary <text>] --about <word>`, as words (cleaned) and exact values.
    pub(crate) fn flags(&self) -> Vec<Arg> {
        let wire: Vec<Wire> = self.buttons.iter().map(|b| Wire { label: b.label.as_str(), does: b.does.as_str(), risky: b.risky }).collect();
        // Serialising plain strings and booleans cannot fail; a card that somehow could not be written is sent as none.
        let json = serde_json::to_string(&wire).unwrap_or_default();
        let mut args = vec![Arg::literal("--choices"), Arg::words(&clean(&json))];
        if let Some(summary) = self.summary.as_ref().filter(|s| !s.is_empty()) {
            args.push(Arg::literal("--summary"));
            args.push(Arg::words(summary));
        }
        args.push(Arg::literal("--about"));
        args.push(Arg::exact(self.about));
        args
    }
}

/// The question about a plan (`run`, `stop`).
pub(crate) fn plan_card() -> Card {
    Card {
        about: "plan",
        buttons: vec![Button::new("Run it", "Starts now, or takes its turn when another run is going.", false), Button::new("Drop it", "Nothing is run.", false)],
        summary: None,
    }
}

/// The question a paused run asks when the hold is released (`carry on`, `drop it`).
pub(crate) fn release_card() -> Card {
    Card {
        about: "hold",
        buttons: vec![
            Button::new("Carry on", "The run goes on from where it was paused.", false),
            Button::new("Drop it", "The run ends as cancelled. Its finished work stays on its branch.", false),
        ],
        summary: None,
    }
}

/// The card of one of the engine's own questions (`about` says which, `options` are its options in order). `None` when an option is one the table does not
/// know for that question: one choice for each option, or none.
pub(crate) fn run_card(about: &QuestionAbout, options: &[String]) -> Option<Card> {
    // "with phase four", not "with four": a phase's name can be any word.
    let phase = if about.name.is_empty() { "this phase".to_string() } else { format!("phase {}", about.name) };
    // A worker that could not start names its runtime where the other questions name a phase ("Codex": see `QuestionAbout::name`).
    let runtime = about.name.as_str();
    let stop_run = "The run ends as failed. Its finished work stays on its branch.";
    let button = |option: &str| -> Option<Button> {
        Some(match (about.kind, option) {
            (QuestionKind::WorkerStart, option) if option == USE_CLAUDE_WORKERS => Button::new(
                "Use Claude workers",
                "This phase and every phase after it runs on Claude workers, whatever the plan said.",
                false,
            ),
            (QuestionKind::WorkerStart, option) if option == USE_CODEX_WORKERS => Button::new(
                "Use Codex workers",
                "This phase and every phase after it runs on Codex workers, whatever the plan said.",
                false,
            ),
            (QuestionKind::WorkerStart, "try again") => Button::new("Try again", &format!("The {runtime} worker is started once more on the same model. Nothing is climbed."), false),
            (QuestionKind::WorkerStart, "stop") => Button::new("Stop", stop_run, false),
            (QuestionKind::Budget, "keep going") => Button::new("Keep going", &format!("The run carries on with {phase}."), false),
            (QuestionKind::Budget, "stop") => Button::new("Stop", "The run ends. Its finished work stays on its branch.", false),
            (QuestionKind::OutOfAttempts, "try again") => Button::new("Try again", &format!("A fresh round of attempts at {phase}."), false),
            (QuestionKind::SameTwice, "try again") => Button::new("Try again", &format!("One more attempt at {phase}."), false),
            (QuestionKind::OutOfAttempts | QuestionKind::SameTwice, "stop") => Button::new("Stop", stop_run, false),
            (QuestionKind::SameAsBefore, "accept without it") => Button::new(
                "Accept without it",
                "The phase is judged on its other checks. This one is set aside, and the log says by whom.",
                true,
            ),
            // The title of this question names the check, not the phase.
            (QuestionKind::SameAsBefore, "try again") => Button::new("Try again", "One more attempt at this phase.", false),
            (QuestionKind::SameAsBefore, "stop") => Button::new("Stop", "The phase ends.", false),
            (QuestionKind::Blockers, "accept anyway") => Button::new("Accept anyway", "The review passes with its blockers still open.", true),
            (QuestionKind::Blockers, "stop") => Button::new("Stop", stop_run, false),
            _ => return None,
        })
    };
    let buttons = options.iter().map(|option| button(option)).collect::<Option<Vec<Button>>>()?;
    Some(Card { about: about.about, buttons, summary: None })
}

/// The card of the delivery question: a button for each way offered (`offered`, in order, `leave it` last) with the sentence the card says of it (`words.does`, one for
/// each way, as `describe` wrote it), and the summary. `None` when there is not one sentence for each way.
pub(crate) fn delivery_card(offered: &[Choice], words: &DeliveryWords) -> Option<Card> {
    if words.does.len() != offered.len() {
        return None;
    }
    let target = if words.target.trim().is_empty() { "the base branch" } else { words.target.as_str() };
    let buttons = offered
        .iter()
        .zip(&words.does)
        .map(|(choice, does)| match choice {
            Choice::Merge => Button::new(&format!("Merge into {target}"), does, false),
            Choice::PullRequest => Button::new("Open a pull request", does, false),
            Choice::Patch => Button::new("Save a patch", does, false),
            Choice::Leave => Button::new("Leave it on its branch", does, false),
        })
        .collect();
    let summary = (!words.summary.trim().is_empty()).then(|| clean(&words.summary));
    Some(Card { about: "delivery", buttons, summary })
}
