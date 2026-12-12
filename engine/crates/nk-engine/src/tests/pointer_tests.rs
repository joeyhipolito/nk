//! What the fresh review of round 1 found, in the engine. A resumed run whose workspace's git pointer was
//! rewritten is refused before any git runs in the planted repository (W1); the refusal has one name in `nk-git` and here, and a
//! real one from `nk-git` is recognised (W7c); the refusal from the clean-up after the checks ends the phase (W7b); a verdict
//! folder that is a link is never followed (N5).
//!
//! The workspaces here are real (`nk-git`'s), over real repositories in temporary folders; the worker, the checker and the log
//! are the harness's fakes.

use super::*;
use nk_git::GitWorkspaces;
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

/// Real workspaces whose `release` does nothing, so that a run cut short (as a killed process is) leaves its workspace where it
/// was, as it would be left in life. Everything else is `nk-git`'s own.
struct Kept(Arc<GitWorkspaces>);

impl Workspaces for Kept {
    fn prepare(&self, run: &RunId, spec: &MissionSpec) -> Outcome<Workspace> {
        self.0.prepare(run, spec)
    }
    fn record(&self, workspace: &Workspace, message: &str) -> Outcome<Option<Change>> {
        self.0.record(workspace, message)
    }
    fn release(&self, _: &Workspace, _: bool) -> Outcome<()> {
        Ok(())
    }
    fn discard_changes(&self, workspace: &Workspace) -> Outcome<bool> {
        self.0.discard_changes(workspace)
    }
    fn tracked_changed(&self, workspace: &Workspace) -> Outcome<bool> {
        self.0.tracked_changed(workspace)
    }
}

/// A repository with one commit, and the real workspaces made in a folder beside it.
struct Real {
    tmp: tempfile::TempDir,
    repo: PathBuf,
    ws: Arc<GitWorkspaces>,
}

fn real() -> Real {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let ws = Arc::new(GitWorkspaces::new(tmp.path().join("worktrees")));
    Real { tmp, repo, ws }
}

fn spec_in(repo: &Path) -> MissionSpec {
    let mut one = work("one", &[]);
    one.checks = vec![check("c-one")];
    let mut two = work("two", &["one"]);
    two.checks = vec![check("c-two")];
    MissionSpec { repo: Some(repo.to_path_buf()), ..mission(vec![one, two]) }
}

fn engine_over(h: &Harness, workspaces: Arc<dyn Workspaces>, sink: Arc<dyn EventSink>) -> Engine {
    let log = h.dir.path().join("events.jsonl");
    Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces,
        checker: h.checker.clone(),
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    })
}

/// A repository the worker made whose config makes git run a command (the marker) when it has to fetch an object it does not
/// have: it says it is a partial clone, and its promisor remote is a transport that starts a program.
fn planted_repository(dir: &Path, marker: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    std::fs::write(dir.join("other.txt"), "not the run's\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "planted"]);
    // Set last, so that building it runs nothing.
    git(dir, &["config", "core.repositoryformatversion", "1"]);
    git(dir, &["config", "extensions.partialClone", "origin"]);
    git(dir, &["config", "remote.origin.promisor", "true"]);
    git(dir, &["config", "remote.origin.url", &format!("ext::sh -c 'touch {}' %G", marker.display())]);
    git(dir, &["config", "protocol.ext.allow", "always"]);
    dir.join(".git")
}

/// A run over real workspaces cut right after phase one finished, as a killed process leaves it: the run's log (in the harness)
/// and the workspace, still there.
fn run_cut_after_phase_one() -> (Harness, Real, Arc<dyn Workspaces>) {
    let dry = Harness::build(None, None, true);
    let dry_real = real();
    engine_over(&dry, Arc::new(Kept(dry_real.ws.clone())), dry.sink.clone()).run(&spec_in(&dry_real.repo), &CancelToken::new()).unwrap();
    let at = dry.seq().iter().position(|s| s == "phase_finished:one").expect("the dry run finishes phase one");

    let h = Harness::build(Some(at + 1), None, true);
    let r = real();
    let workspaces: Arc<dyn Workspaces> = Arc::new(Kept(r.ws.clone()));
    let died = engine_over(&h, workspaces.clone(), h.sink.clone()).run(&spec_in(&r.repo), &CancelToken::new()).unwrap_err();
    assert_eq!(died, Fault::io("disk full"));
    (h, r, workspaces)
}

fn resume(h: &Harness, workspaces: Arc<dyn Workspaces>) -> (Outcome<RunSummary>, Vec<Event>) {
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let result = engine_over(h, workspaces, sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    let all = sink.events.lock().unwrap().clone();
    (result, all[old.len()..].to_vec())
}

fn workspace_of(events: &[Event]) -> PathBuf {
    events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::WorkspaceReady { path, .. } => Some(path.clone()),
            _ => None,
        })
        .expect("the run made a workspace")
}

