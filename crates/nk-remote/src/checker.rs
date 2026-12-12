//! `RemoteChecker`: a `Checker` that sends the checks of listed repositories to the machine and runs everything else here.
//!
//! It holds a `ProcessChecker` for every check that runs on this Mac and for every fall back, so those are exactly what they were:
//! the same environment rule, the same room, the same marks. A check goes to the machine only when its repository is listed, its
//! command is `bash -o pipefail -c <command>` and holds a `send_when` text and no `never_when` text. The Mac is the fallback:
//! anything that is not the command's own verdict makes that check run here with one warning note, and no check tries the machine
//! for five minutes after. A fail on the machine is run here too unless the repository says otherwise, and the result here counts.
//!
//! A check run before the work (`Checker::run_before_work`) that fails on the machine by a plain exit (1 to 123 or 125) is
//! the result and is not run again here (`confirm_fail_here` does not matter); a time-out, a kill and the exit codes 124, 126, 127 and
//! 128 and above are no fault of the machine (nothing is paused) and are confirmed here as a fail after the work is, whatever `confirm_fail_here` says; a light check never goes; and a check whose command names a path of the workspace that is not sent (ignored by git,
//! left out as a secret, a link) does not go: it runs here with a note, as a check that never was to go.

use crate::settings::{RemoteSettings, RepoRule, command_of, real, repo_key};
use crate::state::Count;
use crate::there::{Remote, There, Verdict};

use nk_check::ProcessChecker;
use nk_core::{CancelToken, CheckResult, CheckSpec, Checker, Fault, FaultKind, Level, Outcome, now_ms};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};


/// Which repository each workspace was made for. The engine's workspaces are copies of a repository in another place; a check is
/// given only the copy's path, so whoever makes a workspace says here which repository it is for (`note`), and the checker finds
/// the repository again from the path. A path nobody noted is not looked up anywhere: its check runs here.
#[derive(Clone, Debug, Default)]
pub struct Repos(Arc<Mutex<HashMap<PathBuf, PathBuf>>>);

impl Repos {
    /// Says that `workspace` was made for `repo` (the path the run was started for).
    pub fn note(&self, workspace: &Path, repo: &Path) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(real(workspace), real(repo));
        }
    }

    /// The repository a workspace is for, as a real path. A workspace nobody noted is for no repository: its own `.git` is a file a
    /// worker can write, so it is not believed, and its check runs here.
    fn repo_of(&self, workspace: &Path) -> Option<PathBuf> {
        self.0.lock().ok()?.get(&real(workspace)).cloned()
    }
}

/// A checker that sends what it may to the machine. See the module's words.
#[derive(Clone, Debug)]
pub struct RemoteChecker {
    inner: ProcessChecker,
    remote: Remote,
    repos: Repos,
}

/// What a check that goes to the machine needs to be told.
struct Plan<'a> {
    rule: &'a RepoRule,
    repo: PathBuf,
    command: &'a str,
}

impl RemoteChecker {
    /// A checker that runs what it must here through `inner` and sends the rest to `remote`.
    pub fn new(inner: ProcessChecker, remote: Remote, repos: Repos) -> RemoteChecker {
        RemoteChecker { inner, remote, repos }
    }

    /// The machine side of this checker.
    pub fn remote(&self) -> &Remote {
        &self.remote
    }

    /// The settings it works from.
    pub fn settings(&self) -> &RemoteSettings {
        self.remote.settings()
    }

    /// The registry of which repository each workspace is for.
    pub fn repos(&self) -> &Repos {
        &self.repos
    }

    /// Whether this check goes to the machine: its command is `bash -o pipefail -c`, its workspace is for a listed repository, and
    /// the repository's rule chooses it.
    fn plan<'a>(&'a self, check: &'a CheckSpec, workdir: &Path) -> Option<Plan<'a>> {
        let command = command_of(&check.argv)?;
        // A light check takes no room and runs here at once: it never goes to the machine, whatever its text holds
        //.
        if self.inner.is_light(check) {
            return None;
        }
        let repo = self.repos.repo_of(workdir)?;
        let rule = self.remote.settings().rule_for(&repo)?;
        rule.chooses(command).then_some(Plan { rule, repo, command })
    }

    /// Runs the check here, with these notes before the result's own.
    fn here(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, vars: &[(&str, &str)], started: &dyn Fn(u32, u64, u64) -> Outcome<()>, notes: Vec<(Level, String)>) -> Outcome<CheckResult> {
        let mut result = self.inner.run_with(check, workdir, cancel, vars, started)?;
        let own = std::mem::take(&mut result.notes);
        result.notes = notes.into_iter().chain(own).collect();
        Ok(result)
    }
}

