//! A check that fails the same way before and after the work is not the work's fault.
//!
//! The baseline records each check's result before the first attempt. When a check that failed
//! there fails again after an attempt with the same signature (see `crate::signature`), the
//! engine does not spend another attempt or climb a tier: it asks a person at once, and with
//! nobody to ask it ends the phase.

use super::{AttemptEnd, Chosen, Rejudge, Run};
use crate::ask::{ACCEPT_WITHOUT, STOP, TRY_AGAIN, check_in_title, same_as_before_title};
use crate::signature::{failure_signature, shown};
use nk_core::{FailReason, HumanAsk, Level, Outcome, PhaseId, PhaseOutcome, PhaseSpec, Tier};


/// An attempt whose first failing check failed exactly as it did before any work.
pub(super) struct Repeat {
    /// The check's name.
    pub check: String,
    /// The attempt that was just judged.
    pub attempt: u32,
    /// The worker's final message, kept in case the check is set aside and the phase passes.
    pub final_text: String,
    /// What the failure is as an ordinary failed check.
    pub reason: FailReason,
    /// The ordinary failure text, for the next attempt's prompt if the person says try again.
    pub why: String,
    /// What the check printed, as a signature.
    pub signature: String,
}

/// A check a person agreed to do without, and who agreed.
pub(super) struct SetAside {
    pub check: String,
    pub by: String,
}

/// What a phase carried on with this question left open knows of the attempt that was judged.
pub(super) struct Left {
    /// The judged attempt's number, when the log has one.
    pub attempt: Option<u32>,
    /// What the worker said at the end of it.
    pub final_text: String,
    /// Attempts used since the phase (or its rework) began, counting that one.
    pub used: u32,
    /// Attempts the phase is allowed.
    pub budget: u32,
    /// The run rested on the question (its log ends with the rest note), as against being cut off by a crash.
    pub rested: bool,
}

/// What the person's answer means for the attempt.
pub(super) enum Settled {
    /// Carry on with this attempt end (the checks were judged again without the set-aside one).
    Go(AttemptEnd),
    /// The attempt counts as failed and the person asked for another one.
    Again(AttemptEnd),
    /// The phase ends with this reason.
    End(FailReason),
}

/// The question put to a person when a check fails the same way as before the work.
pub(super) fn repeat_detail(check: &str, attempt: u32, signature: &str) -> String {
    format!(
        "Check `{check}` failed before any work was done, and it failed the same way after attempt {attempt}. \
         The work did not cause it, and a stronger model cannot change it.\n\nWhat it showed:\n{}\n\n\
         `{ACCEPT_WITHOUT}` judges the phase on its other checks (this one is set aside, and the log says by \
         whom), `{TRY_AGAIN}` runs one more attempt, `{STOP}` ends the phase.",
        shown(signature)
    )
}

