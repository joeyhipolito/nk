//! What a delivery says about the open findings a review left on an accepted run, and where its follow-up mission is.

use crate::OpenFindings;
use nk_log::RunState;
use std::path::Path;

/// The file the engine writes a run's follow-up mission to, in the run's folder.
pub(crate) const FOLLOWUP_FILE: &str = "followup.md";

/// The open findings of an accepted run, with the follow-up file when it is in the run's folder. `None` when the run has no open
/// finding (so nothing about a delivery changes), or did not end accepted.
pub(crate) fn open_findings(state: &RunState, run_dir: &Path) -> Option<OpenFindings> {
    let (in_work, elsewhere) = (state.open_in_work.len(), state.open_elsewhere.len());
    if in_work + elsewhere == 0 || !matches!(state.outcome, Some(nk_core::RunOutcome::Accepted)) {
        return None;
    }
    let file = run_dir.join(FOLLOWUP_FILE);
    Some(OpenFindings { in_work, elsewhere, follow_up: file.is_file().then_some(file) })
}

impl OpenFindings {
    /// The count in words: `3 open findings (2 in this run's work, 1 in code it did not change)`; `1 open finding (1 in this run's work)`.
    pub fn count_text(&self) -> String {
        let total = self.in_work + self.elsewhere;
        let mut parts = Vec::new();
        if self.in_work > 0 {
            parts.push(format!("{} in this run's work", self.in_work));
        }
        if self.elsewhere > 0 {
            parts.push(format!("{} in code it did not change", self.elsewhere));
        }
        format!("{total} open finding{} ({})", if total == 1 { "" } else { "s" }, parts.join(", "))
    }

    /// The lines the plan says: the count, then the follow-up file by its path, or plainly that there is none.
    pub(crate) fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!("the run was accepted with {}; delivering it goes ahead as for any accepted run", self.count_text())];
        lines.push(match &self.follow_up {
            Some(path) => format!("follow-up mission: {} (read it, then nk check and nk run)", path.display()),
            None if self.in_work == 0 => {
                "there is no follow-up mission: the open findings are all in code the run did not change, which is not part of one".to_string()
            }
            None => format!("there are open findings in the run's work but no follow-up mission ({FOLLOWUP_FILE}) in the run's folder"),
        });
        lines
    }
}