fn cancelled(check: &CheckSpec) -> Fault {
    Fault::new(FaultKind::Cancelled, format!("check `{}` was cancelled", check.name))
}

/// What a result says in words: `exited 1`, `timed out`, `was killed`.
fn how(result: &CheckResult) -> String {
    if result.timed_out {
        "timed out".to_string()
    } else {
        result.exit_code.map_or("was killed".to_string(), |code| format!("exited {code}"))
    }
}

/// For a result from the machine that is not a pass: what it was when it is not a plain fail (a command that exited by itself with a
/// code from 1 to 123 or 125), in words that say what happened; `None` for a plain fail.
pub(crate) fn not_a_plain_fail(result: &CheckResult) -> Option<String> {
    if result.timed_out {
        return Some("timed out".to_string());
    }
    match result.exit_code {
        None => Some("was killed (it gave no exit code)".to_string()),
        Some(124) => Some("exited 124 (the command's own `timeout` ended it)".to_string()),
        Some(126) => Some("exited 126 (the command could not be run)".to_string()),
        Some(127) => Some("exited 127 (a program was not found)".to_string()),
        Some(code) if code >= 128 => Some(format!("exited {code} (ended by a signal)")),
        Some(code) if code < 1 => Some(format!("exited {code}")),
        Some(_) => None,
    }
}

/// The last 400 characters of what a command printed on the machine, with its newlines as ` | `.
fn end_of_output(tail: &str) -> String {
    let text = tail.trim_end();
    let skip = text.chars().count().saturating_sub(400);
    text.chars().skip(skip).collect::<String>().replace("\r\n", " | ").replace('\n', " | ")
}

impl Checker for RemoteChecker {
    fn run(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken) -> Outcome<CheckResult> {
        self.run_with(check, workdir, cancel, &[], &|_, _, _| Ok(()))
    }

    /// A check that runs here is marked exactly as `ProcessChecker` marks it; one that runs on the machine tells `started` about the
    /// call that runs its command.
    fn run_marked(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        self.run_with(check, workdir, cancel, &[], started)
    }

    fn run_with(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, vars: &[(&str, &str)], started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        self.go(check, workdir, cancel, vars, started, false)
    }

    /// A check before the work : the same as [`Checker::run_with`], except that a fail on the machine is
    /// the result and is not run again here, whatever `confirm_fail_here` says.
    fn run_before_work(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, vars: &[(&str, &str)], started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        self.go(check, workdir, cancel, vars, started, true)
    }
}

impl RemoteChecker {
    /// One check, wherever it goes. `before_work` is true for a baseline check.
    fn go(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, vars: &[(&str, &str)], started: &dyn Fn(u32, u64, u64) -> Outcome<()>, before_work: bool) -> Outcome<CheckResult> {
        let Some(plan) = self.plan(check, workdir) else {
            return self.inner.run_with(check, workdir, cancel, vars, started);
        };
        if cancel.is_cancelled() {
            return Err(cancelled(check));
        }
        let (machine, state) = (self.remote.settings().machine.clone(), self.remote.state());
        let key = repo_key(&plan.repo);
        if let Some((until, why)) = state.paused(now_ms()) {
            state.add_count(&key, &plan.repo, Count::RanHereAfterFault);
            let note = (Level::Warn, format!("check {} ran here: the machine {machine} is not tried for another {} s after a fault ({why})", check.name, until.saturating_sub(now_ms()).div_ceil(1000)));
            return self.here(check, workdir, cancel, vars, started, vec![note]);
        }
        // A path the command names that exists here and would not be sent keeps the check here, as a check that
        // never was to go (it takes room when it is heavy). It is not a fault of the machine: nothing is paused or counted.
        match crate::unsent::look_with(plan.command, workdir, self.remote.git(), cancel, &plan.rule.send_also) {
            Ok(None) => {}
            Ok(Some(unsent)) => return self.here(check, workdir, cancel, vars, started, vec![(Level::Warn, unsent.note(&check.name, &machine))]),
            Err(fault) if fault.kind == FaultKind::Cancelled => return Err(cancelled(check)),
            Err(fault) => {
                let note = (Level::Warn, format!("check {} ran here: it could not be looked at which paths it names that are not sent to {machine} ({})", check.name, fault.message));
                return self.here(check, workdir, cancel, vars, started, vec![note]);
            }
        }
        match self.remote.run_there(plan.rule, &plan.repo, check, plan.command, workdir, cancel, started)? {
            There::Cancelled => Err(cancelled(check)),
            There::Fault(why) => {
                state.pause(now_ms() + u64::try_from(self.remote.limits().pause.as_millis()).unwrap_or(u64::MAX / 2), &why);
                state.add_count(&key, &plan.repo, Count::RanHereAfterFault);
                let note = (Level::Warn, format!("check {} did not run on {machine}: {why}; it ran here", check.name));
                self.here(check, workdir, cancel, vars, started, vec![note])
            }
            There::Busy(why) => {
                // The machine is fine, only busy: nothing is paused, and the check runs here.
                state.add_count(&key, &plan.repo, Count::RanHereBusy);
                let note = (Level::Info, format!("check {} ran here: {why}", check.name));
                self.here(check, workdir, cancel, vars, started, vec![note])
            }
            There::Verdict(verdict) => self.after_verdict(&plan, &key, verdict, before_work, check, workdir, cancel, vars, started),
        }
    }
}

