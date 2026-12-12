//! Where a run starts from and where its work is meant to land.
//!
//! This is the one place the rule lives. `GitWorkspaces::prepare` uses it (after its fetch)
//! to pick the commit a run branches from, `GitWorkspaces::place` reports what it chose, and
//! [`start_point`] answers the same question read-only (no fetch, nothing created) so a plan
//! can say where a run would start before it does.
//!
//! The rule for a `base` that names a branch: look at the branch here (`refs/heads/<base>`)
//! and at the remote's copy of it (`refs/remotes/<remote>/<base>`).
//!
//! - only one exists: that one;
//! - both at the same commit, or the one here holds everything the remote's has: the one here;
//! - the remote's holds everything the one here has: the remote's;
//! - neither holds the other: the one here, with a warning that says so in plain words;
//! - neither seems to hold the other, but the history between them is cut off by a shallow
//!   boundary, so that cannot be known: the one here, with a warning that says the history is too
//!   short to compare.
//!
//! The remote to compare with is the one the branch here tracks, when it tracks one; otherwise
//! `origin`, or the first remote. A `base` written `remote/branch` names that remote's copy, and
//! a remote's name may hold a slash (`corp/upstream/feature` is `corp/upstream`'s `feature`).
//! Every remote the choice reads from is fetched first ([`remotes_for`]).
//!
//! With no `base` the branch is the remote's default branch (its HEAD, else `main`, else
//! `master`), and the same rule decides between its two copies. With no remote it is `HEAD`.
//! A `base` that is a tag or a commit id is taken as it is.
//!
//! The target, the branch the work is meant to land in, is the `base` when it names a branch,
//! else the remote's default branch, else the branch the folder has checked out. This is the
//! one place that rule is written ([`target_of`]).

use super::{Git, pick_remote, require_repo_root, rev_commit, symbolic_target};
use nk_core::{Fault, Outcome};
use std::path::Path;
use std::time::Duration;

#[cfg(test)]
mod round3_tests;

/// Where a run would start and where its work would land, as this computer knows it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartPoint {
    /// The commit the run would branch from.
    pub commit: String,
    /// The name that commit was taken from, as chosen: `lead/trunk` for the branch here,
    /// `origin/lead/trunk` for the remote's copy, the tag or commit id as given for those.
    /// `None` when the folder is on a detached `HEAD` and nothing was named.
    pub base_ref: Option<String>,
    /// The branch the work is meant to land in, when one can be told.
    pub target: Option<String>,
    /// The target branch's commit here, when the branch exists here.
    pub target_commit: Option<String>,
    /// A warning in plain words, when the branch here and the remote's copy have gone
    /// separate ways, or cannot be compared because the history is too short.
    pub warning: Option<String>,
}

/// What [`choose`] decided.
pub(crate) struct Choice {
    pub commit: String,
    pub base_ref: Option<String>,
    /// Said when the two copies of the branch have gone separate ways, or cannot be compared.
    pub divergence: Option<String>,
    /// Other things worth a warning when a run starts (no default branch known for a remote).
    pub notes: Vec<String>,
}

/// The remotes a choice reads from.
pub(crate) struct Remotes {
    /// The remote whose copy of the branch is compared with the one here.
    pub compare: Option<String>,
    /// Every remote the choice reads from: each is fetched before the choice is made.
    pub fetch: Vec<String>,
}

/// Where a run on `base` would start and land, from what this computer knows now. Reads
/// only: nothing is fetched and nothing is created.
///
/// `base` is a branch, tag or commit id; `None` means the remote's default branch, or `HEAD`
/// when the repository has no remote. The folder must be the top of its work tree, as for
/// `GitWorkspaces::prepare`, and is refused in the same words when it is not.
pub fn start_point(repo: &Path, base: Option<&str>) -> Outcome<StartPoint> {
    require_repo_root(repo)?;
    let picked = pick_remote(repo)?;
    let remotes = remotes_for(repo, base, picked.as_deref())?;
    let choice = choose(repo, remotes.compare.as_deref(), base)?;
    let (target, target_commit) = target_of(repo, remotes.compare.as_deref(), base)?;
    Ok(StartPoint {
        commit: choice.commit,
        base_ref: choice.base_ref,
        target,
        target_commit,
        warning: choice.divergence,
    })
}

