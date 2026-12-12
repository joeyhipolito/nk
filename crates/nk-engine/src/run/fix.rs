//! The loop's half of a review of a fix, and the follow-up mission.
//!
//! Under `later-reviews fix` a review that follows a send-back is told what was sent back and from which commit the fix began, and answers
//! for each blocker; nk checks the answers (`later.rs`), places the other findings by their paths, and writes what it found as one
//! `ReviewFinished`. A run that ends accepted with open findings in its work gets `followup.md` beside its log.

use super::Run;
use crate::LaterReviews;
use crate::later::{FollowUp, Lists, LaterVerdict, followup_mission, new_findings, place, record_of, set_aside_tool_notes};
use crate::prompt::ReviewVerdict;
use crate::resume::PhaseResume;
use nk_core::{EventKind, Level, Outcome, PhaseSpec};
use std::io::Write;

/// The file the follow-up mission is written to, in the run's folder.
pub(crate) const FOLLOWUP_FILE: &str = "followup.md";

/// What a review of a fix is told: the blockers that were sent back, the commit the workspace was at before the fix began, and the
/// warnings of the review that began the send-backs (they were never blockers, and nothing in a later review would show them again).
#[derive(Clone, Debug)]
pub(super) struct Later {
    pub sent_back: Vec<String>,
    pub fix_base: String,
    pub warnings: Vec<String>,
}

impl Run<'_> {
    /// Whether a review after a send-back judges the fix (the switch is `fix`).
    pub(super) fn fix_mode(&self) -> bool {
        self.parts.policy.later_reviews == LaterReviews::Fix
    }

    /// What a review that is carried on inside a round is told, read from the log: nothing for a first review, or under `full`.
    pub(super) fn later_of(&self, r: &PhaseResume) -> Option<Later> {
        (self.fix_mode() && r.rounds >= 1 && !r.sent_back.is_empty())
            .then(|| Later { sent_back: r.sent_back.clone(), fix_base: r.fix_base.clone().unwrap_or_default(), warnings: r.warnings.clone() })
    }

    /// Turns the verdict of a review of a fix into what the loop acts on, and writes it down. The findings are placed by their paths
    /// (notes first, in the log), the round's blockers are each earlier blocker that is not fixed and each `broken_by_fix` that stayed,
    /// and the one `ReviewFinished` holds the blockers, the answer for each blocker sent back, and the open findings that are new.
    pub(super) fn settle_later(&mut self, phase: &PhaseSpec, attempt: u32, later: &Later, verdict: LaterVerdict) -> Outcome<ReviewVerdict> {
        let lists = Lists {
            broken: verdict.broken_by_fix.iter().filter(|f| !f.trim().is_empty()).cloned().collect(),
            in_work: verdict.open_in_this_work.clone(),
            elsewhere: verdict.open_elsewhere.clone(),
        };
        // A note about the reviewer's own tools is no finding about the code; it stays in the log, in the review's message.
        let (lists, aside) = set_aside_tool_notes(&self.ws.path, lists);
        let (placed, mut notes) = place(&self.ws.path, &self.ws.base_commit, &later.fix_base, lists);
        notes.splice(0..0, aside);
        for (level, message) in notes {
            self.emit(Some(&phase.id), Some(attempt), EventKind::Note { level, message })?;
        }
        let (earlier, blockers) = record_of(&later.sent_back, &verdict, placed.broken);
        let (in_work, elsewhere) = new_findings(placed.in_work, placed.elsewhere, (&self.open_work, &self.open_elsewhere));
        let finished = EventKind::ReviewFinished {
            passed: blockers.is_empty(),
            blockers: blockers.clone(),
            warnings: Vec::new(),
            earlier,
            open_in_work: in_work.clone(),
            open_elsewhere: elsewhere.clone(),
        };
        self.emit(Some(&phase.id), Some(attempt), finished)?;
        if !in_work.is_empty() && !self.open_reviews.contains(&phase.id) {
            self.open_reviews.push(phase.id.clone());
        }
        self.open_work.extend(in_work);
        self.open_elsewhere.extend(elsewhere);
        Ok(ReviewVerdict { blockers, warnings: Vec::new() })
    }

    /// Writes the follow-up mission of a run that is about to end accepted, when it has open findings in its work (and only then): the
    /// file `followup.md` in the run's folder, once. A file that is there is left as it is. A failure is a Warn note and nothing else:
    /// the run is still accepted. The run's last lines name the file.
    pub(super) fn write_followup(&mut self) -> Outcome<()> {
        if !self.fix_mode() || self.open_work.is_empty() {
            return Ok(());
        }
        let warn = |run: &Self, message: String| run.emit(None, None, EventKind::Note { level: Level::Warn, message });
        // A mission with no repository works in a plain folder: there is no branch `nk/<run>` for the follow-up to start from, and a run
        // of it would start in an empty folder that holds none of this run's files.
        if self.spec.repo.is_none() {
            let message = format!(
                "the follow-up mission was not written: this mission has no repository, so there is no branch nk/{} for it to start from; the run's files are in the workspace folder that was kept: {}",
                self.run,
                self.ws.path.display()
            );
            return warn(self, message);
        }
        let Some(dir) = self.run_dir.clone() else {
            return warn(self, "the follow-up mission was not written: the folder of the run's log is not known".to_string());
        };
        // The log holds these texts cleaned (a reviewer quotes what it reads); the file beside it must too, and the same whether the run
        // was carried on or not, because a carried-on run reads them back from the log.
        let cleaned = |list: &[String]| -> Vec<String> { list.iter().map(|finding| nk_core::env::clean(finding).into_string()).collect() };
        let (in_work, elsewhere) = (cleaned(&self.open_work), cleaned(&self.open_elsewhere));
        let follow = FollowUp { spec: self.spec, run: &self.run, in_work: &in_work, elsewhere: &elsewhere, reviews: &self.open_reviews };
        let Some(text) = followup_mission(&follow) else {
            return warn(self, "the follow-up mission was not written: the run has no work phase to take its settings from".to_string());
        };
        let path = dir.join(FOLLOWUP_FILE);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(text.as_bytes()).and_then(|()| file.flush()) {
                    // Half a file would pass for a mission: take it back, and say so.
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return warn(self, format!("the follow-up mission could not be written to {}: {e}", path.display()));
                }
            }
            // Written before (a run carried on): left as it is.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return warn(self, format!("the follow-up mission could not be written to {}: {e}", path.display())),
        }
        let message = format!("follow-up mission: {} (read it, then nk check and nk run)", path.display());
        self.emit(None, None, EventKind::Note { level: Level::Info, message })
    }
}
