//! Shared fakes for the tests: a scripted mission runner, an `sh`-based checker, and a
//! case built in a temporary folder.

use crate::case::{Case, RepoSource};
use crate::git::git;
use crate::run::TrialResult;
use nk_core::{
    AttemptResult, CancelToken, CheckResult, CheckSpec, Checker, Event, EventKind, Fault, MissionRunner, MissionSpec,
    Outcome, PhaseId, PhaseKind, PhaseOutcome, RunId, RunOutcome, RunSummary, Usage, WorkerExit, now_ms,
};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

/// A mission with no phases; the fake runner never reads them.
pub fn mission(title: &str) -> MissionSpec {
    MissionSpec { title: title.into(), repo: None, base: Some("stale-base".into()), allow_unchecked: true, phases: vec![] }
}

/// A grader that passes when `file` contains `text`.
pub fn grader_contains(name: &str, file: &str, text: &str) -> CheckSpec {
    grader_command(name, &format!("grep -q '{text}' '{file}'"))
}

/// A grader that runs a shell command.
pub fn grader_command(name: &str, command: &str) -> CheckSpec {
    CheckSpec { name: name.into(), argv: vec!["sh".into(), "-c".into(), command.into()], timeout_secs: 30 }
}

/// A real checker for tests: runs `argv` in `workdir` and reports the exit code.
pub struct ShChecker;

impl Checker for ShChecker {
    fn run(&self, check: &CheckSpec, workdir: &Path, _cancel: &CancelToken) -> Outcome<CheckResult> {
        let (program, args) = check.argv.split_first().ok_or_else(|| Fault::invalid("empty argv"))?;
        let started = Instant::now();
        let output = Command::new(program)
            .args(args)
            .current_dir(workdir)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Fault::io(format!("{e}")))?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Ok(CheckResult {
            passed: output.status.success(),
            exit_code: output.status.code(),
            duration_ms: started.elapsed().as_millis() as u64,
            timed_out: false,
            output_tail: text,
            place: None,
            notes: Vec::new(),
        })
    }
}

/// A case whose repo source is a folder inside a temporary root.
pub struct Env {
    pub root: tempfile::TempDir,
    pub case: Case,
}

impl Env {
    pub fn new(files: &[(&str, &str)], graders: &[CheckSpec]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("source");
        fs::create_dir_all(&src).unwrap();
        for (name, body) in files {
            fs::write(src.join(name), body).unwrap();
        }
        let case = Case {
            name: "case".into(),
            description: "a test case".into(),
            mission: mission("test mission"),
            repo: RepoSource::Folder(src),
            graders: graders.to_vec(),
            trials: 1,
            expect: Default::default(),
        };
        Self { root, case }
    }

    pub fn source_dir(&self) -> Option<&Path> {
        match &self.case.repo {
            RepoSource::Folder(p) => Some(p),
            RepoSource::Bundle { .. } => None,
        }
    }
}

/// What the fake runner does for one trial.
#[derive(Clone)]
pub struct Step {
    files: Vec<(String, String)>,
    outcome: RunOutcome,
    fault: Option<Fault>,
    branch: bool,
    /// Events written to the run's log after `WorkspaceReady`: a phase id and what happened.
    extra: Vec<(String, EventKind)>,
}

impl Step {
    /// Writes `files` on a new branch and reports an accepted run.
    pub fn accepted(files: &[(&str, &str)]) -> Self {
        Self::ending(files, RunOutcome::Accepted)
    }

    /// Writes `files` on a new branch and reports `outcome`.
    pub fn ending(files: &[(&str, &str)], outcome: RunOutcome) -> Self {
        let files = files.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        Self { files, outcome, fault: None, branch: true, extra: vec![] }
    }

    /// The runner returns this fault instead of a summary.
    pub fn fault(fault: Fault) -> Self {
        Self { files: vec![], outcome: RunOutcome::Accepted, fault: Some(fault), branch: true, extra: vec![] }
    }

    /// Leaves its files uncommitted on the base branch and writes no `WorkspaceReady` event.
    pub fn without_branch(mut self) -> Self {
        self.branch = false;
        self
    }

