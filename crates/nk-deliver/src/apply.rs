//! Doing a delivery.

use crate::cmd::Runner;
use crate::plan::{Repo, merge_refusal, pr_branch_name, resolve_target, runner};
use crate::{DELIVERY_FILE, Delivered, Delivery, MergeCheck, MergeStyle, Mode, Target};
use nk_core::{Fault, FaultKind, Outcome, now_ms};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

/// The author used for a merge commit when git has no identity to use.
const FALLBACK_NAME: &str = "Nanika Engine";
const FALLBACK_EMAIL: &str = "engine@nanika.local";

impl Delivery {
    /// Does the delivery, and writes `delivery.json` in the run's folder.
    ///
    /// Looks at the repository again first, because time has passed since `plan`: it
    /// refuses on whatever is true now. A refusal changes nothing. If the delivery
    /// succeeds but the record cannot be written, the error says what was delivered.
    pub fn apply(&self) -> Outcome<Delivered> {
        if !self.settings.allow_repeat && self.run_dir.join(DELIVERY_FILE).exists() {
            return Err(Fault::invalid(format!("run {} was already delivered; deliver again only on purpose", self.run)));
        }
        let delivered = match &self.mode {
            Mode::Patch { out } => self.apply_patch(out)?,
            Mode::Merge { style, .. } => self.apply_merge(*style)?,
            Mode::PullRequest { .. } => self.apply_pull_request()?,
        };
        self.record(&delivered)?;
        Ok(delivered)
    }

    fn base_record(&self, mode: &str) -> Delivered {
        Delivered {
            run: self.run.clone(),
            mode: mode.to_string(),
            at_ms: now_ms(),
            branch: self.branch.clone(),
            target: None,
            commit: None,
            pull_request: None,
            pushed_as: None,
            remote: None,
            patch: None,
        }
    }

    fn apply_patch(&self, out: &Path) -> Outcome<Delivered> {
        let git = runner(&self.settings);
        let range = format!("{}..{}", self.base_commit, self.branch_tip);
        let patch = git.cmd(&self.repo, &["format-patch", "--stdout", "--binary", &range]).must()?;
        if patch.trim().is_empty() {
            return Err(Fault::invalid("the run's branch produced an empty patch"));
        }
        // A file that is already there with exactly these contents is this patch, written by a try that was
        // cut off before it said so: it counts as written, and is not touched. Any other file is never overwritten.
        let wanted = self.patch_file(out);
        if fs::symlink_metadata(&wanted).is_ok_and(|meta| meta.is_file()) && fs::read(&wanted).is_ok_and(|have| have == patch.as_bytes()) {
            let mut record = self.base_record("patch");
            record.patch = Some(wanted);
            record.target = self.target.as_ref().map(|t| t.branch.clone());
            return Ok(record);
        }
        let file = self.patch_path(out)?;
        let mut handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
            .map_err(|e| Fault::io(format!("cannot create {}: {e}", file.display())))?;
        if let Err(e) = handle.write_all(patch.as_bytes()).and_then(|()| handle.sync_all()) {
            drop(handle);
            // Only the file this call just made, by its literal path.
            let _ = fs::remove_file(&file);
            return Err(Fault::io(format!("cannot write {}: {e}", file.display())));
        }
        let mut record = self.base_record("patch");
        record.patch = Some(file);
        record.target = self.target.as_ref().map(|t| t.branch.clone());
        Ok(record)
    }

    /// The target as it is now, looked up again by name.
    fn fresh_target(&self, mode: &Mode) -> Outcome<Target> {
        let git = runner(&self.settings);
        let repo = Repo { git: &git, dir: &self.repo };
        resolve_target(&repo, mode, self.remote.as_deref(), None, &self.base_commit, &self.branch_tip)?
            .ok_or_else(|| Fault::internal("the target branch vanished"))
    }