/// The remotes a run on `base` reads from, `picked` being `origin` or else the first remote.
///
/// - a `base` that names a branch here which tracks a remote: that remote, whichever it is;
/// - a `base` written `remote/branch`, with no branch of that name here: that remote;
/// - anything else (no base, a branch that tracks nothing, a tag, a commit id): the picked one.
///
/// Compared and fetched are the same remote, so what is compared is what was just fetched.
pub(crate) fn remotes_for(repo: &Path, base: Option<&str>, picked: Option<&str>) -> Outcome<Remotes> {
    let as_picked = || Remotes {
        compare: picked.map(str::to_string),
        fetch: picked.map(str::to_string).into_iter().collect(),
    };
    let Some(base) = base.filter(|b| !b.is_empty() && !b.starts_with('-')) else {
        return Ok(as_picked());
    };
    let remotes = list_remotes(repo)?;
    if rev_commit(repo, &format!("refs/heads/{base}"))?.is_some() {
        return Ok(match tracked_remote(repo, base)? {
            Some(tracked) if remotes.contains(&tracked) => Remotes {
                compare: Some(tracked.clone()),
                fetch: vec![tracked],
            },
            _ => as_picked(),
        });
    }
    // `upstream/feature` names upstream's copy of `feature`. A remote's name may hold a slash,
    // so the longest name that starts the base wins.
    Ok(match remote_named_by(&remotes, base) {
        Some((remote, _)) => Remotes {
            compare: Some(remote.to_string()),
            fetch: vec![remote.to_string()],
        },
        None => as_picked(),
    })
}

/// The remote a `remote/branch` base names, and the branch after the remote's whole name. A
/// remote's name may hold a slash, so the longest name that starts the base wins, and what is cut
/// off is that remote's name and nothing less (`corp/upstream/feature` is `corp/upstream`'s
/// `feature`, never `upstream`'s `feature`).
fn remote_named_by<'a>(remotes: &'a [String], base: &'a str) -> Option<(&'a str, &'a str)> {
    remotes
        .iter()
        .filter_map(|r| {
            let rest = base.strip_prefix(r.as_str())?.strip_prefix('/')?;
            (!rest.is_empty()).then_some((r.as_str(), rest))
        })
        .max_by_key(|(r, _)| r.len())
}

/// The names of the repository's remotes.
fn list_remotes(repo: &Path) -> Outcome<Vec<String>> {
    let listed = Git::new(repo).arg("remote").checked()?;
    Ok(listed
        .lines()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect())
}

/// The remote branch `branch` here tracks, when it tracks one (`branch.<name>.remote`).
fn tracked_remote(repo: &Path, branch: &str) -> Outcome<Option<String>> {
    let out = Git::new(repo)
        .args(["config", "--get"])
        .arg(format!("branch.{branch}.remote"))
        .run()?;
    let name = out.stdout.trim();
    Ok(if out.ok && !name.is_empty() && name != "." {
        Some(name.to_string())
    } else {
        None
    })
}

/// Asks the remote again which branch is its default (`git remote set-head <remote> --auto`),
/// so a remote that changed its default is not read from its old one. Best effort: when the
/// remote does not answer, or does not answer within `limit` (the fetch's own time limit, so a
/// remote that answered the fetch cannot hold the run up for ever here), the default this
/// repository already knows stays.
pub(crate) fn refresh_default(repo: &Path, remote: &str, limit: Duration) -> Outcome<()> {
    Git::new(repo)
        .args(["remote", "set-head"])
        .arg(remote)
        .arg("--auto")
        .run_within(limit)?;
    Ok(())
}

/// Picks the commit a run starts from, comparing with `remote`'s copy of the branch.
pub(crate) fn choose(repo: &Path, remote: Option<&str>, base: Option<&str>) -> Outcome<Choice> {
    match base {
        Some(base) => named(repo, remote, base),
        None => default(repo, remote),
    }
}

