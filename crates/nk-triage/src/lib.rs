//! What kind of message is this?
//!
//! A person writes `@nk yow` and the agent should not spend a minute of the strongest model
//! planning a mission for a greeting. This crate decides, fast, whether a message is `Chat`
//! (nothing to do), a `Question` (wants to know something, nothing is changed), an `App`
//! request (change the Nanika app the person is using: answered with a button, never run) or
//! `Work` (wants something made, changed, fixed or run, with a size).
//!
//! Three steps, cheapest first. [`rules`] is a pure function for the cases that are certain
//! (`yow`, `thanks`, an empty message, `set theme to light`). [`classify_fast`] is one question to
//! Jev, which answers in under a second but cannot write a reply and gives up when it is unsure.
//! [`classify`] is one short read-only model call for everything else. [`triage`] runs the
//! rules and only then the model; the caller that has a Jev slots [`classify_fast`] in between.
//!
//! **Everything that goes wrong fails toward work.** A crash, a time-out, a refusal, text that
//! is not the expected JSON and an unknown word all give `Work` / `Normal` with the reason in
//! [`Triage::note`]. A wrong "chat" drops a real request on the floor; a wrong "work" only
//! costs a plan the person can stop.
#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod app;
mod fast;
mod model;
mod rules;

pub use app::AppAction;
pub use fast::classify_fast;
pub use model::classify;
pub use rules::{insist, rules, strip_mention};

use nk_core::{CancelToken, Runtime, Usage, Worker};
use std::time::Duration;

/// What a message is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A greeting, thanks, an acknowledgement or small talk: nothing to do, nothing to look up.
    Chat,
    /// Wants to know something. Nothing is to be changed.
    Question,
    /// Wants something made, changed, fixed or run.
    Work,
    /// Wants to change the Nanika app the person is using right now (its theme, notifications,
    /// layout, its settings pane). No run can do that, because a run only changes a repository;
    /// the reply offers a button and the person's own app does it.
    App,
}

impl Kind {
    /// The word for this kind, as the model writes it and as log lines say it.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Chat => "chat",
            Kind::Question => "question",
            Kind::Work => "work",
            Kind::App => "app",
        }
    }
}

/// How big a piece of work is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Size {
    /// One plain change a competent engineer would not need to plan.
    Small,
    /// An ordinary task.
    Normal,
    /// Several parts, or unclear enough that the plan matters.
    Large,
}

impl Size {
    /// The word for this size, as the model writes it and as log lines say it.
    pub fn as_str(self) -> &'static str {
        match self {
            Size::Small => "small",
            Size::Normal => "normal",
            Size::Large => "large",
        }
    }
}

/// Who decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    /// The fixed rules; no process was started.
    Rules,
    /// One call to a fast model (or its failure, which falls back to work).
    Model,
    /// One question to Jev, the evaluator model that answers in under a second.
    Jev,
}

/// The decision about one message.
#[derive(Clone, Debug, PartialEq)]
pub struct Triage {
    /// What the message is for.
    pub kind: Kind,
    /// How big the work is. `Some` only when `kind` is `Work`.
    pub size: Option<Size>,
    /// What to say back. `Some` when `kind` is `Chat` or `App`.
    pub reply: Option<String>,
    /// The button to offer with the reply. `Some` only when `kind` is `App` and the request
    /// maps onto something the app can do from a message.
    pub action: Option<AppAction>,
    /// Who decided.
    pub by: By,
    /// Why the decision fell back to work, or anything else worth knowing. `None` when the
    /// answer was clean.
    pub note: Option<String>,
    /// How long the decision took.
    pub elapsed: Duration,
    /// What the model call cost. `None` when the rules decided (they cost nothing).
    pub usage: Option<Usage>,
}

impl Triage {
    /// A decision that falls back to ordinary work, with the reason.
    pub(crate) fn fallback(note: impl Into<String>, elapsed: Duration, usage: Option<Usage>) -> Self {
        Self { kind: Kind::Work, size: Some(Size::Normal), reply: None, action: None, by: By::Model, note: Some(note.into()), elapsed, usage }
    }

    /// One plain phrase for a log line: `work (normal), by the model in 2.1s`.
    pub fn describe(&self) -> String {
        let what = match self.size {
            Some(size) => format!("{} ({})", self.kind.as_str(), size.as_str()),
            None => self.kind.as_str().to_string(),
        };
        let who = match self.by {
            By::Rules => "the rules",
            By::Model => "the model",
            By::Jev => "Jev",
        };
        let mut line = format!("{what}, by {who} in {:.1}s", self.elapsed.as_secs_f64());
        if let Some(note) = &self.note {
            line.push_str(&format!(" ({note})"));
        }
        line
    }
}

/// What to decide about, and what the decision may look at.
#[derive(Clone, Debug)]
pub struct TriageRequest {
    /// The message, as written. A leading `@name` is fine; it is taken off.
    pub text: String,
    /// Whether the channel has a repository the work would happen in.
    pub has_repo: bool,
    /// The messages of the thread before this one, oldest first. Only the last six are used.
    pub thread: Vec<String>,
    /// Which agent program answers.
    pub runtime: Runtime,
    /// The model to use on the `Quick` tier. Empty lets the worker pick its default.
    pub model: String,
    /// How long the model call may take.
    pub timeout: Duration,
}

impl TriageRequest {
    /// How long the model call may take unless told otherwise.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

    /// A request for `text` with no repository, no thread, Claude, the worker's own default
    /// model and a 20 second limit.
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into(), has_repo: false, thread: Vec::new(), runtime: Runtime::Claude, model: String::new(), timeout: Self::DEFAULT_TIMEOUT }
    }
}

/// Decides what kind of message this is: the rules first (no process, no time), and only when
/// they are not certain, one fast model call. Never fails; see the crate doc.
pub fn triage(request: &TriageRequest, worker: &dyn Worker, cancel: &CancelToken) -> Triage {
    match rules(&request.text) {
        Some(decided) => decided,
        None => classify(request, worker, cancel),
    }
}

#[cfg(test)]
mod tests;
