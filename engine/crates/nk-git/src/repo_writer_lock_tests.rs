//! One repository, one writer at a time, across processes. Each test below names the
//! rule it proves. The other process is this same test program, asked for one function: the
//! `child_*` tests do nothing unless the variables that start them are set.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::fs;
use std::io::{BufRead, BufReader};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git starts");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn scratch_repo(parent: &Path) -> PathBuf {
    let repo = parent.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    repo
}

fn spec(repo: &Path) -> MissionSpec {
    MissionSpec { title: "t".into(), repo: Some(repo.to_path_buf()), base: None, allow_unchecked: true, phases: Vec::new() }
}

/// This test program, asked for one of the helper functions below, with `vars` in its environment.
fn child(function: &str, vars: &[(&str, &Path)]) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &format!("repo_writer_lock_tests::{function}"), "--nocapture", "--test-threads=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (name, value) in vars {
        command.env(name, value);
    }
    command
}

/// What a child printed after `marker` on the line that has it (the test harness puts its own
/// words before what a test prints, on the same line).
fn said(output: &str, marker: &str) -> Option<String> {
    output.lines().find_map(|line| line.split_once(marker).map(|(_, rest)| rest.trim().to_string()))
}

/// Helper, not a test: prepares one workspace in the repository named in its environment, and says
/// `made <branch>` or `failed <fault>`.
#[test]
fn child_prepare() {
    let (Some(repo), Some(worktrees), Some(run)) =
        (std::env::var_os("NK_W36_REPO"), std::env::var_os("NK_W36_WORKTREES"), std::env::var_os("NK_W36_RUN"))
    else {
        return;
    };
    let run = RunId::from(run.to_str().unwrap());
    // Says it is about to ask, so that a test can tell when this process is on its way to the lock.
    println!("started");
    match GitWorkspaces::new(PathBuf::from(worktrees)).prepare(&run, &spec(Path::new(&repo))) {
        Ok(workspace) => println!("made {}", workspace.branch),
        Err(fault) => println!("failed {fault}"),
    }
}

/// Helper, not a test: takes the repository's lock, says `held <pid>`, and holds it for a minute.
#[test]
fn child_hold() {
    let Some(repo) = std::env::var_os("NK_W36_REPO") else { return };
    let _held = lock_repository(Path::new(&repo), Duration::from_secs(5)).unwrap();
    println!("held {}", std::process::id());
    std::thread::sleep(Duration::from_secs(60));
}

/// Reads lines from a child until one has `word` in it (the harness's own lines come first), and gives up after 30 seconds.
fn read_until(reader: &mut BufReader<std::process::ChildStdout>, word: &str) {
    let began = Instant::now();
    let mut line = String::new();
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0 && began.elapsed() < Duration::from_secs(30), "the child never said `{word}`");
        if line.contains(word) {
            return;
        }
    }
}

/// The holder process. It is killed when this is dropped, whatever a test's assertions did before that, so that a failed
/// assertion never leaves a process sleeping for a minute behind it.
struct HolderGuard(std::process::Child);