/// The branch the work is meant to land in and that branch's commit here.
pub(crate) fn target_of(
    repo: &Path,
    remote: Option<&str>,
    base: Option<&str>,
) -> Outcome<(Option<String>, Option<String>)> {
    let Some(name) = target_name(repo, remote, base)? else {
        return Ok((None, None));
    };
    let commit = rev_commit(repo, &format!("refs/heads/{name}"))?;
    Ok((Some(name), commit))
}

fn target_name(repo: &Path, remote: Option<&str>, base: Option<&str>) -> Outcome<Option<String>> {
    if let Some(base) = base {
        if rev_commit(repo, &format!("refs/heads/{base}"))?.is_some() {
            return Ok(Some(base.to_string()));
        }
        if let Some(r) = remote
            && rev_commit(repo, &format!("refs/remotes/{r}/{base}"))?.is_some()
        {
            return Ok(Some(base.to_string()));
        }
        // `origin/lead/trunk` names the remote's copy of `lead/trunk`; the remote's whole name is
        // cut off, and it may hold a slash.
        let remotes = list_remotes(repo)?;
        if let Some((r, rest)) = remote_named_by(&remotes, base)
            && rev_commit(repo, &format!("refs/remotes/{r}/{rest}"))?.is_some()
        {
            return Ok(Some(rest.to_string()));
        }
    }
    if let Some(r) = remote
        && let Some(name) = remote_default_branch(repo, r)?
    {
        return Ok(Some(name));
    }
    current_branch(repo)
}

/// A base the mission named.
fn named(repo: &Path, remote: Option<&str>, base: &str) -> Outcome<Choice> {
    if base.is_empty() || base.starts_with('-') {
        return Err(Fault::invalid(format!(
            "base {base:?} is not a branch, tag or commit"
        )));
    }
    let here = rev_commit(repo, &format!("refs/heads/{base}"))?;
    let there = match remote {
        Some(r) => rev_commit(repo, &format!("refs/remotes/{r}/{base}"))?.map(|c| (r, c)),
        None => None,
    };
    if here.is_some() || there.is_some() {
        return between(repo, base, here, there);
    }
    // A tag, a commit id, or anything else git can name: taken as it is.
    let commit = rev_commit(repo, base)?
        .ok_or_else(|| Fault::invalid(format!("base {base:?} not found in {}", repo.display())))?;
    Ok(Choice {
        commit,
        base_ref: Some(base.to_string()),
        divergence: None,
        notes: Vec::new(),
    })
}

/// No base named: the remote's default branch, else the checked-out `HEAD`.
fn default(repo: &Path, remote: Option<&str>) -> Outcome<Choice> {
    let mut notes = Vec::new();
    if let Some(r) = remote {
        if let Some(name) = remote_default_branch(repo, r)? {
            let here = rev_commit(repo, &format!("refs/heads/{name}"))?;
            let there = rev_commit(repo, &format!("refs/remotes/{r}/{name}"))?.map(|c| (r, c));
            return between(repo, &name, here, there);
        }
        notes.push(format!(
            "no default branch known for remote {r}, using the current branch"
        ));
    }
    let commit = rev_commit(repo, "HEAD")?.ok_or_else(|| {
        Fault::invalid(format!("{} has no commits to start from", repo.display()))
    })?;
    Ok(Choice {
        commit,
        base_ref: current_branch(repo)?,
        divergence: None,
        notes,
    })
}