impl RemoteChecker {
    /// A pass on the machine counts. A fail is run here too unless the repository says otherwise, and the result here counts.
    #[allow(clippy::too_many_arguments)]
    fn after_verdict(&self, plan: &Plan<'_>, key: &str, verdict: Verdict, before_work: bool, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, vars: &[(&str, &str)], started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        let machine = self.remote.settings().machine.clone();
        let state = self.remote.state();
        let sent = (Level::Info, verdict.sent_note(&machine));
        // What the send left out (secret-named files, links that leave the workspace, hard links), so that a plain fail on the
        // machine can be the machine's (a file the command needs was never there) and not the code's.
        let (left_count, left_words) = (verdict.sent.left_out(), verdict.sent.left_out_words());
        let mut there = verdict.result;
        if there.passed {
            state.add_count(key, &plan.repo, Count::PassedThere);
            there.notes = vec![sent];
            return Ok(there);
        }
        // Before the work only a plain fail counts from the machine: the command exited by itself with a code from 1 to 123 or 125.
        // A time-out (the machine is cold and slower), a kill, 124 (its own `timeout`), 126 and 127 (cannot run, not found) and 128 and
        // above (a signal) say something about the machine, not about the check. They are no
        // reason to leave the machine alone: nothing is paused. The check is confirmed here as a fail after the work is when
        // `confirm_fail_here` is true, whatever that setting says, the result here counts, and it is counted by what happened here.
        let not_plain = if before_work { not_a_plain_fail(&there) } else { None };
        // A plain fail (a command that exited by itself with a code from 1 to 123 or 125) while files were left out of the send is not
        // taken from the machine, before the work or after it, whatever `confirm_fail_here` says: it is run here and the result here counts.
        let left_out = left_count > 0 && not_a_plain_fail(&there).is_none();
        if before_work && not_plain.is_none() && !left_out {
            // A result before the work that is a plain fail: the fail counts as it is, with its place, and is not run again here.
            state.add_count(key, &plan.repo, Count::FailedThereBeforeWork);
            let told = format!("check {} failed on {machine} ({} after {:.1} s)", check.name, how(&there), there.duration_ms as f64 / 1000.0);
            there.notes = vec![sent, (Level::Info, format!("{told} before the work: not run again here"))];
            return Ok(there);
        }
        if not_plain.is_none() && !plan.rule.confirm_fail_here && !left_out {
            state.add_count(key, &plan.repo, Count::FailedThereNotConfirmed);
            there.notes = vec![sent, (Level::Warn, format!("check {} failed on {machine} ({}) and was not run here: `confirm_fail_here` is false, so the failure there counts", check.name, how(&there)))];
            return Ok(there);
        }
        let told = match &not_plain {
            Some(what) => format!("check {} {what} on {machine} before the work", check.name),
            None if left_out => format!(
                "check {} failed on {machine} ({} after {:.1} s{}) while {left_words} were left out of what was sent, so the failure may be the machine's and not the code's",
                check.name,
                how(&there),
                there.duration_ms as f64 / 1000.0,
                if before_work { ", before the work" } else { "" }
            ),
            None => format!("check {} failed on {machine} ({} after {:.1} s)", check.name, how(&there), there.duration_ms as f64 / 1000.0),
        };
        let result = self.here(check, workdir, cancel, vars, started, Vec::new())?;
        let mut notes = vec![sent];
        if result.passed {
            state.add_count(key, &plan.repo, Count::FailedTherePassedHere);
            let joined = if not_plain.is_some() { "and passed here" } else { "but passed here" };
            notes.push((Level::Warn, format!("{told} {joined}: the two do not agree, and the result here counts")));
            // The result here counts, so the log keeps what the machine said, or nobody can learn why it differed.
            notes.push((Level::Warn, format!("on {machine} its output ended: {}", end_of_output(&there.output_tail))));
        } else {
            state.add_count(key, &plan.repo, Count::FailedThereAndHere);
            notes.push((Level::Info, format!("{told} and failed here too: the two agree")));
        }
        let mut result = result;
        let own = std::mem::take(&mut result.notes);
        result.notes = notes.into_iter().chain(own).collect();
        Ok(result)
    }
}
