//! `nk prune`: delete the `nk/<run>` branches that runs left in a repo, the ones that are
//! safe to lose, and say what was kept and why.

use nk_core::{FaultKind, Outcome};
use nk_git::{RunBranch, delete_run_branch, list_run_branches};
use std::path::{Path, PathBuf};

/// The follow-up mission a run may leave in its folder (the engine writes it; its `base:` is the run's branch).
const FOLLOWUP_FILE: &str = "followup.md";

/// What `nk prune` was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PruneArgs {
    /// The repository. `None` means the current folder.
    pub repo: Option<PathBuf>,
    /// Say what would happen and change nothing.
    pub dry_run: bool,
    /// Also delete branches whose commits are not kept anywhere else.
    pub force: bool,
}

/// What `nk prune` expects to do with a branch, judged from what `list_run_branches` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expect {
    /// Safe to delete: it is merged, or `--force` was given.
    Delete,
    /// A worktree has it checked out. It is never deleted.
    InUse,
    /// Not merged, no `--force`: `nk-git` decides when it is asked, because the branch may
    /// still be safe when its commits are on another branch, a tag or a remote branch.
    Unmerged,
    /// The run's folder holds a follow-up mission that starts from this branch (`base: nk/<run>`), and no `--force` was given. Kept
    /// whether the branch is merged or not: once it is gone the mission cannot start.
    KeepsFollowUp,
}

/// Whether the folder of the run that left `branch` holds a follow-up mission.
fn has_follow_up(branch: &RunBranch, runs_dir: Option<&Path>) -> bool {
    runs_dir.is_some_and(|dir| dir.join(branch.run.as_str()).join(FOLLOWUP_FILE).is_file())
}

/// The words that say why a branch with a follow-up is kept.
fn follow_up_why() -> String {
    format!("the follow-up mission {FOLLOWUP_FILE} in the run's folder starts from it; remove that file to let the branch go, or --force")
}

/// Judges one branch. `follow_up`: the run's folder holds a follow-up mission that starts from the branch.
pub(crate) fn expect(branch: &RunBranch, force: bool, follow_up: bool) -> Expect {
    if branch.in_use {
        Expect::InUse
    } else if follow_up && !force {
        Expect::KeepsFollowUp
    } else if force || branch.merged {
        Expect::Delete
    } else {
        Expect::Unmerged
    }
}

fn tip(branch: &RunBranch) -> String {
    branch.tip.chars().take(8).collect()
}

/// The line for a branch that was deleted.
pub(crate) fn deleted_line(branch: &RunBranch, force: bool) -> String {
    let why = if branch.merged {
        "merged into the default branch"
    } else if force {
        "forced, its commits may be lost"
    } else {
        "its commits are on another branch, tag or remote branch"
    };
    format!("deleted {} (tip {}; {why})", branch.branch, tip(branch))
}

/// The line for a branch that was kept.
pub(crate) fn kept_line(branch: &RunBranch, why: &str) -> String {
    format!("kept    {} (tip {}): {why}", branch.branch, tip(branch))
}

/// The line a dry run prints for a branch.
pub(crate) fn dry_run_line(branch: &RunBranch, expected: Expect) -> String {
    match expected {
        Expect::Delete => {
            let why = if branch.merged { "merged into the default branch" } else { "forced" };
            format!("would delete {} (tip {}; {why})", branch.branch, tip(branch))
        }
        Expect::InUse => format!("would keep   {} (tip {}): checked out in a worktree", branch.branch, tip(branch)),
        Expect::KeepsFollowUp => format!("would keep   {} (tip {}): {}", branch.branch, tip(branch), follow_up_why()),
        Expect::Unmerged => format!(
            "would keep   {} (tip {}): not merged; it would be deleted only if its commits are on another branch, tag or remote branch (a dry run does not check), or with --force",
            branch.branch,
            tip(branch)
        ),
    }
}

/// The result of a prune, for the exit code and the summary.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    pub deleted: usize,
    pub kept: usize,
    /// Branches that could not be deleted for a reason other than being unsafe to.
    pub errors: usize,
}

/// The closing line.
pub(crate) fn summary_line(tally: &Tally, dry_run: bool, total: usize) -> String {
    if total == 0 {
        return "no run branches to prune".to_string();
    }
    if dry_run {
        return format!("dry run: nothing was changed ({total} run branches)");
    }
    format!("{} deleted, {} kept", tally.deleted, tally.kept)
}