/// Chooses between the copy of branch `name` here and the remote's copy. At least one of
/// them exists.
fn between(
    repo: &Path,
    name: &str,
    here: Option<String>,
    there: Option<(&str, String)>,
) -> Outcome<Choice> {
    let take_here = |commit: String| Choice {
        commit,
        base_ref: Some(name.to_string()),
        divergence: None,
        notes: Vec::new(),
    };
    match (here, there) {
        (Some(here), None) => Ok(take_here(here)),
        (None, Some((remote, there))) => Ok(Choice {
            commit: there,
            base_ref: Some(format!("{remote}/{name}")),
            divergence: None,
            notes: Vec::new(),
        }),
        (Some(here), Some((remote, there))) => {
            if here == there {
                return Ok(take_here(here));
            }
            let (only_here, only_there) = counts(repo, &here, &there)?;
            if only_there == 0 {
                Ok(take_here(here))
            } else if only_here == 0 {
                Ok(Choice {
                    commit: there,
                    base_ref: Some(format!("{remote}/{name}")),
                    divergence: None,
                    notes: Vec::new(),
                })
            } else if cut_off_by_shallow(repo, &here, &there)? {
                // Neither seems to hold the other, but that is only what the history that is
                // here shows. Do not guess: take the one here and say why.
                let mut choice = take_here(here);
                choice.divergence = Some(format!(
                    "{name} here and on {remote} are at different commits, and the history is too short to compare them (it is cut off by a shallow boundary). Starting from the one here."
                ));
                Ok(choice)
            } else {
                let mut choice = take_here(here);
                choice.divergence = Some(format!(
                    "{name} here and on {remote} have gone separate ways: {only_here} {} only here, {only_there} only there. Starting from the one here.",
                    if only_here == 1 { "commit" } else { "commits" },
                ));
                Ok(choice)
            }
        }
        (None, None) => Err(Fault::internal("a branch with no copy anywhere")),
    }
}

/// Whether the history between `here` and `there` is cut off by a shallow boundary: the
/// repository is shallow and the two commits have no common ancestor in what is here. When
/// they have one, the counts of commits only on either side are right; when they have none in
/// a shallow repository, an ancestor may be hidden below the boundary.
fn cut_off_by_shallow(repo: &Path, here: &str, there: &str) -> Outcome<bool> {
    let shallow = Git::new(repo).args(["rev-parse", "--is-shallow-repository"]).run()?;
    if !shallow.ok || shallow.stdout.trim() != "true" {
        return Ok(false);
    }
    let base = Git::new(repo).arg("merge-base").arg(here).arg(there).run()?;
    Ok(!(base.ok && !base.stdout.trim().is_empty()))
}

/// How many commits only `here` has, and how many only `there` has.
fn counts(repo: &Path, here: &str, there: &str) -> Outcome<(u64, u64)> {
    let out = Git::new(repo)
        .args(["rev-list", "--left-right", "--count"])
        .arg(format!("{here}...{there}"))
        .checked()?;
    let mut numbers = out.split_whitespace().map(|n| n.parse::<u64>());
    match (numbers.next(), numbers.next()) {
        (Some(Ok(a)), Some(Ok(b))) => Ok((a, b)),
        _ => Err(Fault::io(format!(
            "git rev-list --count printed {:?}, not two numbers",
            out.trim()
        ))),
    }
}

/// The branch the folder has checked out, or `None` on a detached `HEAD`.
fn current_branch(repo: &Path) -> Outcome<Option<String>> {
    Ok(symbolic_target(repo, "HEAD")?
        .and_then(|target| target.strip_prefix("refs/heads/").map(str::to_string)))
}

/// The remote's default branch by its own name: where its `HEAD` points, else `main`, else
/// `master`, as far as this repository knows it. `prepare` asks the remote again after each
/// fetch ([`refresh_default`]), so this reads what was just learned.
pub(crate) fn remote_default_branch(repo: &Path, remote: &str) -> Outcome<Option<String>> {
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    let prefix = format!("refs/remotes/{remote}/");
    if let Some(target) = symbolic_target(repo, &head_ref)?
        && let Some(name) = target.strip_prefix(&prefix)
        && rev_commit(repo, &target)?.is_some()
    {
        return Ok(Some(name.to_string()));
    }
    for guess in ["main", "master"] {
        if rev_commit(repo, &format!("{prefix}{guess}"))?.is_some() {
            return Ok(Some(guess.to_string()));
        }
    }
    Ok(None)
}