    /// The repository's file lock, so that two deliveries (or a delivery and another `nk` preparing a
    /// workspace) of one repository happen one after the other, in whatever processes they run.
    fn lock_repository(&self) -> Outcome<nk_git::RepoLock> {
        nk_git::lock_repository(&self.repo, self.settings.lock_wait)
    }

    fn apply_merge(&self, style: MergeStyle) -> Outcome<Delivered> {
        // Held to the end: what is looked at again below must still be true when the branch is moved,
        // and the second of two deliveries into one branch sees the branch as the first left it.
        let _repo_lock = self.lock_repository()?;
        let planned = self.target.as_ref().ok_or_else(|| Fault::internal("a merge was planned without a target"))?;
        let target = self.fresh_target(&Mode::Merge { style, target: Some(planned.branch.clone()) })?;
        if let Some(why) = merge_refusal(&target) {
            return Err(Fault::invalid(why));
        }
        let MergeCheck::Clean { tree } = &target.merge else {
            return Err(Fault::internal("a merge with no conflicts has no tree"));
        };
        let git = runner(&self.settings);
        let repo = Repo { git: &git, dir: &self.repo };

        let mut args = vec!["commit-tree", tree.as_str(), "-p", target.tip.as_str()];
        if style == MergeStyle::MergeCommit {
            args.extend(["-p", self.branch_tip.as_str()]);
        }
        args.extend(["-F", "-"]);
        let mut call = git.cmd(&self.repo, &args).stdin(&self.message.commit_message());
        if !has_identity(&repo)? {
            for (key, value) in [
                ("GIT_AUTHOR_NAME", FALLBACK_NAME),
                ("GIT_AUTHOR_EMAIL", FALLBACK_EMAIL),
                ("GIT_COMMITTER_NAME", FALLBACK_NAME),
                ("GIT_COMMITTER_EMAIL", FALLBACK_EMAIL),
            ] {
                call = call.env(key, value);
            }
        }
        let commit = call.must()?.trim().to_string();

        match &target.checkout {
            crate::Checkout::Clean { path } => {
                // Moves the branch, the index and the files together, or changes nothing.
                git.cmd(path, &["merge", "--ff-only", &commit]).must()?;
            }
            _ => {
                let reason = format!("nk-deliver {}", self.run);
                let heads = format!("refs/heads/{}", target.branch);
                // Fails, changing nothing, if the branch moved since we looked.
                git.cmd(&self.repo, &["update-ref", "-m", &reason, &heads, &commit, &target.tip]).must()?;
            }
        }
        let now = repo.rev(&format!("refs/heads/{}", target.branch))?;
        if now.as_deref() != Some(commit.as_str()) {
            return Err(Fault::internal(format!("{} does not point at the new commit {commit} after the merge", target.branch)));
        }
        let mut record = self.base_record(if style == MergeStyle::Squash { "squash" } else { "merge_commit" });
        record.target = Some(target.branch);
        record.commit = Some(commit);
        Ok(record)
    }

