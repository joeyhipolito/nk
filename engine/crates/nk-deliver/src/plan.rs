//! Reading a run and its repository to say what a delivery would involve. Read-only.

use crate::cmd::{Output, Runner};
use crate::message::{build_message, short_run, slug};
use crate::{
    Checkout, CommitInfo, DELIVERY_FILE, Delivery, FileStat, MergeCheck, Mode, Moved, Settings, Stat, Target,
};
use nk_core::{EventKind, Fault, FailReason, MissionSpec, Outcome, RunOutcome};
use nk_log::{EVENTS_FILE, RunState, read_events};
use std::path::Path;

/// Git for one repository: the program and the folder it runs in.
pub(crate) struct Repo<'a> {
    pub git: &'a Runner,
    pub dir: &'a Path,
}

impl Repo<'_> {
    pub fn run(&self, args: &[&str]) -> Outcome<Output> {
        self.git.cmd(self.dir, args).run()
    }

    /// Standard output, trimmed; a non-zero exit is a fault.
    pub fn must(&self, args: &[&str]) -> Outcome<String> {
        Ok(self.git.cmd(self.dir, args).must()?.trim().to_string())
    }

    /// The commit a name points at, or `None` when there is no such commit.
    pub fn rev(&self, name: &str) -> Outcome<Option<String>> {
        let spec = format!("{name}^{{commit}}");
        let out = self.run(&["rev-parse", "--verify", "--quiet", &spec])?;
        Ok(out.success().then(|| out.stdout.trim().to_string()))
    }
}