/// Lists the repo's run branches and deletes the ones that may go, calling `say` with one
/// line per branch and a closing line. `Err` only when the branches cannot be listed (not a
/// repo: `FaultKind::Invalid`).
///
/// `runs_dir` is where the runs' folders are: a branch whose run folder holds a follow-up mission is kept (it is the mission's `base:`),
/// unless `--force` was given. `None` looks at no run folder.
pub(crate) fn prune(repo: &Path, runs_dir: Option<&Path>, dry_run: bool, force: bool, say: &mut dyn FnMut(&str)) -> Outcome<Tally> {
    let branches = list_run_branches(repo)?;
    let mut tally = Tally::default();
    for branch in &branches {
        let follow_up = has_follow_up(branch, runs_dir);
        let expected = expect(branch, force, follow_up);
        if dry_run {
            say(&dry_run_line(branch, expected));
            continue;
        }
        if expected == Expect::InUse {
            tally.kept += 1;
            say(&kept_line(branch, "checked out in a worktree; remove the worktree first"));
            continue;
        }
        if expected == Expect::KeepsFollowUp {
            tally.kept += 1;
            say(&kept_line(branch, &follow_up_why()));
            continue;
        }
        match delete_run_branch(repo, &branch.run, force) {
            Ok(true) => {
                tally.deleted += 1;
                say(&deleted_line(branch, force));
                if follow_up {
                    say(&format!("        its run's follow-up mission {FOLLOWUP_FILE} starts from it and cannot start now"));
                }
            }
            Ok(false) => {
                tally.kept += 1;
                say(&kept_line(branch, "it was already gone"));
            }
            Err(fault) if fault.kind == FaultKind::Invalid => {
                tally.kept += 1;
                let why = if expected == Expect::Unmerged {
                    "it has commits that are not merged or kept anywhere else; --force deletes it and them".to_string()
                } else {
                    fault.message
                };
                say(&kept_line(branch, &why));
            }
            Err(fault) => {
                tally.kept += 1;
                tally.errors += 1;
                say(&kept_line(branch, &format!("could not delete it: {fault}")));
            }
        }
    }
    say(&summary_line(&tally, dry_run, branches.len()));
    Ok(tally)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn branch(name: &str, in_use: bool, merged: bool) -> RunBranch {
        RunBranch { branch: format!("nk/{name}"), run: name.into(), tip: "0123456789abcdef".into(), in_use, merged }
    }

    #[test]
    fn a_checked_out_branch_is_never_expected_to_go_even_with_force() {
        assert_eq!(expect(&branch("a", true, true), false, false), Expect::InUse);
        assert_eq!(expect(&branch("a", true, false), true, true), Expect::InUse);
    }

    #[test]
    fn merged_or_forced_branches_are_expected_to_go_and_the_rest_are_left_to_nk_git() {
        assert_eq!(expect(&branch("a", false, true), false, false), Expect::Delete);
        assert_eq!(expect(&branch("a", false, false), true, false), Expect::Delete);
        assert_eq!(expect(&branch("a", false, false), false, false), Expect::Unmerged);
    }

    #[test]
    fn a_branch_with_a_follow_up_mission_is_kept_merged_or_not_unless_forced() {
        assert_eq!(expect(&branch("a", false, true), false, true), Expect::KeepsFollowUp);
        assert_eq!(expect(&branch("a", false, false), false, true), Expect::KeepsFollowUp);
        assert_eq!(expect(&branch("a", false, true), true, true), Expect::Delete);
        let line = dry_run_line(&branch("a", false, true), Expect::KeepsFollowUp);
        assert!(line.starts_with("would keep   nk/a (tip 01234567): the follow-up mission followup.md"), "{line}");
    }

    #[test]
    fn the_lines_name_the_branch_its_tip_and_why() {
        let merged = branch("run_a", false, true);
        assert_eq!(deleted_line(&merged, false), "deleted nk/run_a (tip 01234567; merged into the default branch)");
        assert_eq!(deleted_line(&branch("run_b", false, false), true), "deleted nk/run_b (tip 01234567; forced, its commits may be lost)");
        assert_eq!(
            deleted_line(&branch("run_c", false, false), false),
            "deleted nk/run_c (tip 01234567; its commits are on another branch, tag or remote branch)"
        );
        assert_eq!(kept_line(&merged, "why"), "kept    nk/run_a (tip 01234567): why");
    }

    #[test]
    fn a_dry_run_describes_each_case_and_is_honest_about_what_it_cannot_know() {
        assert!(dry_run_line(&branch("a", false, true), Expect::Delete).starts_with("would delete nk/a (tip 01234567; merged"));
        assert!(dry_run_line(&branch("a", true, false), Expect::InUse).contains("checked out in a worktree"));
        let unmerged = dry_run_line(&branch("a", false, false), Expect::Unmerged);
        assert!(unmerged.contains("a dry run does not check") && unmerged.contains("--force"), "{unmerged}");
    }

    #[test]
    fn the_closing_line_counts_or_says_nothing_was_there() {
        assert_eq!(summary_line(&Tally::default(), false, 0), "no run branches to prune");
        assert_eq!(summary_line(&Tally { deleted: 2, kept: 1, errors: 0 }, false, 3), "2 deleted, 1 kept");
        assert_eq!(summary_line(&Tally::default(), true, 3), "dry run: nothing was changed (3 run branches)");
    }

    #[test]
    fn a_folder_that_is_not_a_repo_cannot_be_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = Vec::new();
        let fault = prune(dir.path(), None, false, false, &mut |l| lines.push(l.to_string())).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Invalid);
        assert!(lines.is_empty());
    }
}