    fn apply_pull_request(&self) -> Outcome<Delivered> {
        let planned = self.target.as_ref().ok_or_else(|| Fault::internal("a pull request was planned without a target"))?;
        let remote = self.remote.clone().ok_or_else(|| Fault::internal("a pull request was planned without a remote"))?;
        let mode = Mode::PullRequest { target: Some(planned.branch.clone()), remote: Some(remote.clone()) };
        let target = self.fresh_target(&mode)?;
        if target.merge == MergeCheck::AlreadyIn {
            return Err(Fault::invalid(format!("{} already has this work; a pull request would be empty", target.branch)));
        }
        let name = pr_branch_name(&self.message.subject, &self.run);
        if name == target.branch {
            return Err(Fault::invalid(format!("refusing to push to the base branch {}", target.branch)));
        }
        let git = runner(&self.settings);
        let gh = gh_runner(&self.settings);

        // Find out gh is usable before anything leaves this machine.
        gh.cmd(&self.repo, &["--version"])
            .must()
            .map_err(|e| Fault::new(e.kind, format!("the gh program is not usable, so nothing was pushed: {}", e.message)))?;

        let refspec = format!("refs/heads/{}:refs/heads/{name}", self.branch);
        // No file lock around the push: it talks to the network and can take as long as
        // `Settings::timeout`, longer than another `nk` waits for the lock, and what it writes into this repository is a remote-tracking
        // ref that git locks by itself.
        git.cmd(&self.repo, &["push", &remote, &refspec])
            .must()
            .map_err(|e| Fault::new(e.kind, format!("pushing {name} to {remote} failed, so no pull request was opened: {}", e.message)))?;

        let (base, head, title) = (format!("--base={}", target.branch), format!("--head={name}"), format!("--title={}", self.message.subject));
        let out = gh
            .cmd(&self.repo, &["pr", "create", &base, &head, &title, "--body-file", "-"])
            .stdin(&self.message.body)
            .must()
            .map_err(|e| {
                Fault::new(e.kind, format!("the branch was pushed to {remote} as {name}, but opening the pull request failed: {}", e.message))
            })?;
        let address = out.lines().rev().map(str::trim).find(|l| l.starts_with("http")).map(str::to_string).ok_or_else(|| {
            Fault::io(format!("the branch was pushed to {remote} as {name}, but gh printed no pull request address: {}", out.trim()))
        })?;
        let mut record = self.base_record("pull_request");
        record.target = Some(target.branch);
        record.pull_request = Some(address);
        record.pushed_as = Some(name);
        record.remote = Some(remote);
        Ok(record)
    }

    /// Writes `delivery.json`. An earlier one (only possible when repeating on purpose) is
    /// kept as `delivery.<ms>.json`.
    fn record(&self, delivered: &Delivered) -> Outcome<()> {
        let describe = || {
            delivered
                .commit
                .clone()
                .or_else(|| delivered.pull_request.clone())
                .or_else(|| delivered.patch.as_ref().map(|p| p.display().to_string()))
                .unwrap_or_default()
        };
        let fail = |e: String| {
            Fault::new(
                FaultKind::Io,
                format!("the delivery was done ({}) but {DELIVERY_FILE} could not be written: {e}", describe()),
            )
        };
        let text = serde_json::to_string_pretty(delivered).map_err(|e| fail(e.to_string()))?;
        let last = self.run_dir.join(DELIVERY_FILE);
        let scratch = self.run_dir.join(format!("{DELIVERY_FILE}.{}.tmp", delivered.at_ms));
        fs::write(&scratch, format!("{text}\n")).map_err(|e| fail(e.to_string()))?;
        if last.exists() {
            let kept = self.run_dir.join(format!("delivery.{}.json", delivered.at_ms));
            if let Err(e) = fs::rename(&last, &kept) {
                let _ = fs::remove_file(&scratch);
                return Err(fail(format!("cannot keep the earlier record: {e}")));
            }
        }
        // A hard link fails when the name is taken, so two deliveries cannot both write it.
        let linked = fs::hard_link(&scratch, &last);
        let _ = fs::remove_file(&scratch);
        linked.map_err(|e| fail(e.to_string()))
    }
}

/// The `gh` program with prompts and update notices off.
fn gh_runner(settings: &crate::Settings) -> Runner {
    let mut env = settings.env.clone();
    env.push(("GH_PROMPT_DISABLED".to_string(), "1".to_string()));
    env.push(("GH_NO_UPDATE_NOTIFIER".to_string(), "1".to_string()));
    Runner { program: settings.gh.clone(), env, timeout: settings.timeout }
}

/// Whether git has a name and email to put on a commit.
fn has_identity(repo: &Repo) -> Outcome<bool> {
    Ok(repo.run(&["var", "GIT_AUTHOR_IDENT"])?.success() && repo.run(&["var", "GIT_COMMITTER_IDENT"])?.success())
}