/// Reads the run at `run_log` (its `events.jsonl`, or the run's folder) and works out how
/// `mode` would deliver it. Changes nothing a person would notice: git may write unreferenced
/// objects while it tries the merge, and a pull request fetches the target branch from its
/// remote (so what it compares is fresh); that is all.
///
/// A run that did not end accepted is refused unless `settings.allow_unaccepted`; a run that
/// already has a `delivery.json` is refused unless `settings.allow_repeat`.
///
/// The branch the work goes into is, in this order: the one the mode names (`--into`), and the
/// one the run wrote down when it started (its `PlaceRecorded` target). **Nothing lands on a
/// branch that was neither written down nor named**: a merge or pull request of a run that wrote
/// no place down (a log from before runs did, or a place lost in a restart) or wrote one with no
/// target in it (it started on a detached `HEAD`) is refused until `--into` names a branch. A
/// patch lands on no branch, so it is still made; for a run with no place, the target a patch
/// reports is the old rule's guess (the mission's base when it names a branch, the remote's
/// default branch, the repository's current branch) and for a place with no target it has none.
///
/// "The target branch has moved since the run started" (said for a merge) is a claim about the
/// branch the run wrote down. When the run wrote that branch's commit down, the target is
/// compared with that commit; when it wrote down nothing, with the run's base commit. When
/// `--into` names another branch than the one the run wrote down, nothing was written down for
/// that branch and no claim is made. A pull request compares with the remote's copy of the
/// branch, and a run writes down only the copy here, so for a run that wrote **any** place down
/// (one that names no target included: `--into` then names the branch, and nothing was written
/// down for the remote's copy of it either) whether the target moved **cannot be told**
/// ([`Moved::CannotTell`]) and the plan says so in one line (see `CORE-REQUESTS.md`). For a run
/// that wrote no place down at all a pull request is refused without `--into`, like a merge.
pub fn plan(run_log: &Path, mode: Mode, settings: &Settings) -> Outcome<Delivery> {
    let events_path = if run_log.is_dir() { run_log.join(EVENTS_FILE) } else { run_log.to_path_buf() };
    let run_dir = match events_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => Path::new(".").to_path_buf(),
    };
    let events = read_events(&events_path)?;
    let state = RunState::fold(&events);
    let spec: &MissionSpec = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::RunStarted { spec, .. } => Some(spec),
            _ => None,
        })
        .ok_or_else(|| Fault::invalid(format!("{} has no RunStarted event", events_path.display())))?;
    let run = state.run.clone().ok_or_else(|| Fault::invalid("the run log is empty"))?;

    let mut warnings = Vec::new();
    match &state.outcome {
        Some(RunOutcome::Accepted) => {}
        other => {
            let why = describe_outcome(other);
            if !settings.allow_unaccepted {
                return Err(Fault::invalid(format!("run {run} was not accepted ({why}); refusing to deliver it")));
            }
            warnings.push(format!("the run was not accepted ({why}); delivering it anyway"));
        }
    }
    // An accepted run with open findings says how many, and where its follow-up mission is. The delivery goes ahead as for any
    // accepted run. With no open finding nothing is said and the plan is what it was.
    let open_findings = crate::open::open_findings(&state, &run_dir);
    if let Some(open) = &open_findings {
        warnings.extend(open.lines());
    }
    if run_dir.join(DELIVERY_FILE).exists() && !settings.allow_repeat {
        return Err(Fault::invalid(format!(
            "run {run} was already delivered ({}); deliver again only on purpose",
            run_dir.join(DELIVERY_FILE).display()
        )));
    }

    let repo_path = state
        .repo
        .clone()
        .or_else(|| spec.repo.clone())
        .ok_or_else(|| Fault::invalid(format!("run {run} had no repository, so there is no branch to deliver")))?;
    let workspace = state
        .workspace
        .clone()
        .ok_or_else(|| Fault::invalid(format!("run {run} never prepared a workspace, so there is nothing to deliver")))?;
    if workspace.branch.is_empty() || workspace.base_commit.is_empty() {
        return Err(Fault::invalid(format!("run {run} worked in a folder with no branch, so there is nothing to deliver")));
    }

    let git = runner(settings);
    let repo = Repo { git: &git, dir: &repo_path };
    if !repo_path.is_dir() || !repo.run(&["rev-parse", "--git-dir"])?.success() {
        return Err(Fault::invalid(format!("{} is not a git repository", repo_path.display())));
    }
    let branch_tip = repo
        .rev(&format!("refs/heads/{}", workspace.branch))?
        .ok_or_else(|| Fault::invalid(format!("branch {} is gone from {}", workspace.branch, repo_path.display())))?;
    if repo.rev(&workspace.base_commit)?.is_none() {
        return Err(Fault::invalid(format!("the run's base commit {} is not in the repository", workspace.base_commit)));
    }
    if !repo.run(&["merge-base", "--is-ancestor", &workspace.base_commit, &branch_tip])?.success() {
        return Err(Fault::invalid(format!(
            "branch {} no longer descends from the run's base commit {}",
            workspace.branch, workspace.base_commit
        )));
    }

    let commits = list_commits(&repo, &workspace.base_commit, &branch_tip)?;
    if commits.is_empty() {
        return Err(Fault::invalid(format!("branch {} holds nothing beyond the run's base commit", workspace.branch)));
    }
    let totals = totals(&repo, &workspace.base_commit, &branch_tip)?;
    let files = files(&repo, &workspace.base_commit, &branch_tip)?;
    for event in &events {
        if let EventKind::ChangeRecorded { commit, .. } = &event.kind {
            let held = commits.iter().any(|c| c.id.starts_with(commit.as_str()) || commit.starts_with(c.id.as_str()));
            if !held {
                warnings.push(format!(
                    "the log recorded commit {commit} but branch {} does not hold it; the branch may have been rewritten",
                    workspace.branch
                ));
            }
        }
    }

    let remote = match &mode {
        Mode::PullRequest { remote, .. } => Some(pick_remote(&repo, remote.as_deref())?),
        _ => default_remote(&repo)?,
    };
    let recorded = state
        .place
        .as_ref()
        .and_then(|p| p.target.as_deref().map(|name| Recorded { branch: name, commit: p.target_commit.as_deref() }));
    let named = match &mode {
        Mode::Merge { target, .. } | Mode::PullRequest { target, .. } => target.as_deref(),
        Mode::Patch { .. } => None,
    };
    // A run with no place at all, or a place with no target in it, cannot say where the work was
    // meant to land, and a guess (the branch checked out now, say) may be another one than the
    // run meant. Nothing lands on a branch that was neither written down nor named.
    let place_without_target = state.place.as_ref().is_some_and(|p| p.target.is_none());
    if named.is_none() && !matches!(mode, Mode::Patch { .. }) {
        if state.place.is_none() {
            return Err(Fault::invalid(format!(
                "run {run} did not write down which branch its work was meant to land in (its log is from before runs did, or its place was lost), so it will not guess one; say where with --into <branch>"
            )));
        }
        if place_without_target {
            return Err(Fault::invalid(format!(
                "run {run} did not write down which branch its work was meant to land in (its place was recovered after a restart, or the repository was on a detached HEAD when it started), so it will not guess one; say where with --into <branch>"
            )));
        }
    }
    // A pull request is compared with the remote's own copy of the branch, so that is fetched
    // first. A fetch that fails is a warning: the copy here is then as it was last fetched.
    if let (Mode::PullRequest { .. }, Some(r)) = (&mode, remote.as_deref())
        && let Some(branch) = target_name(&repo, named.or(recorded.map(|x| x.branch)), spec.base.as_deref(), Some(r))?
    {
        // The fetch writes `refs/remotes/...` and `FETCH_HEAD` in this repository, as `nk-git`'s `prepare` and a delivery's merge do
        // in theirs: it holds the repository's file lock. A lock that cannot be had in time is a warning
        // like a fetch that fails: the plan goes on with the copy here, which is then as it was last fetched.
        match nk_git::lock_repository(&repo_path, settings.lock_wait) {
            Ok(_repo_lock) => match repo.run(&["fetch", "--quiet", r, &branch]) {
                Ok(out) if out.success() => {}
                Ok(out) => warnings.push(format!("could not fetch {branch} from {r}, so its copy here may be out of date: {}", out.stderr.trim())),
                Err(fault) => warnings.push(format!("could not fetch {branch} from {r}, so its copy here may be out of date: {fault}")),
            },
            Err(fault) => warnings.push(format!("did not fetch {branch} from {r}, so its copy here may be out of date: {fault}")),
        }
    }
    let target = if place_without_target && named.is_none() {
        None
    } else {
        resolve_target_from(
            &repo,
            &mode,
            remote.as_deref(),
            spec.base.as_deref(),
            recorded,
            &workspace.base_commit,
            &branch_tip,
        )?
    };
    // A pull request of a run that wrote any place down cannot say whether the remote's copy of
    // the branch moved: the run wrote down only the copy here, and for a place with no target
    // (named now with `--into`) not even that. Cannot tell, like any other pull request of such a run.
    let is_pr = matches!(mode, Mode::PullRequest { .. });
    let target = target.map(|mut t| {
        if is_pr && state.place.is_some() {
            t.moved = Moved::CannotTell;
        }
        t
    });
    if let (Mode::PullRequest { .. }, Some(t)) = (&mode, &target) {
        match &t.merge {
            MergeCheck::Conflicts { files } => warnings.push(format!(
                "the work conflicts with {} in {}; the pull request will need its conflicts resolved",
                t.reference,
                files.join(", ")
            )),
            MergeCheck::Unknown { reason } => warnings.push(format!("could not tell whether the work merges: {reason}")),
            _ => {}
        }
    }
    if matches!(&mode, Mode::Merge { .. } | Mode::PullRequest { .. }) && target.as_ref().is_some_and(|t| t.moved.is_yes()) {
        warnings.push("the target branch has moved since the run started".to_string());
    }
    if let (Mode::PullRequest { .. }, Some(t), Some(r)) = (&mode, &target, remote.as_deref())
        && t.moved == Moved::CannotTell
    {
        warnings.push(format!(
            "whether {} on {r} moved since the run started cannot be told: the run did not write down the remote's commit",
            t.branch
        ));
    }

    Ok(Delivery {
        message: build_message(spec, &state, &run),
        title: state.title.clone().unwrap_or_default(),
        outcome: state.outcome.clone(),
        run,
        run_dir,
        repo: repo_path,
        branch: workspace.branch,
        branch_tip,
        base_commit: workspace.base_commit,
        commits,
        totals,
        files,
        target,
        remote,
        warnings,
        open_findings,
        mode,
        settings: settings.clone(),
    })
}