impl Run<'_> {
    /// Whether a person agreed to do without this check for this phase.
    pub(super) fn is_set_aside(&self, phase: &PhaseId, check: &str) -> bool {
        self.set_aside.get(phase).is_some_and(|set| set.iter().any(|s| s.check == check))
    }

    /// The signature of `tail` when `check` failed at the baseline of `phase` with the same
    /// one; `None` when there was no baseline for it, it passed there, or either output says
    /// nothing a comparison could use.
    pub(super) fn failed_the_same_before(&self, phase: &PhaseSpec, check: &str, tail: &str) -> Option<String> {
        let before = self.baselines.get(&phase.id)?.iter().find(|b| b.name == check && !b.passed)?;
        let (then, now) = (failure_signature(&before.output_tail), failure_signature(tail));
        (!now.is_empty() && then == now).then_some(now)
    }

    /// Asks a person what to do about a check that failed the same way as before the work, and
    /// carries the answer out. Without a person the phase ends, with no further attempts.
    pub(super) fn settle_repeat(&mut self, phase: &PhaseSpec, repeat: Repeat) -> Outcome<Settled> {
        let Repeat { check, attempt, final_text, reason, why, signature } = repeat;
        let id = &phase.id;
        let title = same_as_before_title(&check);
        let detail = repeat_detail(&check, attempt, &signature);
        match self.ask_among(id, title, detail, &[ACCEPT_WITHOUT, TRY_AGAIN, STOP])? {
            Chosen::NoGate => {
                let message = format!(
                    "stopped early because the failure repeated exactly: check `{check}` failed the same way before \
                     any work and again after attempt {attempt}, so more attempts would not help. What it \
                     showed:\n{}",
                    shown(&signature)
                );
                self.note(id, Level::Warn, message)?;
                Ok(Settled::End(reason))
            }
            Chosen::Cancelled => Ok(Settled::End(FailReason::Cancelled)),
            Chosen::Picked { index: Some(0), by } => {
                let message = format!(
                    "check `{check}` was set aside by {by}: it failed the same way before any work was done, so \
                     phase {id} is judged on its other checks"
                );
                self.note(id, Level::Warn, message)?;
                self.set_aside.entry(id.clone()).or_default().push(SetAside { check, by });
                // The attempt's work is already committed: judge it again on the other checks.
                let ended = self.run_checks(phase, attempt, final_text)?;
                Ok(Settled::Go(self.discard_after_checks(phase, attempt, ended)?))
            }
            Chosen::Picked { index: Some(1), .. } => {
                Ok(Settled::Again(AttemptEnd::Failed { reason, why, evidence: None }))
            }
            Chosen::Picked { by, .. } => Ok(Settled::End(FailReason::Rejected { by })),
        }
    }

    /// A question about a check that fails the same way with or without the work was open when the
    /// run died. Asks it again with its three answers. `Ok(Ok((tier, note)))` carries on with a
    /// fresh attempt on `tier`; `Ok(Err(outcome))` ends the phase.
    ///
    /// `accept without it` sets the check aside. For a run that rested on the question, the attempt that
    /// was judged is judged again on the other checks, with no worker and no new attempt, exactly as it
    /// would have been if the answer had come at once (its number and final message are in the log). For a
    /// run that was cut off by a crash, one more attempt is run on the same tier (the older behaviour,
    /// which the earlier rounds' tests pin). `try again` climbs a tier, as the attempt failing would have,
    /// and keeps what was used, with room for one more attempt.
    pub(super) fn resume_repeat(
        &mut self,
        phase: &PhaseSpec,
        ask: &HumanAsk,
        tier: Tier,
        left: Left,
    ) -> Outcome<Result<(Tier, Option<String>), PhaseOutcome>> {
        let id = &phase.id;
        let check = check_in_title(&ask.title).unwrap_or_default().to_string();
        let chosen = self.ask_among(id, ask.title.clone(), ask.detail.clone(), &[ACCEPT_WITHOUT, TRY_AGAIN, STOP])?;
        Ok(match chosen {
            Chosen::NoGate => {
                let detail = "the run died while waiting for a person, and no one can be asked now".to_string();
                Err(PhaseOutcome::Failed { why: FailReason::Internal { detail } })
            }
            Chosen::Cancelled => Err(PhaseOutcome::Failed { why: FailReason::Cancelled }),
            Chosen::Picked { index: Some(0), by } => {
                let message = format!(
                    "check `{check}` was set aside by {by}: it failed the same way before any work was done, so \
                     phase {id} is judged on its other checks"
                );
                self.note(id, Level::Warn, message)?;
                let note = format!(
                    "An earlier attempt was judged and a person agreed to do without check `{check}`, which failed \
                     the same way before any work was done. Look at what is committed before redoing anything. {}",
                    ask.detail
                );
                self.set_aside.entry(id.clone()).or_default().push(SetAside { check, by });
                if let (true, Some(attempt)) = (left.rested, left.attempt) {
                    self.rejudge = Some(Rejudge { attempt, final_text: left.final_text });
                    self.resume_used = Some(left.used);
                }
                Ok((tier, Some(note)))
            }
            Chosen::Picked { index: Some(1), .. } => {
                self.resume_used = Some(left.used.min(left.budget.saturating_sub(1)));
                Ok((tier.next(), Some(format!("Earlier attempts failed and a person asked for another try. {}", ask.detail))))
            }
            Chosen::Picked { by, .. } => Err(PhaseOutcome::Failed { why: FailReason::Rejected { by } }),
        })
    }

    /// `text` with a line naming the checks a person set aside for the phase, so a reviewer and
    /// later phases know the phase was not judged on them. Unchanged when none were.
    pub(super) fn with_set_aside(&self, phase: &PhaseId, text: String) -> String {
        let Some(set) = self.set_aside.get(phase).filter(|s| !s.is_empty()) else { return text };
        let names: Vec<String> = set.iter().map(|s| format!("`{}` (by {})", s.check, s.by)).collect();
        format!(
            "{text}\n\nNote: this phase was judged without {}, because a person agreed it failed the same way \
             before any work was done.",
            names.join(", ")
        )
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_title_names_the_check_it_is_about() {
        assert_eq!(check_in_title("Check `suite` fails the same way with or without the work"), Some("suite"));
        assert_eq!(check_in_title("Phase p is out of attempts"), None);
    }

    #[test]
    fn the_question_names_the_check_the_attempt_the_signature_and_the_three_answers() {
        let text = repeat_detail("suite", 2, "failing: a, b");
        assert!(text.starts_with("Check `suite` failed before any work was done, and it failed the same way after attempt 2."), "{text}");
        assert!(text.contains("failing: a, b"), "{text}");
        for answer in ["accept without it", "try again", "stop"] {
            assert!(text.contains(&format!("`{answer}`")), "{answer}: {text}");
        }
    }
}
