//! The phase base after a log that missed a line.
//!
//! The commit of a change is made before `ChangeRecorded` is written. If that write fails, a resume
//! that builds the head from the log is one commit behind, and the work is already committed so
//! nothing is "found after an interruption". On a resume the engine reads the workspace's own HEAD:
//! when it is not the head the log gives and it descends from it, it is taken, written down in one
//! note, and no phase starts before that.

use super::*;
use std::process::{Command, Stdio};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A workspace that is a real repository: its first `record` makes a real commit (a new file) and
/// later ones find nothing, so what the engine believes the head is can be compared with what the
/// repository says.
struct Repo {
    dir: tempfile::TempDir,
    base: String,
    made: AtomicUsize,
}

impl Repo {
    fn new() -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join("README.md"), "start\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "base"]);
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        Arc::new(Self { dir, base, made: AtomicUsize::new(0) })
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn head(&self) -> String {
        git(self.path(), &["rev-parse", "HEAD"])
    }
}

impl Workspaces for Repo {
    fn prepare(&self, _: &RunId, _: &MissionSpec) -> Outcome<Workspace> {
        Ok(Workspace { path: self.path().to_path_buf(), branch: "nk/test".into(), base_commit: self.base.clone() })
    }
    fn record(&self, _: &Workspace, message: &str) -> Outcome<Option<Change>> {
        let n = self.made.fetch_add(1, Ordering::SeqCst) + 1;
        // Only the first change is real. A resumed attempt then finds nothing new to commit, which is the
        // case where a head one commit behind shows: nothing moves it on again before the next phase.
        if n > 1 {
            return Ok(None);
        }
        std::fs::write(self.path().join(format!("work-{n}.txt")), format!("{message}\n")).unwrap();
        git(self.path(), &["add", "-A"]);
        git(self.path(), &["commit", "-q", "-m", message]);
        Ok(Some(Change { commit: self.head(), files_changed: 1, insertions: 1, deletions: 0 }))
    }
    fn release(&self, _: &Workspace, _: bool) -> Outcome<()> {
        Ok(())
    }
    fn discard_changes(&self, _: &Workspace) -> Outcome<bool> {
        Ok(false)
    }
    fn tracked_changed(&self, _: &Workspace) -> Outcome<bool> {
        Ok(false)
    }
}

/// One check the checker was asked to run: its name and `NK_PHASE_BASE`.
#[derive(Default)]
struct Recording {
    seen: Mutex<Vec<(String, Option<String>)>>,
}

impl Checker for Recording {
    fn run(&self, _: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
        Ok(passing())
    }
    fn run_with(&self, check: &CheckSpec, _: &Path, _: &CancelToken, vars: &[(&str, &str)], _: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        let phase_base = vars.iter().find(|(n, _)| *n == "NK_PHASE_BASE").map(|(_, v)| (*v).to_string());
        self.seen.lock().unwrap().push((check.name.clone(), phase_base));
        Ok(passing())
    }
}

fn checked(id: &str, deps: &[&str]) -> PhaseSpec {
    let mut p = work(id, deps);
    p.checks = vec![check(&format!("c-{id}"))];
    p
}

fn engine(h: &Harness, repo: Arc<Repo>, checker: Arc<dyn Checker>, sink: Arc<dyn EventSink>) -> Engine {
    let log = h.dir.path().join("events.jsonl");
    Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: repo,
        checker,
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    })
}

fn harness(fail_after: Option<usize>) -> Harness {
    let mut h = Harness::build(fail_after, None, true);
    h.policy.baseline = Baseline::Off;
    h
}

fn spec() -> MissionSpec {
    mission(vec![checked("one", &[]), checked("two", &["one"])])
}