/// The runner for `git`, with the caller's extra environment.
pub(crate) fn runner(settings: &Settings) -> Runner {
    Runner { program: settings.git.clone(), env: settings.env.clone(), timeout: settings.timeout }
}

/// A short statement of how the run ended, for refusals and warnings.
fn describe_outcome(outcome: &Option<RunOutcome>) -> String {
    match outcome {
        None => "it never finished: it is still running or its process died".to_string(),
        Some(RunOutcome::Cancelled) => "it was cancelled".to_string(),
        Some(RunOutcome::Accepted) => "accepted".to_string(),
        Some(RunOutcome::Failed { phase, why }) => {
            let at = phase.as_ref().map(|p| format!(" in phase {p}")).unwrap_or_default();
            format!("it failed{at}: {}", fail_text(why))
        }
    }
}

impl Delivery {
    /// How the run ended, in words, when it did not end accepted (as the warning of an insisted
    /// delivery says it: `it was cancelled`, `it failed in phase build: check tests failed`).
    /// `None` for an accepted run.
    pub fn not_accepted(&self) -> Option<String> {
        match &self.outcome {
            Some(RunOutcome::Accepted) => None,
            other => Some(describe_outcome(other)),
        }
    }
}

fn fail_text(why: &FailReason) -> String {
    match why {
        FailReason::CheckFailed { check } => format!("check {check} failed"),
        FailReason::ReviewBlocked { blockers } => format!("review left {} blocker(s)", blockers.len()),
        FailReason::ReviewUnreadable => "the review was unreadable".to_string(),
        FailReason::WorkerFailed { detail } => format!("the worker failed: {detail}"),
        FailReason::TimedOut => "timed out".to_string(),
        FailReason::Cancelled => "cancelled".to_string(),
        FailReason::Rejected { by } => format!("{by} said no"),
        FailReason::DependencyFailed { phase } => format!("phase {phase} did not pass"),
        FailReason::Unchecked => "no acceptance check".to_string(),
        FailReason::Internal { detail } => format!("internal error: {detail}"),
        FailReason::OverBudget { limit_cents, spent_cents } => {
            format!("over budget ({spent_cents} of {limit_cents} cents)")
        }
        FailReason::NoEvidence { checks } => format!("its {} check(s) already passed before any work", checks.len()),
    }
}

