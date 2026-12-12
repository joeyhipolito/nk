//! Tests: throwaway repositories in temp folders, a local bare repository as the remote,
//! and a fake `gh` script. Nothing here touches a real repository or the network.
//!
//! This file holds the helpers and the fixture; the cases are in `tests/`.

mod merge_cases;
mod plan_cases;
mod pr_cases;
mod round2_cases;
mod per_file_change_cases;
mod line_by_line_change_cases;
mod repo_lock_cases;
mod open_findings_cases;

use crate::*;
use nk_core::{
    AttemptResult, CheckSpec, EventKind, EventSink, FailReason, MissionSpec, PhaseId, PhaseKind, PhaseOutcome, PhaseSpec, RunId, RunOutcome,
    Runtime, Tier, Usage, WorkerExit,
};
use nk_log::RunLog;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tempfile::TempDir;

const TITLE: &str = "Add greeting";
const SHORT: &str = "abcdef12";
const PR_URL: &str = "https://example.test/acme/widgets/pull/7";

// ------------------------------------------------------------------ git helpers

fn git_cmd(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Test Person")
        .env("GIT_AUTHOR_EMAIL", "test@example.test")
        .env("GIT_COMMITTER_NAME", "Test Person")
        .env("GIT_COMMITTER_EMAIL", "test@example.test");
    c
}

/// Runs git, requires success, returns trimmed output.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_cmd(dir, args).output().unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Runs git and returns its output whether or not it succeeded.
fn git_any(dir: &Path, args: &[&str]) -> String {
    let out = git_cmd(dir, args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let full = dir.join(path);
        if *content == "<delete>" {
            fs::remove_file(&full).unwrap();
        } else {
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, content).unwrap();
        }
    }
}

fn commit(dir: &Path, files: &[(&str, &str)], message: &str) {
    write_files(dir, files);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Every ref, the index, the status, HEAD, the worktree list and every file outside `.git`.
fn snapshot(repo: &Path) -> String {
    let mut text = String::new();
    for args in [
        &["for-each-ref", "--format=%(refname) %(objectname)"][..],
        &["ls-files", "-s"],
        &["status", "--porcelain", "--ignored"],
        &["symbolic-ref", "-q", "HEAD"],
        &["worktree", "list", "--porcelain"],
    ] {
        text.push_str(&format!("== {args:?}\n{}\n", git_any(repo, args)));
    }
    for (path, content) in files_of(repo) {
        text.push_str(&format!("== file {path}\n{content}\n"));
    }
    text
}

/// Every file under `dir` outside `.git`, sorted, with its content.
fn files_of(dir: &Path) -> Vec<(String, String)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if path.is_dir() {
                walk(&path, base, out);
            } else {
                let rel = path.strip_prefix(base).unwrap().to_string_lossy().into_owned();
                out.push((rel, String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned()));
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files);
    files.sort();
    files
}

// --------------------------------------------------------------------- fixture

struct Fx {
    _tmp: TempDir,
    root: PathBuf,
    repo: PathBuf,
    run: RunId,
    base: String,
    /// What the mission said its base was.
    spec_base: Option<String>,
    cost: Option<f64>,
    /// The open findings the run's last review left, in the run's work and in code it did not change.
    open: (Vec<String>, Vec<String>),
    /// When not empty, the run's review first blocked and warned of these, and the review that follows it (of the fix) warned of nothing.
    first_warnings: Vec<String>,
    /// With `first_warnings`: the second review judged the whole work again (`--later-reviews full`, or a log from before reviews of a fix existed) and
    /// so holds no `earlier` list; when false it is a review of a fix, which does.
    whole_work_again: bool,
}

