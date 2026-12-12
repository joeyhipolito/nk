//! The dry run: what a delivery would do, command by command, without doing it.

use crate::message::{short_run, slug};
use crate::plan::{merge_refusal, pr_branch_name};
use crate::{Checkout, DELIVERY_FILE, Delivery, MergeCheck, MergeStyle, Mode};
use serde::Serialize;
use std::path::PathBuf;

/// One thing a delivery would do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
    /// What it is for, in words.
    pub note: String,
    /// The command and its arguments. Empty for a step that is not a command.
    pub argv: Vec<String>,
    /// The folder the command runs in.
    pub cwd: Option<PathBuf>,
    /// The file the command's output is written to.
    pub stdout_to: Option<PathBuf>,
}

/// What `apply` would do now, or why it would refuse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DryRun {
    /// In the order they would happen. Empty when the delivery would be refused.
    pub steps: Vec<Step>,
    /// Why the delivery would be refused, if it would be.
    pub refusal: Option<String>,
}

impl DryRun {
    /// The dry run as plain text a person can read before saying yes.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if let Some(why) = &self.refusal {
            out.push_str(&format!("would refuse: {why}\n"));
        }
        for step in &self.steps {
            out.push_str(&format!("# {}\n", step.note));
            if step.argv.is_empty() {
                continue;
            }
            let mut line = String::from("$ ");
            if let Some(cwd) = &step.cwd {
                line.push_str(&format!("cd {} && ", quote(&cwd.to_string_lossy())));
            }
            line.push_str(&step.argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
            if let Some(file) = &step.stdout_to {
                line.push_str(&format!(" > {}", quote(&file.to_string_lossy())));
            }
            out.push_str(&line);
            out.push('\n');
        }
        out
    }
}

/// Quotes a word for display the way a shell would need it.
fn quote(word: &str) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@+,^{}~".contains(c));
    if plain { word.to_string() } else { format!("'{}'", word.replace('\'', "'\\''")) }
}

fn step(note: impl Into<String>, argv: &[&str]) -> Step {
    Step { note: note.into(), argv: argv.iter().map(|a| a.to_string()).collect(), cwd: None, stdout_to: None }
}

impl Delivery {
    /// Why a delivery now would be refused, if it would be: a patch file in the way, a
    /// dirty or conflicting target, or work the target already has.
    pub fn refusal(&self) -> Option<String> {
        match (&self.mode, &self.target) {
            (Mode::Patch { out }, _) => self.patch_path(out).err().map(|f| f.message),
            (Mode::Merge { .. }, Some(t)) => merge_refusal(t),
            (Mode::PullRequest { .. }, Some(t)) if t.merge == MergeCheck::AlreadyIn => {
                Some(format!("{} already has this work; a pull request would be empty", t.branch))
            }
            _ => None,
        }
    }