    /// Writes a passed work phase into the run's log. Each check is
    /// `(name, passed at the baseline, passed after the work)`.
    pub fn with_work_phase(mut self, phase: &str, checks: &[(&str, bool, bool)]) -> Self {
        let mut add = |kind: EventKind| self.extra.push((phase.to_string(), kind));
        add(EventKind::PhaseStarted { kind: PhaseKind::Work });
        for (check, before, _) in checks {
            add(EventKind::BaselineFinished {
                check: (*check).into(),
                passed: *before,
                exit_code: Some(i32::from(!*before)),
                duration_ms: 1,
                output_tail: String::new(),
                place: None,
            });
        }
        for (check, _, after) in checks {
            add(EventKind::CheckFinished {
                check: (*check).into(),
                passed: *after,
                exit_code: Some(i32::from(!*after)),
                duration_ms: 1,
                output_tail: String::new(),
                place: None,
            });
        }
        add(EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        self
    }

    /// Writes a finished attempt that spent `tokens` (input, output, cache read, cache write) into the run's log.
    pub fn with_attempt(self, phase: &str, tokens: (u64, u64, u64, u64)) -> Self {
        self.with_attempt_costing(phase, tokens, 0.1)
    }

    /// Writes a finished attempt that reported no usage at all (no tokens, no cost): one killed at its timeout, cancelled, or
    /// crashed before its final result line.
    pub fn with_attempt_without_usage(mut self, phase: &str) -> Self {
        let usage = Usage { provider: "claude".into(), model: "sonnet".into(), ..Usage::default() };
        let exit = WorkerExit::TimedOut;
        let result = AttemptResult { exit, usage, session: None, final_text: String::new() };
        self.extra.push((phase.to_string(), EventKind::AttemptFinished { result }));
        self
    }

    /// Writes a finished attempt that spent `tokens` and reported a cost of `cost`.
    pub fn with_attempt_costing(mut self, phase: &str, tokens: (u64, u64, u64, u64), cost: f64) -> Self {
        let usage = Usage {
            provider: "claude".into(),
            model: "sonnet".into(),
            input_tokens: tokens.0,
            output_tokens: tokens.1,
            cache_read_tokens: tokens.2,
            cache_write_tokens: tokens.3,
            cost_usd: Some(cost),
        };
        let result = AttemptResult { exit: WorkerExit::Completed, usage, session: None, final_text: String::new() };
        self.extra.push((phase.to_string(), EventKind::AttemptFinished { result }));
        self
    }
}

/// A `MissionRunner` that edits the repo copy in scripted ways, one `Step` per call.
pub struct FakeRunner {
    steps: Mutex<VecDeque<Step>>,
    specs: Mutex<Vec<MissionSpec>>,
    logs: tempfile::TempDir,
    counter: AtomicU32,
}

impl FakeRunner {
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            specs: Mutex::new(vec![]),
            logs: tempfile::tempdir().unwrap(),
            counter: AtomicU32::new(0),
        }
    }

    /// The specs the runner was called with.
    pub fn seen_specs(&self) -> Vec<MissionSpec> {
        self.specs.lock().unwrap().clone()
    }
}

impl MissionRunner for FakeRunner {
    fn run(&self, spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
        self.specs.lock().unwrap().push(spec.clone());
        let step = self.steps.lock().unwrap().pop_front().ok_or_else(|| Fault::internal("no step left"))?;
        if let Some(fault) = step.fault {
            return Err(fault);
        }
        let repo: PathBuf = spec.repo.clone().ok_or_else(|| Fault::invalid("mission has no repo"))?;
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let run = RunId::new(now_ms(), n);
        let branch = format!("nk/{run}");
        if step.branch {
            git(&repo, &["checkout", "-q", "-b", &branch])?;
        }
        for (name, body) in &step.files {
            fs::write(repo.join(name), body).map_err(|e| Fault::io(e.to_string()))?;
        }
        if step.branch {
            git(&repo, &["add", "-A"])?;
            git(&repo, &["commit", "-q", "--allow-empty", "-m", "work"])?;
        }
        let log_dir = self.logs.path().join(run.as_str());
        fs::create_dir_all(&log_dir).map_err(|e| Fault::io(e.to_string()))?;
        let log_path = log_dir.join("events.jsonl");
        let mut kinds: Vec<(Option<PhaseId>, EventKind)> = Vec::new();
        if step.branch {
            kinds.push((None, EventKind::WorkspaceReady { path: repo, branch, base_commit: String::new() }));
        }
        kinds.extend(step.extra.iter().map(|(phase, kind)| (Some(PhaseId::from(phase.as_str())), kind.clone())));
        if !kinds.is_empty() {
            let mut text = String::new();
            for (i, (phase, kind)) in kinds.into_iter().enumerate() {
                let event = Event { seq: i as u64 + 1, at_ms: now_ms(), run: run.clone(), phase, attempt: None, kind };
                text.push_str(&serde_json::to_string(&event).unwrap());
                text.push('\n');
            }
            fs::write(&log_path, text).map_err(|e| Fault::io(e.to_string()))?;
        }
        Ok(RunSummary { run, outcome: step.outcome, duration_ms: 10, cost_usd: Some(0.5), attempts: 2, log_path })
    }
}

/// A trial result with the given figures, for report tests.
pub fn trial(n: u32, passed: bool, duration_ms: u64, cost_usd: Option<f64>, attempts: u32) -> TrialResult {
    TrialResult {
        trial: n,
        outcome: Some(if passed { RunOutcome::Accepted } else { RunOutcome::Cancelled }),
        error: None,
        graders: vec![],
        passed,
        duration_ms,
        cost_usd,
        attempts,
        log_path: None,
        proved_phases: 0,
        not_proved_phases: 0,
        tokens: None,
        reason: None,
    }
}

/// [`trial`] that spent `(input, output, cache read, cache write)` tokens.
pub fn trial_with_tokens(n: u32, passed: bool, tokens: (u64, u64, u64, u64)) -> TrialResult {
    let (input, output, cache_read, cache_write) = tokens;
    TrialResult { tokens: Some(crate::Tokens { input, output, cache_read, cache_write }), ..trial(n, passed, 1000, Some(1.0), 1) }
}