// --------------------------------------------------------------------- commits

/// The commits in `base..tip`, oldest first, each with its own stat.
fn list_commits(repo: &Repo, base: &str, tip: &str) -> Outcome<Vec<CommitInfo>> {
    let range = format!("{base}..{tip}");
    let text = repo.must(&["log", "--reverse", "--format=%x01%H%x1f%s", "--numstat", &range])?;
    let mut commits = Vec::new();
    for chunk in text.split('\u{1}').filter(|c| !c.trim().is_empty()) {
        let mut lines = chunk.lines();
        let head = lines.next().unwrap_or("");
        let (id, subject) = head.split_once('\u{1f}').unwrap_or((head, ""));
        commits.push(CommitInfo { id: id.to_string(), subject: subject.to_string(), stat: parse_numstat(lines) });
    }
    Ok(commits)
}

/// The whole change from `base` to `tip`.
fn totals(repo: &Repo, base: &str, tip: &str) -> Outcome<Stat> {
    let text = repo.must(&["diff", "--numstat", base, tip])?;
    Ok(parse_numstat(text.lines()))
}

/// The whole change from `base` to `tip`, one entry for each file. Renames are not looked for, so
/// a renamed file is the old path removed and the new path added. `-z` gives the paths as they
/// are (no quoting of a space, a tab or a letter outside ASCII).
fn files(repo: &Repo, base: &str, tip: &str) -> Outcome<Vec<FileStat>> {
    let text = repo.must(&["diff", "--numstat", "--no-renames", "-z", base, tip])?;
    Ok(parse_files(&text))
}