    /// What `apply` would do, command by command. Changes nothing.
    pub fn dry_run(&self) -> DryRun {
        if let Some(why) = self.refusal() {
            return DryRun { steps: Vec::new(), refusal: Some(why) };
        }
        let range = format!("{}..{}", self.base_commit, self.branch_tip);
        let mut steps = Vec::new();
        let in_repo = |mut s: Step| {
            s.cwd = Some(self.repo.clone());
            s
        };
        match (&self.mode, &self.target) {
            (Mode::Patch { out }, _) => {
                let Ok(file) = self.patch_path(out) else { return DryRun { steps, refusal: self.refusal() } };
                let mut s = in_repo(step(
                    format!("write the run's {} commit(s) as a patch file; nothing else is touched", self.commits.len()),
                    &["git", "format-patch", "--stdout", "--binary", &range],
                ));
                s.stdout_to = Some(file);
                steps.push(s);
            }
            (Mode::Merge { style, .. }, Some(t)) => {
                let tree = match &t.merge {
                    MergeCheck::Clean { tree } => tree.as_str(),
                    _ => "<tree>",
                };
                steps.push(in_repo(step(
                    "try the merge without touching any file or branch",
                    &["git", "merge-tree", "--write-tree", "--name-only", "--no-messages", &t.reference, &self.branch_tip],
                )));
                let what = match style {
                    MergeStyle::Squash => "one commit on top of the target",
                    MergeStyle::MergeCommit => "a merge commit of the target and the run's branch",
                };
                let mut commit = vec!["git", "commit-tree", tree, "-p", &t.tip];
                if *style == MergeStyle::MergeCommit {
                    commit.extend(["-p", &self.branch_tip]);
                }
                commit.extend(["-F", "-"]);
                steps.push(in_repo(step(
                    format!(
                        "make {what} from that tree; the message is built from the log ({} lines, on standard input)",
                        self.message.commit_message().lines().count()
                    ),
                    &commit,
                )));
                match &t.checkout {
                    Checkout::Clean { path } => {
                        let mut s = step(
                            format!("{} is checked out here with no uncommitted changes: move it forward there", t.branch),
                            &["git", "merge", "--ff-only", "<new commit>"],
                        );
                        s.cwd = Some(path.clone());
                        steps.push(s);
                    }
                    _ => {
                        let reason = format!("nk-deliver {}", self.run);
                        let heads = format!("refs/heads/{}", t.branch);
                        steps.push(in_repo(step(
                            format!("{} is not checked out anywhere: move the branch itself; no working folder is touched", t.branch),
                            &["git", "update-ref", "-m", &reason, &heads, "<new commit>", &t.tip],
                        )));
                    }
                }
            }
            (Mode::PullRequest { .. }, Some(t)) => {
                let remote = self.remote.as_deref().unwrap_or("origin");
                let name = pr_branch_name(&self.message.subject, &self.run);
                let spec = format!("refs/heads/{}:refs/heads/{name}", self.branch);
                steps.push(step("check that gh works before anything is pushed", &["gh", "--version"]));
                steps.push(in_repo(step(
                    format!("push the run's branch to {remote} under a readable name; never forced, never the base branch"),
                    &["git", "push", remote, &spec],
                )));
                let (base, head, title) =
                    (format!("--base={}", t.branch), format!("--head={name}"), format!("--title={}", self.message.subject));
                steps.push(in_repo(step(
                    format!(
                        "open a pull request against {}; the body is built from the log ({} lines, on standard input)",
                        t.branch,
                        self.message.body.lines().count()
                    ),
                    &["gh", "pr", "create", &base, &head, &title, "--body-file", "-"],
                )));
            }
            _ => {}
        }
        steps.push(Step {
            note: format!("record the delivery in {}", self.run_dir.join(DELIVERY_FILE).display()),
            argv: Vec::new(),
            cwd: None,
            stdout_to: None,
        });
        DryRun { steps, refusal: None }
    }

    /// The patch file a patch delivery to `out` writes, or why it cannot.
    /// The file a patch into `out` is written to: `out` itself, or a readable name inside it when it is a
    /// folder. The same run always gives the same name, which is how a patch that was already written is found.
    pub(crate) fn patch_file(&self, out: &std::path::Path) -> PathBuf {
        if out.is_dir() {
            let words = slug(&self.message.subject, 40);
            let short = short_run(&self.run);
            out.join(if words.is_empty() { format!("{short}.patch") } else { format!("{words}-{short}.patch") })
        } else {
            out.to_path_buf()
        }
    }

    pub(crate) fn patch_path(&self, out: &std::path::Path) -> nk_core::Outcome<PathBuf> {
        let file = self.patch_file(out);
        if std::fs::symlink_metadata(&file).is_ok() {
            return Err(nk_core::Fault::invalid(format!("{} already exists; not overwriting it", file.display())));
        }
        let parent = match file.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        if !parent.is_dir() {
            return Err(nk_core::Fault::invalid(format!("{} is not a folder", parent.display())));
        }
        Ok(file)
    }
}
