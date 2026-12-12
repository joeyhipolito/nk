//! Where a run works, told to Nanika.
//!
//! Two things come from the run's own events:
//!
//! - **`nika run place`.** When the run records its place (`PlaceRecorded`), the uploader sends
//!   it to the server once the run exists there: the repository and computer that have ids,
//!   the commit the run started from (from `WorkspaceReady`), the name that commit was taken
//!   from, the branch the work is meant to land in and that branch's commit. Only what is
//!   known is sent. The engine writes the place right before the workspace event, so the
//!   place is held until the workspace's base commit is known and then sent once, whole; a run
//!   that ends with no workspace sends what it has. A `nika` that has no such command is said
//!   so once, and then not called again for the rest of the process.
//! - **The agent's state.** While a run works, the agent's state carries the folder the run
//!   works in, the repository's name and the run's branch (`--folder`, `--repo`, `--branch`).
//!   When the agent goes idle, done or into an error after that, they are cleared with empty
//!   values. A `nika` that does not know those flags gets the plain state command, and no
//!   flags for the rest of the process.
//!
//! Every value here is exact (an id, a name, a folder, a branch, a commit): none of it is words
//! and none of it goes through the cleaner.

use crate::Shared;
use crate::command::Arg;
use crate::upload::{BACKOFF_DOUBLINGS, Step};
use nk_core::{Event, EventKind, Fault, Named, RunId};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// `nika` programs that turned out not to have `run place`. Keyed by program, so one old
/// `nika` is not asked again while a newer one in the same process still is.
static NO_RUN_PLACE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// `nika` programs whose `state` command does not take `--folder`, `--repo` and `--branch`.
static NO_STATE_FLAGS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn listed(list: &Mutex<Vec<PathBuf>>, program: &Path) -> bool {
    list.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|p| p == program)
}

fn add(list: &Mutex<Vec<PathBuf>>, program: &Path) {
    let mut held = list.lock().unwrap_or_else(PoisonError::into_inner);
    if !held.iter().any(|p| p == program) {
        held.push(program.to_path_buf());
    }
}

// ------------------------------------------------------------------ run place

/// What a run's `PlaceRecorded` event said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Placed {
    pub repository: Option<Named>,
    pub machine: Option<Named>,
    pub base_ref: Option<String>,
    pub target: Option<String>,
    pub target_commit: Option<String>,
}

/// `nika run place <run> [--repository <id>] [--machine <id>] [--base-commit <commit>]
/// [--base-ref <name>] [--target <branch>] [--target-commit <commit>]`, with a flag for each
/// thing that is known. `None` when nothing is known that Nanika takes.
pub(crate) fn run_place_args(run: &str, base_commit: Option<&str>, placed: &Placed) -> Option<Vec<Arg>> {
    let mut args = vec![Arg::literal("run"), Arg::literal("place"), Arg::exact(run)];
    let known = [
        ("--repository", placed.repository.as_ref().and_then(|r| r.id.as_deref())),
        ("--machine", placed.machine.as_ref().and_then(|m| m.id.as_deref())),
        ("--base-commit", base_commit),
        ("--base-ref", placed.base_ref.as_deref()),
        ("--target", placed.target.as_deref()),
        ("--target-commit", placed.target_commit.as_deref()),
    ];
    let before = args.len();
    for (flag, value) in known {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            args.push(Arg::literal(flag));
            args.push(Arg::exact(value));
        }
    }
    (args.len() > before).then_some(args)
}

/// Whether an error says the `nika` program has no `run place` command.
fn lacks_run_place(message: &str) -> bool {
    let text = message.to_lowercase();
    text.contains("unknown command \"run\"") || text.contains("unknown run command") || (text.contains("unknown") && text.contains("place"))
}