/// Reads the output of `git diff --numstat -z`: `added<TAB>removed<TAB>path` ended by a NUL.
/// A file with `-` for its counts is not text.
fn parse_files(text: &str) -> Vec<FileStat> {
    text.split('\0')
        .filter_map(|record| {
            let mut parts = record.splitn(3, '\t');
            let (added, removed, path) = (parts.next()?, parts.next()?, parts.next()?);

            Some(FileStat {
                path: path.to_string(),
                insertions: added.parse::<u32>().unwrap_or(0),
                deletions: removed.parse::<u32>().unwrap_or(0),
                not_text: added == "-" && removed == "-",
            })
        })
        .collect()
}

/// Adds up `git --numstat` lines (`added<TAB>removed<TAB>path`, `-` for binary files).
fn parse_numstat<'a>(lines: impl Iterator<Item = &'a str>) -> Stat {
    let mut stat = Stat::default();
    for line in lines {
        let mut parts = line.splitn(3, '\t');
        let (Some(added), Some(removed), Some(_path)) = (parts.next(), parts.next(), parts.next()) else { continue };
        stat.files += 1;
        stat.insertions += added.parse::<u32>().unwrap_or(0);
        stat.deletions += removed.parse::<u32>().unwrap_or(0);
    }
    stat
}

// ---------------------------------------------------------------------- target

/// The target a run wrote down when it started: the branch its work is meant to land in,
/// and that branch's commit here at that moment when it was known.
#[derive(Clone, Copy)]
pub(crate) struct Recorded<'a> {
    pub branch: &'a str,
    pub commit: Option<&'a str>,
}

/// Works out the branch the work is going into, and how it stands, with no target written
/// down by the run. `None` only for a patch when no branch can be found; a merge or pull
/// request without one is an error.
pub(crate) fn resolve_target(
    repo: &Repo,
    mode: &Mode,
    remote: Option<&str>,
    spec_base: Option<&str>,
    base_commit: &str,
    branch_tip: &str,
) -> Outcome<Option<Target>> {
    resolve_target_from(repo, mode, remote, spec_base, None, base_commit, branch_tip)
}

/// Like [`resolve_target`], for a run that wrote its target down. The branch is the one the
/// mode names, else the recorded one, else the rule [`target_name`] has (which `plan` uses for a
/// patch of a run with no place, and never for a merge or a pull request).
///
/// `moved` says whether the target is no longer where the run started:
///
/// - a pull request, for a run that wrote a place down: [`Moved::CannotTell`]. The target is the
///   remote's copy of the branch, the run wrote down only the copy here, and the two can differ
///   without anything having moved, so there is nothing to compare with (`plan` says it the same
///   way for a place with no target, which this function is not given);
/// - the mode names another branch than the one the run wrote down (`--into`): [`Moved::No`].
///   Nothing was written down for that branch, so nothing can be said to have moved;
/// - the branch is the one the run wrote down, with its commit, and the delivery is a merge or a
///   patch: the branch here is compared with that commit;
/// - the branch is the one the run wrote down, without a commit, or the run wrote nothing
///   down: the tip is compared with the run's base commit.
pub(crate) fn resolve_target_from(
    repo: &Repo,
    mode: &Mode,
    remote: Option<&str>,
    spec_base: Option<&str>,
    recorded: Option<Recorded>,
    base_commit: &str,
    branch_tip: &str,
) -> Outcome<Option<Target>> {
    let (explicit, is_pr) = match mode {
        Mode::Patch { .. } => (None, false),
        Mode::Merge { target, .. } => (target.as_deref(), false),
        Mode::PullRequest { target, .. } => (target.as_deref(), true),
    };
    let asked = explicit.or(recorded.map(|r| r.branch));
    let Some(branch) = target_name(repo, asked, spec_base, remote)? else {
        return match mode {
            Mode::Patch { .. } => Ok(None),
            _ => Err(Fault::invalid("could not tell which branch the work goes into; name one")),
        };
    };
    let local = format!("refs/heads/{branch}");
    let remote_ref = remote.map(|r| format!("refs/remotes/{r}/{branch}"));
    let reference = if is_pr {
        match &remote_ref {
            Some(r) if repo.rev(r)?.is_some() => r.clone(),
            _ if repo.rev(&local)?.is_some() => local,
            _ => return Err(Fault::invalid(format!("branch {branch} is on neither the remote nor this repository"))),
        }
    } else if repo.rev(&local)?.is_some() {
        local
    } else if matches!(mode, Mode::Patch { .. }) {
        return Ok(None);
    } else {
        return Err(Fault::invalid(format!("branch {branch} does not exist in this repository")));
    };
    let tip = repo.must(&["rev-parse", &format!("{reference}^{{commit}}")])?;
    let since = repo.run(&["rev-list", "--count", &format!("{base_commit}..{tip}")])?;
    let commits_since_base = since.stdout.trim().parse::<u32>().unwrap_or(0);
    let merge = merge_check(repo, &reference, &tip, branch_tip)?;
    let checkout = if matches!(mode, Mode::Merge { .. }) { checkout_of(repo, &branch)? } else { Checkout::NotCheckedOut };
    let moved_if = |then: &str| if tip != then { Moved::Yes } else { Moved::No };
    let moved = match recorded {
        Some(_) if is_pr => Moved::CannotTell,
        Some(r) if r.branch != branch => Moved::No,
        Some(Recorded { commit: Some(written_down), .. }) => moved_if(written_down),
        _ => moved_if(base_commit),
    };
    Ok(Some(Target { moved, branch, reference, tip, commits_since_base, merge, checkout }))
}