impl std::ops::Deref for HolderGuard {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for HolderGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for HolderGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the holder and waits until it says it holds the lock. The guard it gives kills it when dropped.
#[allow(clippy::zombie_processes)]
fn start_holder(repo: &Path) -> (HolderGuard, u32) {
    let mut holder = child("child_hold", &[("NK_W36_REPO", repo)]).spawn().unwrap();
    let mut lines = BufReader::new(holder.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        if lines.read_line(&mut line).unwrap() == 0 {
            let _ = holder.wait();
            panic!("the holder ended before it held the lock");
        }
        if let Some(pid) = said(&line, "held ") {
            let pid = pid.parse().unwrap();
            // Keep the pipe open and drained so the holder never blocks on a full pipe.
            std::thread::spawn(move || for _ in lines.lines() {});
            return (HolderGuard(holder), pid);
        }
    }
}

#[test]
fn two_processes_prepare_workspaces_of_one_repository_at_once_and_both_succeed_with_distinct_branches() {
    let tmp = TempDir::new().unwrap();
    let repo = scratch_repo(tmp.path());
    let worktrees = tmp.path().join("worktrees");
    let runs = ["run_w36_a", "run_w36_b", "run_w36_c"];
    let children: Vec<_> = runs
        .iter()
        .map(|run| {
            child("child_prepare", &[("NK_W36_REPO", &repo), ("NK_W36_WORKTREES", &worktrees), ("NK_W36_RUN", Path::new(run))])
                .spawn()
                .unwrap()
        })
        .collect();
    let mut branches = Vec::new();
    for child in children {
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let branch = said(&text, "made ").unwrap_or_else(|| panic!("a process failed to prepare: {text}"));
        branches.push(branch);
    }
    branches.sort();
    branches.dedup();
    assert_eq!(branches.len(), 3, "three distinct branches: {branches:?}");
    for run in runs {
        assert!(worktrees.join(run).join("a.txt").exists(), "{run} has its workspace");
    }
}

/// With the repository's lock held, other processes that prepare workspaces of it wait and make nothing; when it is let go they
/// all succeed, each with a branch of its own. This is the test of the lock itself: git keeps two prepares apart well enough that
/// "they both succeed" proves little, but "nobody gets past a held lock" fails the moment the lock is taken out of `prepare`.
#[test]
fn prepares_in_other_processes_wait_behind_a_held_lock_and_all_succeed_when_it_is_let_go() {
    let tmp = TempDir::new().unwrap();
    let repo = scratch_repo(tmp.path());
    let worktrees = tmp.path().join("worktrees");
    let held = lock_repository(&repo, Duration::from_secs(5)).unwrap();
    let runs = ["run_w36_x", "run_w36_y"];
    let mut children: Vec<_> = runs
        .iter()
        .map(|run| {
            child("child_prepare", &[("NK_W36_REPO", &repo), ("NK_W36_WORKTREES", &worktrees), ("NK_W36_RUN", Path::new(run))])
                .spawn()
                .unwrap()
        })
        .collect();
    // Each says it is about to prepare. Then there is time for a prepare that is not held to finish (it takes a tenth of a second).
    let mut readers: Vec<_> = children.iter_mut().map(|c| BufReader::new(c.stdout.take().unwrap())).collect();
    for reader in &mut readers {
        read_until(reader, "started");
    }
    std::thread::sleep(Duration::from_millis(1500));
    for run in runs {
        assert!(!worktrees.join(run).exists(), "{run} was made while another process held the repository's lock");
    }
    drop(held);
    let mut branches = Vec::new();
    for (mut child, mut reader) in children.into_iter().zip(readers) {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut reader, &mut text).unwrap();
        let _ = child.wait();
        branches.push(said(&text, "made ").unwrap_or_else(|| panic!("a process failed to prepare once the lock was let go: {text}")));
    }
    branches.sort();
    branches.dedup();
    assert_eq!(branches.len(), 2, "two distinct branches: {branches:?}");
}

#[test]
fn a_slow_fetch_is_done_before_the_lock_so_a_second_prepare_does_not_fault_while_the_first_one_fetches() {
    // A remote whose fetch takes four seconds (an ssh remote whose "ssh" is a command that sleeps and then fails; the rest of the
    // words git adds to it are a comment): while the first prepare is in that fetch the repository's lock is free, so another taker
    // has it at once.
    let tmp = TempDir::new().unwrap();
    let repo = scratch_repo(tmp.path());
    git(&repo, &["remote", "add", "origin", "ssh://nowhere.invalid/repo.git"]);
    let worktrees = tmp.path().join("worktrees");
    let mut first = child("child_prepare", &[("NK_W36_REPO", &repo), ("NK_W36_WORKTREES", &worktrees), ("NK_W36_RUN", Path::new("run_w36_slow"))]);
    first.env("GIT_SSH_COMMAND", "sleep 4; exit 255 #");
    let mut first = first.spawn().unwrap();
    let mut reader = BufReader::new(first.stdout.take().unwrap());
    read_until(&mut reader, "started");
    // The fetch is on its way and takes four seconds; the lock is free the whole time.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(first.try_wait().unwrap().is_none(), "the first prepare is still in its slow fetch");
    let took = lock_repository(&repo, Duration::from_millis(300));
    assert!(took.is_ok(), "the first prepare is fetching, not holding the repository's lock: {took:?}");
    drop(took);
    let mut text = String::new();
    std::io::Read::read_to_string(&mut reader, &mut text).unwrap();
    let _ = first.wait();
    assert!(said(&text, "made ").is_some(), "the fetch failed or finished and the workspace was made all the same: {text}");
}