/// What is known about one run's place, and whether it still has to be sent.
#[derive(Default)]
pub(crate) struct PlaceState {
    base_commit: Option<String>,
    placed: Option<Placed>,
    /// The run's end was seen: no workspace is coming any more, so what is known is all there is.
    ended: bool,
    /// Sent, or nothing to send.
    done: bool,
    /// Not sent for this run (the program has no such command).
    off: bool,
    failures: u32,
    retry_at: Option<Instant>,
    last_failure: Option<String>,
}

impl PlaceState {
    /// Learns from one event of the run. Only the first `PlaceRecorded` counts: a place is
    /// fixed once.
    pub(crate) fn observe(&mut self, event: &Event) {
        match &event.kind {
            EventKind::WorkspaceReady { base_commit, .. } => {
                self.base_commit = Some(base_commit.clone()).filter(|c| !c.is_empty());
            }
            EventKind::PlaceRecorded { repository, machine, base_ref, target, target_commit } if self.placed.is_none() => {
                self.placed = Some(Placed {
                    repository: repository.clone(),
                    machine: machine.clone(),
                    base_ref: base_ref.clone(),
                    target: target.clone(),
                    target_commit: target_commit.clone(),
                });
            }
            EventKind::RunFinished { .. } => self.ended = true,
            _ => {}
        }
    }

    /// A place is ready to be sent and has not been: it was recorded, and either the
    /// workspace's base commit is known or the run has ended without one. A place that is only
    /// waiting for its workspace is not pending, so it is neither sent half-known nor reported
    /// as unsent.
    pub(crate) fn pending(&self) -> bool {
        self.placed.is_some() && !self.done && !self.off && (self.base_commit.is_some() || self.ended)
    }

    /// When a failed send should be tried again.
    pub(crate) fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    /// Sends the place, if it is waiting. With `force`, a pause that has not ended is ignored.
    pub(crate) fn advance(&mut self, shared: &Shared, run: &RunId, force: bool) -> Step {
        if !self.pending() {
            return Step::Done;
        }
        if listed(&NO_RUN_PLACE, &shared.launcher.program) {
            self.off = true;
            return Step::Done;
        }
        if !force && self.retry_at.is_some_and(|at| Instant::now() < at) {
            return Step::Retry;
        }
        self.retry_at = None;
        let Some(placed) = self.placed.as_ref() else { return Step::Done };
        let Some(args) = run_place_args(run.as_str(), self.base_commit.as_deref(), placed) else {
            self.done = true;
            return Step::Done;
        };
        match shared.call(&args, None) {
            Ok(_) => {
                self.done = true;
                self.failures = 0;
                self.last_failure = None;
                Step::Done
            }
            Err(fault) if lacks_run_place(&fault.message) => {
                add(&NO_RUN_PLACE, &shared.launcher.program);
                self.off = true;
                shared.warn("the run's place is not recorded in Nanika: this `nika` program has no `run place` command (it is too old)".to_string());
                Step::Done
            }
            Err(fault) if fault.message.starts_with("cannot start") => {
                self.off = true;
                shared.warn(format!("the run's place is not recorded in Nanika: {}", fault.message));
                Step::Done
            }
            Err(fault) => self.retry(shared, fault),
        }
    }

    /// Wants the place sent again after a pause that doubles with each failure in a row.
    fn retry(&mut self, shared: &Shared, fault: Fault) -> Step {
        self.failures += 1;
        let doublings = (self.failures - 1).min(BACKOFF_DOUBLINGS);
        self.retry_at = Some(Instant::now() + shared.upload_pause.saturating_mul(1 << doublings));
        shared.remember(&fault);
        self.last_failure = Some(shared.launcher.redact(&fault.message).into_string());
        Step::Retry
    }

    /// The warning for a place that could not be sent in the end.
    pub(crate) fn unsent_warning(&self, run: &RunId) -> String {
        let why = self.last_failure.clone().unwrap_or_else(|| "no reason was given".to_string());
        format!("the place of {run} was not recorded in Nanika: Nanika could not be reached ({why}). The run's log has it.")
    }
}

