//! The lines of a small change, read from git. The question about delivering a change can show them when there are
//! few enough to read at a glance. Read-only, like [`plan`](crate::plan).

use crate::plan::{Repo, runner};
use crate::{Delivery, FileLines};
use nk_core::Outcome;

impl Delivery {
    /// The lines the change added and removed, file by file, in the order of [`Delivery::files`], with no context lines. A
    /// line is as git has it: `+` or `-` and then the line. `Ok(None)` when the change is more than `most` lines (added and
    /// removed together), when any file in it is not text, or when it changed no lines at all: there is nothing to read then.
    /// This is one more read of git (`git diff -U0`), made only for a change that is small.
    pub fn changed_lines(&self, most: u32) -> Outcome<Option<Vec<FileLines>>> {
        if self.files.is_empty() || self.files.iter().any(|file| file.not_text) {
            return Ok(None);
        }
        let total: u32 = self.files.iter().map(|file| file.insertions + file.deletions).sum();
        if total == 0 || total > most {
            return Ok(None);
        }
        let git = runner(&self.settings);
        let repo = Repo { git: &git, dir: &self.repo };
        let text = repo.git.cmd(repo.dir, &["diff", "-U0", "--no-renames", "--no-color", "--no-ext-diff", &self.base_commit, &self.branch_tip]).must()?;
        Ok(read_diff(&text, &self.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>()))
    }
}

/// Reads the output of `git diff -U0 --no-renames`: one section for each file, in the order git lists them, which is the order
/// of `paths` (the same names as `git diff --numstat -z` gave). A section's lines are those after its first hunk header that
/// begin with `+` or `-`. `None` when git listed another number of files than `paths`, or no file had a line.
fn read_diff(text: &str, paths: &[&str]) -> Option<Vec<FileLines>> {
    let mut sections: Vec<Vec<String>> = Vec::new();
    let mut in_hunk = false;
    for line in text.lines() {
        if line.starts_with("diff --git ") {
            sections.push(Vec::new());
            in_hunk = false;
        } else if line.starts_with("@@") {
            in_hunk = true;
        } else if in_hunk && (line.starts_with('+') || line.starts_with('-')) {
            sections.last_mut()?.push(line.to_string());
        }
    }
    if sections.len() != paths.len() {
        return None;
    }
    let found: Vec<FileLines> =
        paths.iter().zip(sections).filter(|(_, lines)| !lines.is_empty()).map(|(path, lines)| FileLines { path: (*path).to_string(), lines }).collect();
    (!found.is_empty()).then_some(found)
}