/// The branch to deliver into: the caller's (or the run's recorded) choice, the mission's
/// base when it names a branch, the remote's default branch, or the repository's current
/// branch. The last three are the rule for a patch of a run that wrote nothing down.
pub(crate) fn target_name(repo: &Repo, explicit: Option<&str>, spec_base: Option<&str>, remote: Option<&str>) -> Outcome<Option<String>> {
    if let Some(name) = explicit {
        if name.is_empty() || name.starts_with('-') {
            return Err(Fault::invalid(format!("{name:?} is not a branch name")));
        }
        return Ok(Some(name.to_string()));
    }
    if let Some(base) = spec_base {
        if repo.rev(&format!("refs/heads/{base}"))?.is_some() {
            return Ok(Some(base.to_string()));
        }
        if let Some(r) = remote
            && repo.rev(&format!("refs/remotes/{r}/{base}"))?.is_some()
        {
            return Ok(Some(base.to_string()));
        }
        // `corp/upstream/feature` names the remote `corp/upstream`'s copy of `feature`. A remote's
        // name may hold a slash, so the matching remote's whole name is cut off, the longest first.
        let mut names = remotes(repo)?;
        names.sort_by_key(|n| std::cmp::Reverse(n.len()));
        for r in names {
            if let Some(rest) = base.strip_prefix(r.as_str()).and_then(|after| after.strip_prefix('/'))
                && !rest.is_empty()
                && repo.rev(&format!("refs/remotes/{r}/{rest}"))?.is_some()
            {
                return Ok(Some(rest.to_string()));
            }
        }
    }
    if let Some(r) = remote {
        let head = repo.run(&["symbolic-ref", "--quiet", "--short", &format!("refs/remotes/{r}/HEAD")])?;
        if head.success()
            && let Some(name) = head.stdout.trim().strip_prefix(&format!("{r}/"))
        {
            return Ok(Some(name.to_string()));
        }
    }
    let current = repo.run(&["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    Ok(current.success().then(|| current.stdout.trim().to_string()).filter(|n| !n.is_empty()))
}

/// The names of the repository's remotes.
fn remotes(repo: &Repo) -> Outcome<Vec<String>> {
    let text = repo.must(&["remote"])?;
    Ok(text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
}

/// `origin` when there is one, else the only remote, else none.
fn default_remote(repo: &Repo) -> Outcome<Option<String>> {
    let names = remotes(repo)?;
    Ok(if names.iter().any(|n| n == "origin") {
        Some("origin".to_string())
    } else if names.len() == 1 {
        names.into_iter().next()
    } else {
        None
    })
}

/// The remote a pull request goes through: the one asked for, else the default.
fn pick_remote(repo: &Repo, asked: Option<&str>) -> Outcome<String> {
    match asked {
        Some(name) if remotes(repo)?.iter().any(|n| n == name) => Ok(name.to_string()),
        Some(name) => Err(Fault::invalid(format!("this repository has no remote named {name}"))),
        None => default_remote(repo)?.ok_or_else(|| Fault::invalid("this repository has no remote to push a pull request branch to")),
    }
}

/// Tries the merge of `branch_tip` into `reference` without touching anything but the
/// object store.
fn merge_check(repo: &Repo, reference: &str, target_tip: &str, branch_tip: &str) -> Outcome<MergeCheck> {
    let out = repo.run(&["merge-tree", "--write-tree", "--name-only", "--no-messages", reference, branch_tip])?;
    Ok(match out.code {
        Some(0) => {
            let tree = out.stdout.lines().next().unwrap_or("").trim().to_string();
            let target_tree = repo.must(&["rev-parse", &format!("{target_tip}^{{tree}}")])?;
            if tree == target_tree { MergeCheck::AlreadyIn } else { MergeCheck::Clean { tree } }
        }
        Some(1) => {
            let mut files: Vec<String> =
                out.stdout.lines().skip(1).map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
            files.dedup();
            MergeCheck::Conflicts { files }
        }
        _ => MergeCheck::Unknown { reason: out.stderr.trim().to_string() },
    })
}

/// Where `branch` is checked out, and whether that folder has uncommitted work.
///
/// Untracked files do not count as uncommitted work: a merge that would overwrite one is
/// refused by git itself before anything changes.
fn checkout_of(repo: &Repo, branch: &str) -> Outcome<Checkout> {
    let text = repo.must(&["worktree", "list", "--porcelain"])?;
    let wanted = format!("branch refs/heads/{branch}");
    let mut path: Option<&str> = None;
    let mut found: Option<&str> = None;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p);
        } else if line == wanted {
            found = path;
        }
    }
    let Some(folder) = found.map(Path::new).filter(|p| p.is_dir()) else { return Ok(Checkout::NotCheckedOut) };
    let there = Repo { git: repo.git, dir: folder };
    let status = there.must(&["status", "--porcelain=v1", "--untracked-files=no"])?;
    if !status.is_empty() {
        return Ok(Checkout::Dirty { path: folder.to_path_buf(), why: "it has uncommitted changes".to_string() });
    }
    for state in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply"] {
        let named = there.must(&["rev-parse", "--git-path", state])?;
        if folder.join(&named).exists() {
            return Ok(Checkout::Dirty { path: folder.to_path_buf(), why: format!("a {state} is in progress there") });
        }
    }
    Ok(Checkout::Clean { path: folder.to_path_buf() })
}

/// Why a merge into `target` must not go ahead, if it must not.
pub(crate) fn merge_refusal(target: &Target) -> Option<String> {
    if let Checkout::Dirty { path, why } = &target.checkout {
        return Some(format!("branch {} is checked out in {} and {why}", target.branch, path.display()));
    }
    match &target.merge {
        MergeCheck::Clean { .. } => None,
        MergeCheck::Conflicts { files } => Some(format!("merging into {} would conflict in: {}", target.branch, files.join(", "))),
        MergeCheck::AlreadyIn => Some(format!("{} already has this work; merging would change nothing", target.branch)),
        MergeCheck::Unknown { reason } => Some(format!("could not tell whether the work merges into {}: {reason}", target.branch)),
    }
}

/// The readable name a pull request branch is pushed under: `nk/<title words>-<short run>`.
pub(crate) fn pr_branch_name(title: &str, run: &nk_core::RunId) -> String {
    let words = slug(title, 40);
    let short = short_run(run);
    if words.is_empty() { format!("nk/{short}") } else { format!("nk/{words}-{short}") }
}