// ------------------------------------------------------------- the agent's state

/// Where the agent is working now: the folder of the run, the repository's name, the branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkWhere {
    pub folder: String,
    pub repo: String,
    /// Empty for a mission with no repository.
    pub branch: String,
}

/// What is known of one run, for the agent's state.
#[derive(Default)]
struct Facts {
    repo_folder: Option<PathBuf>,
    workspace: Option<(PathBuf, String)>,
    repository: Option<String>,
}

#[derive(Default)]
struct Tracker {
    runs: HashMap<RunId, Facts>,
    /// The run the agent is working on: the last whose workspace became ready and has not ended.
    active: Option<RunId>,
    /// A state with a place has been sent and not cleared since.
    flagged: bool,
}

impl Tracker {
    /// Where the agent is working, once a run's workspace is ready and until it ends.
    fn current(&self) -> Option<WorkWhere> {
        let facts = self.runs.get(self.active.as_ref()?)?;
        let (folder, branch) = facts.workspace.as_ref()?;
        let name_of = |path: &Path| path.file_name().map(|n| n.to_string_lossy().into_owned());
        let repo = facts
            .repository
            .clone()
            .or_else(|| facts.repo_folder.as_deref().and_then(name_of))
            .or_else(|| name_of(folder))
            .unwrap_or_default();
        Some(WorkWhere { folder: folder.display().to_string(), repo, branch: branch.clone() })
    }
}

/// Follows the runs the link shows and says where the agent is working.
#[derive(Default)]
pub(crate) struct WorkTracker {
    inner: Mutex<Tracker>,
}

impl WorkTracker {
    /// Learns from one event.
    pub(crate) fn observe(&self, event: &Event) {
        let mut tracker = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match &event.kind {
            EventKind::RunStarted { repo, .. } => {
                tracker.runs.entry(event.run.clone()).or_default().repo_folder.clone_from(repo);
            }
            EventKind::WorkspaceReady { path, branch, .. } => {
                tracker.runs.entry(event.run.clone()).or_default().workspace = Some((path.clone(), branch.clone()));
                tracker.active = Some(event.run.clone());
            }
            EventKind::PlaceRecorded { repository, .. } => {
                tracker.runs.entry(event.run.clone()).or_default().repository = repository.as_ref().map(|r| r.name.clone());
            }
            EventKind::RunFinished { .. } => {
                tracker.runs.remove(&event.run);
                if tracker.active.as_ref() == Some(&event.run) {
                    tracker.active = None;
                }
            }
            _ => {}
        }
    }

    /// The flags the next `state` command carries (see [`state_flags`]), and a note of whether
    /// the agent now has a place set.
    pub(crate) fn flags(&self, state: &str) -> Vec<Arg> {
        let mut tracker = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let flags = state_flags(state, tracker.current().as_ref(), tracker.flagged);
        if !flags.is_empty() {
            tracker.flagged = !is_resting(state);
        }
        flags
    }
}

/// The states in which the agent is not working on anything.
fn is_resting(state: &str) -> bool {
    matches!(state, "idle" | "done" | "error")
}

/// The flags a state command carries: where the agent works while it works or waits for an
/// answer, and, when it goes idle, done or into an error after a place was set (`flagged`),
/// empty values that clear them. Nothing is said before a run has a workspace, and nothing
/// is cleared that was never set. The folder, the name and the branch are exact values.
pub(crate) fn state_flags(state: &str, at: Option<&WorkWhere>, flagged: bool) -> Vec<Arg> {
    let pairs: Vec<(&'static str, String)> = match (is_resting(state), at) {
        (true, _) if flagged => vec![("--folder", String::new()), ("--repo", String::new()), ("--branch", String::new())],
        (true, _) | (false, None) => Vec::new(),
        (false, Some(at)) => {
            let mut pairs = vec![("--folder", at.folder.clone()), ("--repo", at.repo.clone())];
            if !at.branch.is_empty() {
                pairs.push(("--branch", at.branch.clone()));
            }
            pairs
        }
    };
    pairs.into_iter().flat_map(|(flag, value)| [Arg::literal(flag), Arg::exact(value)]).collect()
}

