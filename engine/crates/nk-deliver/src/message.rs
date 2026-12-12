//! The commit message and pull request text, built from the run's log.

use nk_core::{MissionSpec, PhaseKind, RunId};
use nk_log::{PhaseStatus, RunState};
use serde::Serialize;

/// The most characters a subject line keeps.
const SUBJECT_MAX: usize = 72;
/// The most characters of an objective, or of one review warning, that are quoted.
const OBJECTIVE_MAX: usize = 160;
const WARNING_MAX: usize = 300;
/// The most review warnings quoted in all.
const WARNINGS_MAX: usize = 20;

/// Text for a commit or a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Message {
    /// One line: the mission's title.
    pub subject: String,
    /// What each phase was for, the checks that passed, review warnings, the run id, the cost.
    pub body: String,
}

impl Message {
    /// The whole commit message: subject, a blank line, the body.
    pub fn commit_message(&self) -> String {
        format!("{}\n\n{}\n", self.subject, self.body)
    }
}

/// Builds the message for a run from its mission and its folded log.
pub fn build_message(spec: &MissionSpec, state: &RunState, run: &RunId) -> Message {
    let title = one_line(&spec.title, SUBJECT_MAX);
    let subject = if title.is_empty() { format!("Nanika run {run}") } else { title };

    let mut sections: Vec<String> = Vec::new();

    let mut done = vec!["What was done:".to_string()];
    for phase in &spec.phases {
        let kind = if phase.kind == PhaseKind::Review { "review" } else { "work" };
        let status = match state.phase(&phase.id).map(|p| p.status) {
            Some(PhaseStatus::Passed) => String::new(),
            Some(other) => format!(", {}", format!("{other:?}").to_lowercase()),
            None => ", not run".to_string(),
        };
        done.push(format!("- {} ({kind}{status}): {}", phase.id, one_line(&phase.objective, OBJECTIVE_MAX)));
    }
    if done.len() > 1 {
        sections.push(done.join("\n"));
    }

    let mut checks = vec!["Checks that passed:".to_string()];
    for phase in &state.phases {
        let passed: Vec<&str> =
            phase.last_checks.iter().filter(|c| c.passed == Some(true)).map(|c| c.name.as_str()).collect();
        if !passed.is_empty() {
            checks.push(format!("- {}: {}", phase.id, passed.join(", ")));
        }
    }
    if checks.len() > 1 {
        sections.push(checks.join("\n"));
    }

    let mut warnings = vec!["Review warnings:".to_string()];
    let mut skipped = 0usize;
    // The warnings of the last verdict of a phase that is not a review of a fix: a review of a fix gives none of its own, so
    // the warnings of the review before it would be lost if the last verdict were read plainly. Under `--later-reviews full`, and in a
    // log written before reviews of a fix existed, no verdict is a review of a fix, and this is the last verdict, as it always was.
    for phase in &state.phases {
        let Some(review) = phase.reviews.iter().rev().find(|review| !review.fix) else { continue };
        for warning in &review.warnings {
            if warnings.len() > WARNINGS_MAX {
                skipped += 1;
            } else {
                warnings.push(format!("- {}: {}", phase.id, one_line(warning, WARNING_MAX)));
            }
        }
    }
    if skipped > 0 {
        warnings.push(format!("- …and {skipped} more in the run log"));
    }
    if warnings.len() > 1 {
        sections.push(warnings.join("\n"));
    }

    // The findings a review of a fix left open are said too, with where they are.
    let mut open = vec!["Open findings a review left (they block nothing):".to_string()];
    let mut skipped = 0usize;
    for (finding, place) in state
        .open_in_work
        .iter()
        .map(|f| (f, "in this run's work"))
        .chain(state.open_elsewhere.iter().map(|f| (f, "in code this run did not change")))
    {
        if open.len() > WARNINGS_MAX {
            skipped += 1;
        } else {
            open.push(format!("- {} ({place})", one_line(finding, WARNING_MAX)));
        }
    }
    if skipped > 0 {
        open.push(format!("- …and {skipped} more in the run log"));
    }
    if open.len() > 1 {
        sections.push(open.join("\n"));
    }

    sections.push(format!("Run: {run}\nCost: {}", cost_text(state.cost_usd)));
    // This text is pushed (a commit, a pull request). The log holds it cleaned when it was written by this nk, but a log
    // written before the shape pass, or by an older nk, may hold a token a reviewer quoted, so it passes the cleaner here too.
    Message { subject: nk_core::env::clean(&subject).into_string(), body: nk_core::env::clean(&sections.join("\n\n")).into_string() }
}

/// Money for people: cents normally, more digits when the amount is tiny, "unknown" when
/// some attempt reported no cost.
fn cost_text(cost: Option<f64>) -> String {
    match cost {
        None => "unknown".to_string(),
        Some(c) if c >= 0.01 || c == 0.0 => format!("${c:.2}"),
        Some(c) => format!("${c:.4}"),
    }
}

/// The first line of `text` with runs of whitespace collapsed, cut to `max` characters.
pub(crate) fn one_line(text: &str, max: usize) -> String {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    match collapsed.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", collapsed[..cut].trim_end()),
        None => collapsed,
    }
}

/// A name safe to put in a branch or file name: lowercase letters, digits and single
/// dashes, at most `max` characters, no dash at either end.
pub(crate) fn slug(text: &str, max: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.truncate(max);
    out.trim_end_matches('-').to_string()
}

/// The last eight characters of the run id's own part, enough to tell runs apart.
pub(crate) fn short_run(run: &RunId) -> String {
    let id = run.as_str();
    let tail = id.rsplit('-').next().unwrap_or(id);
    let chars: Vec<char> = tail.chars().collect();
    chars[chars.len().saturating_sub(8)..].iter().collect()
}