#[test]
fn a_holder_in_another_process_makes_prepare_wait_then_fault_at_the_limit_naming_the_holder() {
    let tmp = TempDir::new().unwrap();
    let repo = scratch_repo(tmp.path());
    let (mut holder, pid) = start_holder(&repo);
    let ws = GitWorkspaces::new(tmp.path().join("worktrees")).with_lock_wait(Duration::from_millis(400));
    let started = Instant::now();
    let fault = ws.prepare(&RunId::from("run_w36_wait"), &spec(&repo)).unwrap_err();
    let waited = started.elapsed();
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(waited >= Duration::from_millis(400), "it waited for the limit: {waited:?}");
    assert!(waited < Duration::from_secs(20), "and did not hang: {waited:?}");
    assert!(fault.message.contains(&format!("process {pid}")), "the fault names the holder's pid {pid}: {}", fault.message);
    assert!(!tmp.path().join("worktrees/run_w36_wait").exists(), "nothing was made");
}

#[test]
fn a_holder_killed_with_sigkill_frees_the_lock() {
    let tmp = TempDir::new().unwrap();
    let repo = scratch_repo(tmp.path());
    let (mut holder, _pid) = start_holder(&repo);
    assert!(lock_repository(&repo, Duration::from_millis(100)).is_err(), "the holder has it");
    holder.kill().unwrap(); // SIGKILL
    let _ = holder.wait();
    let ws = GitWorkspaces::new(tmp.path().join("worktrees")).with_lock_wait(Duration::from_secs(10));
    let made = ws.prepare(&RunId::from("run_w36_after"), &spec(&repo));
    assert!(made.is_ok(), "the dead holder's lock is free: {made:?}");
}

#[test]
fn the_lock_file_is_in_the_common_git_folder_also_for_a_worktree() {
    let tmp = TempDir::new().unwrap();
    let repo = scratch_repo(tmp.path());
    let linked = tmp.path().join("linked");
    git(&repo, &["worktree", "add", "-q", "-b", "other", linked.to_str().unwrap()]);
    let want = repo.join(".git").canonicalize().unwrap().join("nk.lock");

    let from_repo = lock_repository(&repo, Duration::from_secs(1)).unwrap();
    assert_eq!(from_repo.path().canonicalize().unwrap(), want, "the main folder's lock file");
    // The same file, asked of the linked worktree: so one lock covers both.
    assert!(lock_repository(&linked, Duration::from_millis(100)).is_err(), "the worktree names the same lock");
    drop(from_repo);
    let from_linked = lock_repository(&linked, Duration::from_secs(1)).unwrap();
    assert_eq!(from_linked.path().canonicalize().unwrap(), want, "a linked worktree locks the main repository's file");
    assert!(!linked.join(".git").is_dir(), "and no lock file was made in the worktree");
}

#[test]
fn release_and_a_branch_delete_wait_for_the_lock_and_fault_naming_the_holder() {
    let tmp = TempDir::new().unwrap();
    let repo = scratch_repo(tmp.path());
    let ws = GitWorkspaces::new(tmp.path().join("worktrees")).with_lock_wait(Duration::from_millis(300));
    let made = ws.prepare(&RunId::from("run_w36_rel"), &spec(&repo)).unwrap();
    git(&repo, &["branch", "nk/run_w36_gone"]);
    let (mut holder, pid) = start_holder(&repo);
    let release = ws.release(&made, false).unwrap_err();
    let delete = delete_run_branch_waiting(&repo, &RunId::from("run_w36_gone"), true, Duration::from_millis(300)).unwrap_err();
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(release.message.contains(&format!("process {pid}")), "{}", release.message);
    assert!(delete.message.contains(&format!("process {pid}")), "{}", delete.message);
    assert!(made.path.exists(), "the workspace stayed");
    assert!(!git(&repo, &["branch", "--list", "nk/run_w36_gone"]).is_empty(), "the branch stayed");
    // With the holder gone both go through.
    ws.release(&made, false).unwrap();
    assert!(delete_run_branch(&repo, &RunId::from("run_w36_gone"), true).unwrap());
}