/// A run whose log is cut right after `attempt_finished:one`: the commit of phase one's change was
/// made (the repository has it) and `ChangeRecorded` was never written.
fn run_that_missed_its_change_record() -> (Harness, Arc<Repo>) {
    let repo = Repo::new();
    let dry_repo = Repo::new();
    let dry = harness(None);
    engine(&dry, dry_repo, Arc::new(Recording::default()), dry.sink.clone()).run(&spec(), &CancelToken::new()).unwrap();
    let at = dry.seq().iter().position(|s| s == "attempt_finished:one").expect("the dry run has the event");
    let h = harness(Some(at + 1));
    let died = engine(&h, repo.clone(), Arc::new(Recording::default()), h.sink.clone()).run(&spec(), &CancelToken::new()).unwrap_err();
    assert_eq!(died, Fault::io("disk full"));
    assert!(!h.seq().iter().any(|s| s == "change_recorded:one"), "the log missed the line: {:?}", h.seq());
    assert_ne!(repo.head(), repo.base, "but the commit was made");
    (h, repo)
}

fn resume(h: &Harness, repo: Arc<Repo>, checker: Arc<dyn Checker>) -> (Outcome<RunSummary>, Vec<Event>) {
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let result = engine(h, repo, checker, sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    let all = sink.events.lock().unwrap().clone();
    (result, all[old.len()..].to_vec())
}

fn notes(events: &[Event]) -> Vec<(Level, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Note { level, message } => Some((*level, message.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn a_resume_after_a_commit_whose_record_never_reached_the_log_starts_the_next_phase_from_that_commit() {
    let (h, repo) = run_that_missed_its_change_record();
    let checker = Arc::new(Recording::default());
    let (result, _) = resume(&h, repo.clone(), checker.clone());
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    let seen = checker.seen.lock().unwrap().clone();
    let second: Vec<&(String, Option<String>)> = seen.iter().filter(|(name, _)| name == "c-two").collect();
    assert!(!second.is_empty());
    let first_commit = git(repo.path(), &["rev-list", "--reverse", &format!("{}..HEAD", repo.base)]).lines().next().unwrap().to_string();
    for (name, phase_base) in second {
        assert_eq!(phase_base.as_deref(), Some(first_commit.as_str()), "{name}: phase two starts from the commit phase one left, not from the base {}", repo.base);
    }
}

#[test]
fn the_recovery_is_one_note_that_names_both_commits_and_is_written_before_any_phase_starts() {
    let (h, repo) = run_that_missed_its_change_record();
    let log_head = repo.base.clone();
    let workspace_head = git(repo.path(), &["rev-list", "--reverse", &format!("{}..HEAD", repo.base)]).lines().next().unwrap().to_string();
    let (result, new) = resume(&h, repo, Arc::new(Recording::default()));
    result.unwrap();
    let said: Vec<(Level, String)> = notes(&new).into_iter().filter(|(_, m)| m.contains("workspace")).collect();
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].0, Level::Warn);
    assert!(said[0].1.contains(&log_head) && said[0].1.contains(&workspace_head), "{}", said[0].1);
    let labels: Vec<String> = new.iter().map(label).collect();
    let note_at = new.iter().position(|e| matches!(&e.kind, EventKind::Note { message, .. } if message.contains("workspace"))).unwrap();
    let first_phase_event = labels.iter().position(|l| l.starts_with("phase_started") || l.starts_with("attempt_started")).unwrap();
    assert!(note_at < first_phase_event, "{labels:?}");
}

#[test]
fn a_resume_whose_workspace_agrees_with_the_log_writes_no_such_note() {
    let repo = Repo::new();
    let dry_repo = Repo::new();
    let dry = harness(None);
    engine(&dry, dry_repo, Arc::new(Recording::default()), dry.sink.clone()).run(&spec(), &CancelToken::new()).unwrap();
    let at = dry.seq().iter().position(|s| s == "change_recorded:one").unwrap();
    let h = harness(Some(at + 1));
    engine(&h, repo.clone(), Arc::new(Recording::default()), h.sink.clone()).run(&spec(), &CancelToken::new()).unwrap_err();
    assert!(h.seq().iter().any(|s| s == "change_recorded:one"));
    let (result, new) = resume(&h, repo, Arc::new(Recording::default()));
    result.unwrap();
    assert!(notes(&new).iter().all(|(_, m)| !m.contains("workspace's own")), "{:?}", notes(&new));
}

#[test]
fn a_workspace_head_that_does_not_descend_from_the_logs_is_left_alone_with_a_note_that_says_so() {
    let (h, repo) = run_that_missed_its_change_record();
    // The repository is moved somewhere that is not ahead of the log's head: a new root.
    git(repo.path(), &["checkout", "-q", "--orphan", "elsewhere"]);
    git(repo.path(), &["commit", "-q", "-m", "unrelated"]);
    let checker = Arc::new(Recording::default());
    let (result, new) = resume(&h, repo.clone(), checker.clone());
    result.unwrap();
    let said: Vec<(Level, String)> = notes(&new).into_iter().filter(|(_, m)| m.contains("workspace's own")).collect();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].1.contains("does not descend"), "{}", said[0].1);
    let seen = checker.seen.lock().unwrap().clone();
    assert!(seen.iter().filter(|(name, _)| name == "c-two").all(|(_, base)| base.as_deref() == Some(repo.base.as_str())), "the log's head stands: {seen:?}");
}