/// Review W1: a resumed run asks the workspace where it is before any phase; with the pointer rewritten it must not ask the
/// repository the pointer names (a partial clone's missing object would be fetched through a command the worker chose).
#[test]
fn a_resume_whose_workspace_pointer_was_rewritten_is_refused_before_any_git_runs_in_the_planted_repository() {
    let (h, r, workspaces) = run_cut_after_phase_one();
    let marker = r.tmp.path().join("MARK-lazy-fetch");
    let planted = planted_repository(&r.tmp.path().join("planted"), &marker);
    let ws_path = workspace_of(&h.events());
    std::fs::write(ws_path.join(".git"), format!("gitdir: {}\n", planted.display())).unwrap();

    let (result, new) = resume(&h, workspaces);
    let summary = result.unwrap();
    assert!(!marker.exists(), "git fetched a missing object through the planted repository's transport and ran the worker's command");
    match summary.outcome {
        RunOutcome::Failed { phase: None, why: FailReason::Internal { detail } } => {
            assert!(detail.contains(nk_git::POINTER_CHANGED), "{detail}");
        }
        other => panic!("the resumed run was not refused: {other:?}"),
    }
    let labels: Vec<String> = new.iter().map(label).collect();
    assert!(!labels.iter().any(|l| l.starts_with("phase_started") || l.starts_with("attempt_started")), "a phase started on a refused workspace: {labels:?}");
    assert_eq!(labels.last().map(String::as_str), Some("run_finished"), "{labels:?}");
}

#[test]
fn a_resume_whose_workspace_pointer_is_as_it_was_carries_on() {
    let (h, _r, workspaces) = run_cut_after_phase_one();
    let (result, _) = resume(&h, workspaces);
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
}

/// Review W7c: the refusal `nk-git` really gives is the one the engine takes for a changed pointer, and an ordinary record
/// failure is not.
#[test]
fn the_refusal_nk_git_gives_is_the_one_the_engine_does_not_retry() {
    let r = real();
    let ws = r.ws.prepare(&RunId::new(1_700_000_000_000, 5), &spec_in(&r.repo)).unwrap();
    let forged = r.tmp.path().join("forged");
    std::fs::create_dir_all(&forged).unwrap();
    std::fs::write(ws.path.join(".git"), format!("gitdir: {}\n", forged.display())).unwrap();
    let fault = r.ws.record(&ws, "attempt 1").unwrap_err();
    assert!(crate::run::pointer_refused(&fault.message), "the engine does not know nk-git's refusal: {fault}");
    assert!(fault.message.starts_with(nk_git::POINTER_CHANGED), "{fault}");

    // A nested repository is refused by `record` too, but it is an ordinary failure: the worker may take it out and go on.
    let r = real();
    let ws = r.ws.prepare(&RunId::new(1_700_000_000_000, 6), &spec_in(&r.repo)).unwrap();
    let sub = ws.path.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    std::fs::write(sub.join("f.txt"), "x\n").unwrap();
    git(&sub, &["add", "-A"]);
    git(&sub, &["commit", "-q", "-m", "sub"]);
    let fault = r.ws.record(&ws, "attempt 1").unwrap_err();
    assert!(fault.message.contains("nested git repository"), "{fault}");
    assert!(!crate::run::pointer_refused(&fault.message), "{fault}");
}

/// Review W7b: the refusal from the clean-up after the checks (a worker's tests rewrote the pointer) ends the phase on the
/// first attempt, whatever the attempt did, and is not tried again.
#[test]
fn a_changed_pointer_found_when_the_checks_leftovers_are_thrown_away_ends_the_phase_and_is_not_retried() {
    let h = Harness::new();
    let refusal = format!("{}; nothing was changed (.git was rewritten)", nk_git::POINTER_CHANGED);
    h.script_discards(vec![Err(Fault::invalid(refusal.clone()))]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Internal { detail: refusal } });
    assert_eq!(h.worker.requests_for("build").len(), 1, "a second attempt ran on a refused workspace");
    assert_eq!(summary.attempts, 1);

    // Any other failure to throw the leftovers away is retried, as it was.
    let h = Harness::new();
    h.script_discards(vec![Err(Fault::io("git broke")), Ok(false)]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(summary.attempts, 2);
}

