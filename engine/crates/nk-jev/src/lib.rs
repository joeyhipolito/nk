//! Asking Jev, a fast evaluator model, to choose among named options.
//!
//! Jev (`typesafe-ai/jev`, reached through the Vercel AI Gateway) does not write text: it
//! scores a rubric and answers in about 0.7 s for a fraction of a cent. That makes it fit for
//! the two decisions the engine wants made before any real work starts: what kind of message
//! this is (`nk-triage`) and which tier a phase should start on ([`tier_for`]).
//!
//! **Transport.** There is no HTTP crate. Each question starts `/usr/bin/curl` in a session
//! of its own with the request as a curl config on standard input (`-K -`). The gateway key
//! is part of that config and is therefore never in the arguments, never in the environment
//! (curl is started with an empty one) and never on disk beyond the person's own key file.
//! The whole exchange has a hard time limit (3 s by default).
//!
//! **The key.** [`Jev::from_key_file`] refuses a key file that is missing, empty, or readable
//! by anyone but its owner. The key never appears in an error, a log line or a `Debug`.
//!
//! **Failing.** Every failure is a [`Fault`](nk_core::Fault) with a plain reason: a time-out is
//! `FaultKind::Timeout`, everything else `Io`. Callers are expected to carry on without Jev.
#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod tier;
mod transport;

pub use tier::tier_for;

use nk_core::{Fault, FaultKind, Outcome};
use serde_json::Value;
use std::fmt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The model name sent with every request.
const MODEL: &str = "typesafe-ai/jev";
/// Where questions go.
pub(crate) const EVALUATE_URL: &str = "https://ai-gateway.vercel.sh/v1/evaluate";
/// The program that makes the request.
const CURL: &str = "/usr/bin/curl";
/// The longest key accepted, in bytes. Real keys are far shorter.
const KEY_MAX: usize = 512;

/// How long one question may take, from starting curl to reading the answer.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);

/// The gateway key. Holds the text only so it can be written to curl; it prints as nothing.
#[derive(Clone)]
pub(crate) struct Key(String);

impl Key {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(<redacted>)")
    }
}

/// One option of a question and the short rubric that says when it is the right one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// The word the option is called. Answers come back as exactly one of these.
    pub name: String,
    /// One or two sentences: when this option is the right one.
    pub rubric: String,
}

impl Choice {
    /// An option called `name` with `rubric` as its description.
    pub fn new(name: impl Into<String>, rubric: impl Into<String>) -> Self {
        Self { name: name.into(), rubric: rubric.into() }
    }
}

/// A choice among named options, about some text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// What is being judged, given to Jev as data: the message, or the task.
    pub state: String,
    /// What to decide, in a sentence.
    pub instructions: String,
    /// The options, in the order they are sent.
    pub choices: Vec<Choice>,
}

/// What Jev chose.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    /// The name of the option chosen. Always one of the question's.
    pub option: String,
    /// How likely Jev finds the chosen option, 0 to 1.
    pub probability: f64,
    /// Every option's probability, in the order the question listed them.
    pub probabilities: Vec<(String, f64)>,
    /// How long the whole exchange took.
    pub elapsed: Duration,
}

/// A way to ask Jev questions. Cheap to share between threads.
#[derive(Clone)]
pub struct Jev {
    key: Key,
    curl: PathBuf,
    timeout: Duration,
}

impl fmt::Debug for Jev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Jev").field("key", &self.key).field("timeout", &self.timeout).finish_non_exhaustive()
    }
}