#[test]
fn review_md_after_resume_reads_the_logged_base() {
    let repo = Repo::new();
    // The base commit has REVIEW.md "rules A"; the workspace branch has since changed it to "rules B".
    let base = {
        std::fs::write(repo.path().join("REVIEW.md"), "rules A").unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "rules"]);
        git(repo.path(), &["rev-parse", "HEAD"])
    };
    let repo = Arc::new(Repo { dir: Arc::try_unwrap(repo).ok().expect("one owner").dir, base: base.clone(), made: AtomicUsize::new(0) });
    std::fs::write(repo.path().join("REVIEW.md"), "rules B").unwrap();
    git(repo.path(), &["commit", "-q", "-am", "work changes the rules"]);

    let spec = build_and_review();
    let dry = harness(None);
    engine(&dry, Repo::new(), Arc::new(Recording::default()), dry.sink.clone()).run(&spec, &CancelToken::new()).unwrap();
    let at = dry.seq().iter().position(|s| s == "phase_finished:build").expect("the dry run has the event");
    let h = harness(Some(at + 1));
    engine(&h, repo.clone(), Arc::new(Recording::default()), h.sink.clone()).run(&spec, &CancelToken::new()).unwrap_err();
    assert!(h.worker.requests_for("review").is_empty(), "the first run died before the review");

    let (result, _) = resume(&h, repo, Arc::new(Recording::default()));
    result.unwrap();
    let reviews = h.worker.requests_for("review");
    assert!(!reviews.is_empty(), "the resumed run reviews");
    for r in reviews {
        assert!(r.prompt.contains("rules A"), "{}", r.prompt);
        assert!(!r.prompt.contains("rules B"), "{}", r.prompt);
    }
}

#[test]
fn a_workspace_that_is_not_a_repository_is_not_asked() {
    // The fake workspaces of every other test are plain folders: nothing is read, nothing is noted.
    let (result, new) = {
        let dry = Harness::build(None, None, true);
        dry.run(&mission(vec![work("a", &[]), work("b", &["a"])]));
        let at = dry.seq().iter().position(|s| s == "phase_finished:a").unwrap();
        let died = Harness::build(Some(at + 1), None, true);
        died.run_with(&mission(vec![work("a", &[]), work("b", &["a"])]), &CancelToken::new()).unwrap_err();
        let old = died.events();
        let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
        let result = died.engine(sink.clone()).resume(&old, sink.clone(), died.dir.path().join("events.jsonl"), &CancelToken::new());
        let all = sink.events.lock().unwrap().clone();
        (result, all[old.len()..].to_vec())
    };
    result.unwrap();
    assert!(notes(&new).iter().all(|(_, m)| !m.contains("workspace's own")), "{:?}", notes(&new));
}