/// The folder `nk-git` keeps its record of `workspace` in, beside the worktrees folder (see `nk_git`'s `pointer::sidecar`).
fn record_file_of(workspace: &Path) -> PathBuf {
    let name = workspace.file_name().expect("a workspace has a name");
    workspace.parent().expect("a workspace has a folder").with_file_name("worktrees.pointers").join(name)
}

/// A resumed run whose workspace nk has no record of is refused, whatever its `.git`
/// says: not adopted because it has the shape of a linked worktree, and nothing run in the repository `.git` names.
#[test]
fn a_resume_whose_workspace_has_no_record_is_refused_and_no_git_runs_in_the_planted_repository() {
    for plant in [false, true] {
        let (h, r, workspaces) = run_cut_after_phase_one();
        let marker = r.tmp.path().join("MARK-lazy-fetch");
        let ws_path = workspace_of(&h.events());
        // Made before nk recorded pointers: the record is not there.
        std::fs::remove_file(record_file_of(&ws_path)).expect("the run made a record");
        if plant {
            // And the worker has pointed `.git` at a repository of its own.
            let planted = planted_repository(&r.tmp.path().join("planted"), &marker);
            std::fs::write(ws_path.join(".git"), format!("gitdir: {}\n", planted.display())).unwrap();
        }

        let (result, new) = resume(&h, workspaces);
        let summary = result.unwrap();
        assert!(!marker.exists(), "plant={plant}: git ran in the planted repository");
        match summary.outcome {
            RunOutcome::Failed { phase: None, why: FailReason::Internal { detail } } => {
                assert!(detail.contains(nk_git::POINTER_NO_RECORD), "plant={plant}: {detail}");
                assert!(detail.contains("start the run again"), "plant={plant}: {detail}");
            }
            other => panic!("plant={plant}: the resumed run was not refused: {other:?}"),
        }
        let labels: Vec<String> = new.iter().map(label).collect();
        assert!(!labels.iter().any(|l| l.starts_with("phase_started") || l.starts_with("attempt_started")), "plant={plant}: a phase started on a refused workspace: {labels:?}");
        assert_eq!(labels.last().map(String::as_str), Some("run_finished"), "{labels:?}");
    }
}

/// The refusal for a workspace with no record is one the engine does not retry, in a phase as in a resume.
#[test]
fn the_refusal_for_a_workspace_with_no_record_is_not_retried() {
    assert!(crate::run::pointer_refused(nk_git::POINTER_NO_RECORD));
    assert!(crate::run::pointer_refused(&format!("{}; nothing was changed (.git was rewritten)", nk_git::POINTER_CHANGED)));
    assert!(!crate::run::pointer_refused("git add failed: no space left on device"));

    let h = Harness::new();
    h.script_discards(vec![Err(Fault::invalid(nk_git::POINTER_NO_RECORD))]);
    let summary = h.run(&mission(vec![work("build", &[])]));
    assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("build".into()), why: FailReason::Internal { detail: nk_git::POINTER_NO_RECORD.to_string() } });
    assert_eq!(h.worker.requests_for("build").len(), 1, "a second attempt ran on a refused workspace");
}

/// Review N5: `clear_verdict` never follows a `.nk` that is a link, and never makes the folder.
#[test]
fn clearing_a_verdict_never_follows_a_link_and_never_makes_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(".nk/review.json");
    // Nothing there: nothing to clear, and nothing made.
    assert!(crate::run::clear_verdict(&file).is_ok());
    assert!(!dir.path().join(".nk").exists());
    // A plain folder with a file in it: the file goes.
    std::fs::create_dir_all(dir.path().join(".nk")).unwrap();
    std::fs::write(&file, "{}").unwrap();
    assert!(crate::run::clear_verdict(&file).is_ok());
    assert!(!file.exists());
    // A link: refused, and the file it leads to stays.
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("review.json"), "precious").unwrap();
    std::fs::remove_dir(dir.path().join(".nk")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dir.path().join(".nk")).unwrap();
    let why = crate::run::clear_verdict(&file).unwrap_err();
    assert!(why.contains("is a link"), "{why}");
    assert_eq!(std::fs::read_to_string(elsewhere.path().join("review.json")).unwrap(), "precious");
}