impl Jev {
    /// A client with the key read from `path`.
    ///
    /// Refuses, with a plain reason that names the file and never its contents: a file that
    /// is missing or not a regular file, one that anyone but its owner can read or write (any
    /// mode wider than `0600`), and one that holds no usable key (empty, longer than 512
    /// bytes, or with spaces or control characters in it).
    pub fn from_key_file(path: &Path) -> Outcome<Self> {
        let shown = path.display();
        let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Fault::invalid(format!("the Jev key file {shown} does not exist")),
            _ => Fault::invalid(format!("the Jev key file {shown} cannot be read ({})", e.kind())),
        })?;
        if !meta.is_file() {
            return Err(Fault::invalid(format!("the Jev key file {shown} is not a regular file")));
        }
        let mode = meta.permissions().mode() & 0o7777;
        if mode & 0o177 != 0 {
            return Err(Fault::invalid(format!("the Jev key file {shown} has mode {mode:04o}; it must not be readable by anyone but you, run: chmod 600 {shown}")));
        }
        let bytes = std::fs::read(path).map_err(|e| Fault::invalid(format!("the Jev key file {shown} cannot be read ({})", e.kind())))?;
        let text = String::from_utf8_lossy(&bytes);
        let key = text.trim();
        if key.is_empty() || key.len() > KEY_MAX || !key.chars().all(|c| c.is_ascii_graphic()) {
            return Err(Fault::invalid(format!("the Jev key file {shown} does not hold a usable key (it must be one word, up to {KEY_MAX} characters)")));
        }
        Ok(Self { key: Key(key.to_string()), curl: PathBuf::from(CURL), timeout: DEFAULT_TIMEOUT })
    }

    /// The same client, starting `program` instead of `/usr/bin/curl`. For tests with a fake
    /// curl.
    pub fn with_curl(mut self, program: impl Into<PathBuf>) -> Self {
        self.curl = program.into();
        self
    }

    /// The same client with `timeout` as the limit for one question (3 s by default).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Asks `question` and returns the option Jev chose, with its probability.
    ///
    /// A question with no options, a request that cannot be sent, a time-out, a refusal by
    /// the gateway and an answer that is not the expected JSON (or that names an option the
    /// question did not offer) are all faults.
    pub fn ask(&self, question: &Question) -> Outcome<Answer> {
        if question.choices.is_empty() {
            return Err(Fault::invalid("a question to Jev needs at least one option"));
        }
        let body = request_body(question)?;
        let config = transport::curl_config(self.key.as_str(), &body);
        let done = transport::run(&self.curl, &config, self.timeout, self.key.as_str())?;
        let (option, probabilities) = read_answer(&done.stdout, question)?;
        let probability = probabilities.iter().find(|(name, _)| *name == option).map_or(0.0, |(_, p)| *p);
        Ok(Answer { option, probability, probabilities, elapsed: done.elapsed })
    }
}

/// The id the one question is sent under.
const QUESTION_ID: &str = "pick";

/// The request body, with the options in the order the question lists them (a rubric read
/// top to bottom is a different rubric from the same one shuffled).
fn request_body(question: &Question) -> Outcome<Vec<u8>> {
    let text = |value: &str| serde_json::to_string(value).map_err(|e| Fault::internal(format!("could not encode a Jev request: {e}")));
    let mut criteria = String::new();
    for (index, choice) in question.choices.iter().enumerate() {
        if index > 0 {
            criteria.push(',');
        }
        criteria.push_str(&format!("{}:{}", text(&choice.name)?, text(&choice.rubric)?));
    }
    let body = format!(
        "{{\"model\":{},\"state\":{},\"questions\":{{{}:{{\"type\":\"choice\",\"instructions\":{},\"criteria\":{{{criteria}}}}}}}}}",
        text(MODEL)?,
        text(&question.state)?,
        text(QUESTION_ID)?,
        text(&question.instructions)?,
    );
    Ok(body.into_bytes())
}

/// Reads the answer to the one question: `answers.pick.choice` and `answers.pick.probabilities`.
/// The option must be one the question offered and every probability a number from 0 to 1.
fn read_answer(bytes: &[u8], question: &Question) -> Outcome<(String, Vec<(String, f64)>)> {
    let bad = |why: &str| Fault::new(FaultKind::Io, format!("Jev's answer was not usable: {why}"));
    let value: Value = serde_json::from_slice(bytes).map_err(|_| bad("it was not JSON"))?;
    let answer = value.get("answers").and_then(|a| a.get(QUESTION_ID)).ok_or_else(|| bad("it had no answer to the question"))?;
    let chosen = answer.get("choice").and_then(Value::as_str).ok_or_else(|| bad("it named no option"))?;
    let option = question
        .choices
        .iter()
        .find(|c| c.name == chosen)
        .map(|c| c.name.clone())
        .ok_or_else(|| bad("it named an option the question did not offer"))?;
    let table = answer.get("probabilities").and_then(Value::as_object).ok_or_else(|| bad("it gave no probabilities"))?;
    let mut probabilities = Vec::new();
    for choice in &question.choices {
        if let Some(raw) = table.get(&choice.name) {
            let p = raw.as_f64().filter(|p| p.is_finite() && (0.0..=1.0).contains(p)).ok_or_else(|| bad("a probability was not a number from 0 to 1"))?;
            probabilities.push((choice.name.clone(), p));
        }
    }
    if !probabilities.iter().any(|(name, _)| *name == option) {
        return Err(bad("it gave no probability for the option it chose"));
    }
    Ok((option, probabilities))
}

#[cfg(test)]
mod tests;