impl Fx {
    /// A repository on `main` holding `a.txt` and `b.txt`, with a person's identity in its config.
    fn new() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Test Person"]);
        git(&repo, &["config", "user.email", "test@example.test"]);
        commit(&repo, &[("a.txt", "one\n"), ("b.txt", "base\n"), (".gitignore", "target/\n")], "base");
        let base = git(&repo, &["rev-parse", "HEAD"]);
        Fx { _tmp: tmp, root, repo, run: RunId::new(1_700_000_000_000, 0xabcd_ef12), base, spec_base: Some("main".into()), cost: Some(0.5), open: (Vec::new(), Vec::new()), first_warnings: Vec::new(), whole_work_again: false }
    }

    /// A fixture whose run has already left two commits on its branch.
    fn with_run() -> Fx {
        let mut fx = Fx::new();
        fx.make_run(&[&[("a.txt", "hello\n"), ("c.txt", "new\n")], &[("b.txt", "base\nmore\n")]]);
        fx
    }

    fn branch(&self) -> String {
        format!("nk/{}", self.run)
    }

    /// Branches the run's branch off `main`, commits each set of files, and goes back to `main`.
    fn make_run(&mut self, commits: &[&[(&str, &str)]]) {
        self.base = git(&self.repo, &["rev-parse", "HEAD"]);
        git(&self.repo, &["checkout", "-q", "-b", &self.branch()]);
        for (i, files) in commits.iter().enumerate() {
            commit(&self.repo, files, &format!("build step {}", i + 1));
        }
        git(&self.repo, &["checkout", "-q", "main"]);
    }

    /// Adds a bare repository as `origin`, pushes `main` and learns its default branch.
    fn add_remote(&self) -> PathBuf {
        let bare = self.root.join("remote.git");
        fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&self.repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&self.repo, &["push", "-q", "origin", "main"]);
        git(&self.repo, &["remote", "set-head", "origin", "main"]);
        bare
    }

    fn spec(&self) -> MissionSpec {
        let build = PhaseSpec {
            id: "build".into(),
            kind: PhaseKind::Work,
            objective: "Add a greeting to a.txt so that `grep hello a.txt` succeeds.\nKeep it short.".into(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![CheckSpec { name: "tests".into(), argv: vec!["true".into()], timeout_secs: 60 }],
            max_attempts: None,
            timeout_secs: None,
        };
        let review = PhaseSpec {
            id: "review".into(),
            kind: PhaseKind::Review,
            objective: "Review the greeting change for correctness".into(),
            persona: Some("staff-code-reviewer".into()),
            depends: vec!["build".into()],
            checks: vec![],
            ..build.clone()
        };
        MissionSpec {
            title: TITLE.into(),
            repo: Some(self.repo.clone()),
            base: self.spec_base.clone(),
            allow_unchecked: false,
            phases: vec![build, review],
        }
    }

    /// Writes a run log under `runs/<tag>/` ending in `outcome` (`None`: no `RunFinished`).
    /// Returns the path of its `events.jsonl`. Call once per `tag`.
    fn log(&self, tag: &str, outcome: Option<RunOutcome>) -> PathBuf {
        let dir = self.root.join("runs").join(tag);
        fs::create_dir_all(&dir).unwrap();
        let log = RunLog::create(&dir, &self.run).unwrap();
        let (build, review) = (PhaseId::from("build"), PhaseId::from("review"));
        let tip = git(&self.repo, &["rev-parse", &self.branch()]);
        let emit = |phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind| {
            log.emit(phase, attempt, kind).unwrap();
        };
        emit(
            None,
            None,
            EventKind::RunStarted {
                title: TITLE.into(),
                repo: Some(self.repo.clone()),
                phases: vec![build.clone(), review.clone()],
                spec: self.spec(),
                effort_recorded: false,
            },
        );
        emit(
            None,
            None,
            EventKind::WorkspaceReady {
                path: self.root.join("worktrees").join(self.run.as_str()),
                branch: self.branch(),
                base_commit: self.base.clone(),
            },
        );
        emit(Some(&build), None, EventKind::PhaseStarted { kind: PhaseKind::Work });
        emit(Some(&build), Some(1), EventKind::AttemptStarted { runtime: Runtime::Claude, model: "sonnet".into(), tier: Tier::Work, effort: None });
        emit(
            Some(&build),
            Some(1),
            EventKind::AttemptFinished {
                result: AttemptResult {
                    exit: WorkerExit::Completed,
                    usage: Usage { provider: "claude".into(), model: "sonnet".into(), cost_usd: self.cost, ..Usage::default() },
                    session: None,
                    final_text: "done".into(),
                },
            },
        );
        emit(Some(&build), Some(1), EventKind::ChangeRecorded { commit: tip, files_changed: 2, insertions: 3, deletions: 1 });
        emit(Some(&build), Some(1), EventKind::CheckStarted { check: "tests".into(), argv: vec!["true".into()] });
        let passed = !matches!(outcome, Some(RunOutcome::Failed { .. }));
        emit(
            Some(&build),
            Some(1),
            EventKind::CheckFinished { check: "tests".into(), passed, exit_code: Some(i32::from(!passed)), duration_ms: 5, output_tail: String::new(), place: None },
        );
        let phase_outcome = if passed {
            PhaseOutcome::Passed
        } else {
            PhaseOutcome::Failed { why: FailReason::CheckFailed { check: "tests".into() } }
        };
        emit(Some(&build), None, EventKind::PhaseFinished { outcome: phase_outcome });
        if passed {
            emit(Some(&review), None, EventKind::PhaseStarted { kind: PhaseKind::Review });
            if !self.first_warnings.is_empty() {
                emit(
                    Some(&review),
                    Some(1),
                    EventKind::ReviewFinished {
                        passed: false,
                        blockers: vec!["missing tests".into()],
                        warnings: self.first_warnings.clone(),
                        earlier: Vec::new(),
                        open_in_work: Vec::new(),
                        open_elsewhere: Vec::new(),
                    },
                );
            }
            emit(
                Some(&review),
                Some(1),
                EventKind::ReviewFinished {
                    passed: true,
                    blockers: vec![],
                    warnings: if self.first_warnings.is_empty() { vec!["Name is hard-coded".into()] } else { Vec::new() },
                    // The review that follows a send-back is a review of a fix, which answers for each blocker that was sent back.
                    earlier: if self.first_warnings.is_empty() || self.whole_work_again {
                        Vec::new()
                    } else {
                        vec![nk_core::EarlierBlocker { text: "missing tests".into(), fixed: true, why: String::new() }]
                    },
                    open_in_work: self.open.0.clone(),
                    open_elsewhere: self.open.1.clone(),
                },
            );
            emit(Some(&review), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        }
        if let Some(outcome) = outcome {
            emit(None, None, EventKind::RunFinished { outcome });
        }
        log.path().to_path_buf()
    }

    fn accepted(&self) -> PathBuf {
        self.log("accepted", Some(RunOutcome::Accepted))
    }

    fn settings(&self) -> Settings {
        Settings {
            env: vec![("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()), ("GIT_CONFIG_NOSYSTEM".into(), "1".into())],
            timeout: Duration::from_secs(30),
            ..Settings::default()
        }
    }

    /// Settings with a fake `gh` that logs its calls and the body it was given.
    fn settings_with_gh(&self) -> Settings {
        let gh = self.root.join("fake-gh");
        script(
            &gh,
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> \"$GH_LOG\"\n\
             case \"$1\" in\n\
               --version) echo 'gh version 0.0.0 (fake)' ;;\n\
               pr) cat > \"$GH_BODY\"\n\
                   if [ -n \"$GH_FAIL_PR\" ]; then echo 'GraphQL: no' >&2; exit 1; fi\n\
                   echo 'Creating pull request'\n\
                   echo 'https://example.test/acme/widgets/pull/7' ;;\n\
             esac\n",
        );
        let mut settings = self.settings();
        settings.gh = gh;
        settings.env.push(("GH_LOG".into(), self.root.join("gh-calls.txt").to_string_lossy().into_owned()));
        settings.env.push(("GH_BODY".into(), self.root.join("gh-body.txt").to_string_lossy().into_owned()));
        settings
    }

    /// The calls the fake `gh` received, one per line.
    fn gh_calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("gh-calls.txt")).unwrap_or_default().lines().map(str::to_string).collect()
    }

    /// A merge into `main`, named (`--into main`): a run that wrote no place down is refused
    /// without a branch being named, so the fixture's logs, which write none, name one.
    fn merge_mode(&self, style: MergeStyle) -> Mode {
        Mode::Merge { style, target: Some("main".into()) }
    }

    /// A pull request against `main`, named (`--into main`); see [`Fx::merge_mode`].
    fn pr_mode(&self) -> Mode {
        Mode::PullRequest { target: Some("main".into()), remote: None }
    }

    /// A merge that names no branch: it takes the one the run wrote down, or is refused.
    fn merge_mode_unnamed(&self, style: MergeStyle) -> Mode {
        Mode::Merge { style, target: None }
    }

    /// A pull request that names no branch: it takes the one the run wrote down, or is refused.
    fn pr_mode_unnamed(&self) -> Mode {
        Mode::PullRequest { target: None, remote: None }
    }

    fn patch_mode(&self, name: &str) -> Mode {
        Mode::Patch { out: self.root.join(name) }
    }
}

fn delivery_json(run_dir: &Path) -> Delivered {
    serde_json::from_str(&fs::read_to_string(run_dir.join(DELIVERY_FILE)).unwrap()).unwrap()
}

fn branch_on_remote(bare: &Path, name: &str) -> Option<String> {
    let out = git_cmd(bare, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")]).output().unwrap();
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn pr_name() -> String {
    format!("nk/add-greeting-{SHORT}")
}