/// Whether a `nika` program is known not to take the place flags on `state`.
pub(crate) fn state_flags_refused(program: &Path) -> bool {
    listed(&NO_STATE_FLAGS, program)
}

/// Remembers that this `nika` program does not take the place flags on `state`.
pub(crate) fn refuse_state_flags(program: &Path) {
    add(&NO_STATE_FLAGS, program);
}

/// Whether an error says the program does not know a flag it was given.
pub(crate) fn refuses_flags(message: &str) -> bool {
    let text = message.to_lowercase();
    let unknown = text.contains("unknown") || text.contains("unexpected") || text.contains("unrecognized") || text.contains("not defined");
    unknown && (text.contains("flag") || text.contains("argument") || text.contains("option") || text.contains("--folder") || text.contains("--repo") || text.contains("--branch"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn named(id: Option<&str>, name: &str) -> Named {
        Named { id: id.map(str::to_string), name: name.into() }
    }

    #[test]
    fn run_place_carries_a_flag_for_each_thing_that_is_known_and_only_those() {
        let all = Placed {
            repository: Some(named(Some("repo_1"), "crew")),
            machine: Some(named(Some("mch_1"), "Mac")),
            base_ref: Some("origin/lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        };
        assert_eq!(
            run_place_args("run_1", Some("f00ba4"), &all).unwrap(),
            [
                "run", "place", "run_1", "--repository", "repo_1", "--machine", "mch_1", "--base-commit", "f00ba4", "--base-ref", "origin/lead/trunk",
                "--target", "lead/trunk", "--target-commit", "a1b2c3d"
            ]
        );
        // A name with no id is not something Nanika can be given.
        let some = Placed { repository: Some(named(None, "crew")), machine: Some(named(None, "Mac")), target: Some("main".into()), ..Placed::default() };
        assert_eq!(run_place_args("run_1", None, &some).unwrap(), ["run", "place", "run_1", "--target", "main"]);
        assert_eq!(run_place_args("run_1", None, &Placed::default()), None);
    }

    #[test]
    fn a_place_is_exact_values_and_none_of_it_is_words() {
        let all = Placed { target: Some("lead/trunk".into()), base_ref: Some("origin/lead/trunk".into()), ..Placed::default() };
        let args = run_place_args("run_1", Some("f00ba4"), &all).unwrap();
        assert!(args.iter().all(|arg| !arg.is_words()), "{args:?}");
        let flags = state_flags("working", Some(&WorkWhere { folder: "/w/run_1".into(), repo: "crew".into(), branch: "nk/run_1".into() }), false);
        assert!(flags.iter().all(|arg| !arg.is_words()), "{flags:?}");
    }

    #[test]
    fn state_flags_set_where_the_agent_works_and_clear_only_what_was_set() {
        let at = WorkWhere { folder: "/w/run_1".into(), repo: "crew".into(), branch: "nk/run_1".into() };
        assert_eq!(state_flags("working", Some(&at), false), ["--folder", "/w/run_1", "--repo", "crew", "--branch", "nk/run_1"]);
        assert_eq!(state_flags("blocked", Some(&at), true), ["--folder", "/w/run_1", "--repo", "crew", "--branch", "nk/run_1"]);
        for resting in ["idle", "done", "error"] {
            assert_eq!(state_flags(resting, Some(&at), true), ["--folder", "", "--repo", "", "--branch", ""], "{resting}");
            assert_eq!(state_flags(resting, None, true), ["--folder", "", "--repo", "", "--branch", ""], "{resting}");
            assert!(state_flags(resting, None, false).is_empty(), "{resting}: nothing to clear");
        }
        assert!(state_flags("working", None, false).is_empty(), "nothing is said before a workspace exists");
        let no_branch = WorkWhere { branch: String::new(), ..at };
        assert_eq!(state_flags("working", Some(&no_branch), false), ["--folder", "/w/run_1", "--repo", "crew"]);
    }

    #[test]
    fn the_tracker_sets_flags_while_a_run_works_and_clears_them_once_when_it_ends() {
        let event = |kind: EventKind| Event { seq: 1, at_ms: 1, run: RunId::from("run_1"), phase: None, attempt: None, kind };
        let tracker = WorkTracker::default();
        assert!(tracker.flags("idle").is_empty(), "never set, nothing to clear");
        tracker.observe(&event(EventKind::WorkspaceReady { path: "/w/run_1".into(), branch: "nk/run_1".into(), base_commit: "abc".into() }));
        assert_eq!(tracker.flags("working").len(), 6);
        tracker.observe(&event(EventKind::RunFinished { outcome: nk_core::RunOutcome::Accepted }));
        assert_eq!(tracker.flags("done"), ["--folder", "", "--repo", "", "--branch", ""]);
        assert!(tracker.flags("idle").is_empty(), "cleared once");
    }

    #[test]
    fn the_tracker_names_the_repository_by_nikas_name_else_the_repo_folder_else_the_run_folder() {
        use nk_core::MissionSpec;
        let event = |kind: EventKind| Event { seq: 1, at_ms: 1, run: RunId::from("run_1"), phase: None, attempt: None, kind };
        let started = |repo: Option<&str>| {
            let spec = MissionSpec { title: "t".into(), repo: repo.map(PathBuf::from), base: None, allow_unchecked: true, phases: vec![] };
            event(EventKind::RunStarted { title: "t".into(), repo: spec.repo.clone(), phases: vec![], spec, effort_recorded: false })
        };
        let ready = || event(EventKind::WorkspaceReady { path: "/w/run_1".into(), branch: "nk/run_1".into(), base_commit: "abc".into() });
        let current = |tracker: &WorkTracker| tracker.inner.lock().unwrap().current();

        let tracker = WorkTracker::default();
        assert_eq!(current(&tracker), None);
        tracker.observe(&started(Some("/home/example/dev/crew")));
        assert_eq!(current(&tracker), None, "no workspace yet");
        tracker.observe(&ready());
        assert_eq!(current(&tracker), Some(WorkWhere { folder: "/w/run_1".into(), repo: "crew".into(), branch: "nk/run_1".into() }));
        tracker.observe(&event(EventKind::PlaceRecorded { repository: Some(named(None, "Nanika App")), machine: None, base_ref: None, target: None, target_commit: None }));
        assert_eq!(current(&tracker).map(|w| w.repo), Some("Nanika App".to_string()));
        tracker.observe(&event(EventKind::RunFinished { outcome: nk_core::RunOutcome::Accepted }));
        assert_eq!(current(&tracker), None, "the run is over");

        let bare = WorkTracker::default();
        bare.observe(&started(None));
        bare.observe(&ready());
        assert_eq!(current(&bare).map(|w| w.repo), Some("run_1".to_string()));
    }

    #[test]
    fn errors_that_mean_an_old_nika_are_told_from_ones_that_do_not() {
        assert!(lacks_run_place("nika run exited with code 1: unknown run command \"place\"; use create"));
        assert!(lacks_run_place("crew: unknown command \"run\""));
        assert!(!lacks_run_place("nika run place exited with code 1: cannot reach the server"));
        assert!(refuses_flags("nika state exited with code 2: unknown flag: --folder"));
        assert!(refuses_flags("flag provided but not defined: -folder"));
        assert!(refuses_flags("error: unexpected argument '--branch' found"));
        assert!(!refuses_flags("nika state exited with code 1: cannot reach the server"));
    }
}
