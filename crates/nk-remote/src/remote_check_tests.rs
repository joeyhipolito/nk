//! A check can run on a machine that is not this Mac. Every test uses the stand-in tool (`testing`), which behaves as the real
//! tool was measured to (`exec` runs one cell at a time and its exit code says nothing about the cell; `ssh` is refused; `upload`
//! makes no folder) and keeps "the machine" in a folder of the test's own, really running the commands it is given, so a check's
//! verdict is real. No test calls the real `colab` tool. Waits are short and nothing is left running.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::testing::{calls, write_stand_in};
use crate::{Count, Counts, IdleStop, Limits, Remote, RemoteChecker, RemoteSettings, Repos, State, StopOutcome};
use nk_check::ProcessChecker;
use nk_core::{CancelToken, CheckResult, CheckSpec, Checker, Fault, FaultKind, Level, Outcome};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Everything a test needs: a stand-in tool, a repository and a workspace for it, settings that point at them, and a checker.
struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    world: PathBuf,
    repo: PathBuf,
    ws: PathBuf,
    state: PathBuf,
    repos: Repos,
    checker: RemoteChecker,
}

impl Drop for World {
    fn drop(&mut self) {
        crate::testing::assert_no_ssh(&self.world);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).current_dir(dir).output().map(|o| o.status.success()).unwrap_or(false);
    assert!(ok, "git {args:?} in {}", dir.display());
}

fn quick() -> Limits {
    Limits {
        quick: Duration::from_secs(10),
        make: Duration::from_secs(20),
        upload_workspace: Duration::from_secs(30),
        upload_extra: Duration::from_secs(30),
        stop: Duration::from_secs(20),
        end: Duration::from_secs(15),
        prepare: Duration::from_secs(20),
        setup: Duration::from_secs(30),
        cell: Duration::from_secs(20),
        cell_idle: 30,
        job_grace: Duration::from_secs(10),
        result_poll: Duration::from_secs(2),
        lock_wait: Duration::from_secs(3),
        pause: Duration::from_secs(300),
        balance_every: Duration::from_secs(600),
    }
}

impl World {
    /// A world whose one listed repository sends every command that holds `#remote`, with `rule` as more of its JSON (for example
    /// `"setup": ["..."]`), and top-level settings `top` as more JSON (for example `"min_balance_units": 50`).
    fn new(rule: &str, top: &str) -> World {
        World::with_setup(rule, top, &|_, _| {})
    }

    /// [`World::new`], with `setup` called (with the repository's folder and the workspace's) once both exist and the workspace has its
    /// first commit, before the settings are read (a settings file that names `send_also` is checked against git in the repository).
    fn with_setup(rule: &str, top: &str, setup: &dyn Fn(&Path, &Path)) -> World {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let (program, world) = write_stand_in(&root.join("tool")).unwrap();
        let repo = root.join("repo");
        let ws = root.join("ws");
        for dir in [&repo, &ws, &root.join("cfg")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join("tracked.txt"), "tracked\n").unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "one"]);
        setup(&repo, &ws);
        let text = format!(
            r##"{{"program": "{}", "remote_root": "{}", "machine": "nk-test"{top}, "repositories": [{{"repo": "{}", "send_when": ["#remote"]{rule}}}]}}"##,
            program.display(),
            root.join("machine-root").display(),
            repo.display()
        );
        let source = root.join("cfg").join("remote.json");
        std::fs::write(&source, &text).unwrap();
        let settings = RemoteSettings::parse(&text, &source).unwrap_or_else(|e| panic!("{}: {text}", e.message));
        let state = settings.state_dir();
        let repos = Repos::default();
        repos.note(&ws, &repo);
        let remote = Remote::new(Arc::new(settings)).with_limits(quick());
        let checker = RemoteChecker::new(ProcessChecker::new(), remote, repos.clone());
        World { _tmp: tmp, root, world, repo, ws, state, repos, checker }
    }

    fn plain() -> World {
        World::new("", "")
    }

    /// The stand-in's call log is looked at for `ssh` anywhere among the arguments when the world is dropped (the test that calls it
    /// on purpose clears the log first).
    fn forget_calls(&self) {
        let _ = std::fs::remove_file(self.world.join("calls.log"));
    }

    /// The same world with other limits.
    fn with(&self, limits: Limits) -> RemoteChecker {
        RemoteChecker::new(ProcessChecker::new(), self.checker.remote().clone().with_limits(limits), self.repos.clone())
    }

    fn check(&self, command: &str, secs: u64) -> CheckSpec {
        CheckSpec { name: "t".into(), argv: ["bash", "-o", "pipefail", "-c", command].iter().map(|s| s.to_string()).collect(), timeout_secs: secs }
    }

    /// Runs a command as a check of the world's workspace.
    fn run(&self, command: &str) -> CheckResult {
        self.try_run(command, 60, &CancelToken::new()).unwrap_or_else(|f| panic!("{f}"))
    }

    fn try_run(&self, command: &str, secs: u64, cancel: &CancelToken) -> Outcome<CheckResult> {
        self.checker.run_with(&self.check(command, secs), &self.ws, cancel, &[], &|_, _, _| Ok(()))
    }

    fn calls(&self) -> Vec<String> {
        calls(&self.world)
    }

    fn count(&self, sub: &str) -> usize {
        self.calls().iter().filter(|c| c.as_str() == sub).count()
    }

    fn counts(&self) -> Counts {
        State::new(&self.state).all_counts().into_iter().next().map(|(_, c)| c).unwrap_or_default()
    }

    fn machine_up(&self) -> bool {
        self.world.join("machines").join("nk-test").exists()
    }

    /// How long each cell ran for, in seconds, as the stand-in measured it.
    fn cell_seconds(&self) -> Vec<f64> {
        let text = std::fs::read_to_string(self.world.join("cells.log")).unwrap_or_default();
        text.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter_map(|v| v["seconds"].as_f64()).collect()
    }

    /// A command that leaves a line in `<world>/ran-there.log` when, and only when, it runs on "the machine".
    fn there_marker(&self) -> String {
        format!("if [ \"$MACHINE_OWN\" = yes ]; then echo x >> {}/ran-there.log; fi", self.world.display())
    }

    fn ran_there(&self) -> usize {
        std::fs::read_to_string(self.world.join("ran-there.log")).map(|t| t.lines().count()).unwrap_or(0)
    }
}

fn notes_text(result: &CheckResult) -> String {
    result.notes.iter().map(|(level, text)| format!("{level:?}: {text}")).collect::<Vec<_>>().join("\n")
}

/// True once no process with this id exists, waiting a little.
fn gone(pid: &str) -> bool {
    for _ in 0..200 {
        let alive = Command::new("kill").args(["-0", pid.trim()]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        if !alive {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

fn wait_for_file(path: &Path) -> String {
    for _ in 0..400 {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.trim().is_empty()
        {
            return text;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("{} never appeared", path.display());
}

// ---------------------------------------------------------------------------------------------------- which checks go

/// Rule 2 and rule 8: a check that matches runs on the machine and says so; a command with a never text, one with no send text, and one of
/// another repository run here, make no call, and carry no place.
#[test]
fn a_matching_check_runs_on_the_machine_and_the_others_run_here_with_no_call() {
    let w = World::new(r#", "never_when": ["--local-only"]"#, "");
    let there = w.run("echo hello-from-there #remote");
    assert!(there.passed && there.place.as_deref() == Some("nk-test"), "{there:?}");
    assert!(there.output_tail.contains("hello-from-there"));
    assert!(there.notes.iter().any(|(level, text)| *level == Level::Info && text.starts_with("sent ")), "{}", notes_text(&there));
    let after = w.calls().len();
    assert!(after > 0);

    for command in ["echo here-1 #remote --local-only", "echo here-2", "echo here-3 && git status #remote", "echo here-4 $NK_BASE #remote"] {
        let here = w.run(command);
        assert!(here.passed && here.place.is_none() && here.notes.is_empty(), "{command}: {here:?}");
    }
    // A check of another repository.
    let other = w.root.join("other-ws");
    std::fs::create_dir_all(&other).unwrap();
    w.repos.note(&other, &w.root.join("some-other-repo"));
    let here = w.checker.run_with(&w.check("echo x #remote", 30), &other, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(here.passed && here.place.is_none());
    // A command that is not `bash -o pipefail -c` (an eval's `sh -c`) is never sent.
    let sh = CheckSpec { name: "s".into(), argv: vec!["sh".into(), "-c".into(), "echo x #remote".into()], timeout_secs: 30 };
    let here = w.checker.run_with(&sh, &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(here.passed && here.place.is_none());
    assert_eq!(w.calls().len(), after, "the checks that run here make no call");
}

/// N6: a workspace nobody noted is for no repository, even when its own `.git` says it is a copy of a listed one: it runs here.
#[test]
fn a_workspace_nobody_noted_runs_here_whatever_its_own_git_folder_says() {
    let w = World::plain();
    let unnoted = w.root.join("unnoted");
    std::fs::create_dir_all(&unnoted).unwrap();
    git(&unnoted, &["init", "-q"]);
    // (This one has no link to the listed repository at all; `an_unnoted_worktree_of_a_listed_repository_runs_here` is the test of the lookup.)
    std::fs::write(unnoted.join("tracked.txt"), "x").unwrap();
    let here = w.checker.run_with(&w.check("echo unnoted #remote", 30), &unnoted, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(here.passed && here.place.is_none() && here.notes.is_empty(), "{here:?}");
    assert!(w.calls().is_empty(), "no call for a workspace that is for no repository");
}

/// Rule 10 (a check there takes no room here): a test holds this Mac's room the whole time and the check still runs on the machine.
#[test]
fn a_check_on_the_machine_runs_while_a_test_holds_this_macs_room_the_whole_time() {
    let tmp = tempfile::tempdir().unwrap();
    let room = nk_room::Room::at(tmp.path().join("room")).with_wait_limit(Duration::from_secs(3));
    let held = room.acquire("the test", &CancelToken::new()).unwrap();
    assert!(held.holds_a_slot(), "the test holds the one slot");
    let w = World::plain();
    let checker = RemoteChecker::new(ProcessChecker::new().with_room(room), w.checker.remote().clone(), w.repos.clone());
    let began = Instant::now();
    let result = checker.run_with(&w.check("sleep 0.1; echo in-the-room #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(result.passed && result.place.is_some(), "{result:?}");
    assert!(began.elapsed() < Duration::from_secs(3), "it did not wait for the room: {:?}", began.elapsed());
    assert!(nk_room::take_wait_notes().is_empty(), "and it left no note about the room");
    drop(held);
}

// ---------------------------------------------------------------------------------------------------- the tool as it is

/// R2-1, R2-3, R2-6: every call into the machine is `exec -s NAME -f FILE --timeout 30` of a cell file nk wrote for that call (and
/// removed after it), never `ssh`; a quick command is answered by `start` alone (no `result` call); a second visit does not make the
/// folder or put the runner on again; and no cell ran for 10 s.
#[test]
fn every_call_into_the_machine_is_an_exec_of_a_cell_file_never_an_ssh_and_a_quick_command_needs_only_start() {
    let w = World::plain();
    assert!(w.run("echo quick #remote").place.is_some());
    // The runner, the manifest, the ask (answered by its start), the files the machine lacked, the run.
    assert_eq!(w.calls(), ["sessions", "usage", "new", "sessions", "exec-root", "upload", "upload", "exec-start", "upload", "exec-start"]);
    assert!(w.run("echo quick-again #remote").place.is_some());
    assert_eq!(
        &w.calls()[10..],
        ["sessions", "upload", "exec-start", "exec-start"],
        "prepared once: no folder, no runner again; only the manifest goes up (the machine has every file); no result call for a quick command"
    );
    let log = std::fs::read_to_string(w.world.join("calls.log")).unwrap();
    for line in log.lines() {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        let args: Vec<&str> = value["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        assert_ne!(args[0], "ssh", "{line}");
        if args[0] == "exec" {
            assert_eq!((&args[..4], args[5], args[6]), ((&["exec", "-s", "nk-test", "-f"][..]), "--timeout", "30"), "{line}");
            assert!(args[4].contains("/cell-") && args[4].ends_with(".py"), "{line}");
        }
    }
    let left: Vec<String> = std::fs::read_dir(&w.state).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("cell-")).collect();
    assert!(left.is_empty(), "a cell file is removed after its call: {left:?}");
    assert!(w.cell_seconds().iter().all(|s| *s < 10.0), "no cell took 10 s: {:?}", w.cell_seconds());
}

/// W1: a program nk starts for the machine (the tool) is given only the variables it needs, none of this process's own.
#[test]
fn the_tool_is_started_with_only_the_variables_it_needs_and_none_of_this_processs_own() {
    assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok(), "cargo gives a test this variable: it is the one that must not reach the tool");
    let w = World::plain();
    assert!(w.run("echo x #remote").place.is_some());
    for sub in ["sessions", "exec-start", "upload"] {
        let names = std::fs::read_to_string(w.world.join(format!("env-{sub}"))).unwrap();
        for name in names.lines() {
            assert!(
                crate::tool::PASSED_VARIABLES.contains(&name) || ["LC_CTYPE", "__CF_USER_TEXT_ENCODING"].contains(&name) || name.starts_with("NK_OWNED_"),
                "`{name}` reached the tool on `{sub}`: {names}"
            );
        }
        assert!(!names.contains("CARGO") && !names.lines().any(|n| n.starts_with("NK_") && !n.starts_with("NK_OWNED_")) && !names.contains("GIT_"), "{names}");
    }
}

/// The real tool refuses `ssh` (HTTP 403); the stand-in does the same, and nothing here asks for it.
#[test]
fn the_stand_in_refuses_ssh_as_the_real_tool_does() {
    let w = World::plain();
    let out = Command::new(w.world.parent().unwrap().join("colab")).args(["ssh", "-s", "nk-test", "--", "true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(255));
    assert!(String::from_utf8_lossy(&out.stderr).contains("403"), "{}", String::from_utf8_lossy(&out.stderr));
    w.forget_calls();
}

// ---------------------------------------------------------------------------------------------------- what is sent

/// Rule 3: a tracked file, an untracked file and an uncommitted change are seen there; an ignored file, `.git`, `.env.local`, `key.pem`
/// and a link that points outside are not.
#[test]
fn what_is_sent_is_what_git_tracks_or_would_track_as_it_is_on_disk_and_never_secrets_git_or_outside_links() {
    let w = World::plain();
    std::fs::write(w.ws.join(".gitignore"), "target/\n").unwrap();
    git(&w.ws, &["add", ".gitignore"]);
    git(&w.ws, &["commit", "-q", "-m", "ignore"]);
    std::fs::write(w.ws.join("tracked.txt"), "changed, not committed\n").unwrap();
    std::fs::write(w.ws.join("untracked.txt"), "new\n").unwrap();
    std::fs::create_dir_all(w.ws.join("target")).unwrap();
    std::fs::write(w.ws.join("target/out"), "built").unwrap();
    std::fs::write(w.ws.join(".env.local"), "SECRET=1").unwrap();
    std::fs::write(w.ws.join("key.pem"), "pem").unwrap();
    let outside = w.root.join("outside.txt");
    std::fs::write(&outside, "o").unwrap();
    std::os::unix::fs::symlink(&outside, w.ws.join("outside-link")).unwrap();

    let result = w.run("find . -mindepth 1 \\( -type f -o -type l \\) | sort; cat tracked.txt #remote");
    assert!(result.passed && result.place.is_some(), "{result:?}");
    let seen: Vec<&str> = result.output_tail.lines().collect();
    assert_eq!(&seen[..4], ["./.gitignore", "./tracked.txt", "./untracked.txt", "changed, not committed"], "{seen:?}");
    assert_eq!(seen.len(), 4, "nothing else is there: no .git, no target, no .env.local, no key.pem, no outside link");
    let note = notes_text(&result);
    assert!(note.contains("left out 2 file(s) named like secrets") && note.contains("left out 1 link(s)"), "{note}");
}

/// Rule 3: the files replace the machine's copy whole, so a file deleted here is gone there on the next check, and an unchanged file
/// keeps its time (so nothing is rebuilt for it). That time is the one the machine gave it when it arrived, never the
/// time it has on this Mac.
#[test]
fn a_file_deleted_here_is_gone_there_on_the_next_check_and_an_unchanged_file_keeps_its_time() {
    let w = World::plain();
    std::fs::write(w.ws.join("doomed.txt"), "x").unwrap();
    std::fs::write(w.ws.join("keep.txt"), "k").unwrap();
    let ok = Command::new("touch").args(["-t", "202001020304.05"]).arg(w.ws.join("keep.txt")).status().unwrap().success();
    assert!(ok);
    let mtime = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let local = mtime(&w.ws.join("keep.txt"));
    let print_time = format!("{} -c \"import os;print(int(os.path.getmtime('keep.txt')))\"", crate::testing::python().display());
    let first = w.run(&format!("test -e doomed.txt && {print_time} #remote"));
    assert!(first.passed && first.place.is_some(), "{first:?}");
    assert_ne!(first.output_tail.trim(), local.to_string(), "its time there is the time it arrived, not the time it has here");
    std::fs::remove_file(w.ws.join("doomed.txt")).unwrap();
    let second = w.run(&format!("test ! -e doomed.txt && {print_time} #remote"));
    assert!(second.passed && second.place.is_some(), "a file deleted here is gone there: {second:?}");
    assert_eq!(second.output_tail.trim(), first.output_tail.trim(), "an unchanged file keeps the time it arrived with");
}

/// B1: a workspace that was sent and is not on the machine when the job starts (the upload said it worked and left nothing) is
/// never run on the copy the last check left: the job is a fault of the machine and the check runs here.
#[test]
fn a_workspace_that_did_not_arrive_is_a_fault_and_the_command_never_runs_on_the_old_copy() {
    let w = World::plain();
    let command = format!("{}; true #remote", w.there_marker());
    assert!(w.run(&command).place.is_some());
    assert_eq!(w.ran_there(), 1);
    // The workspace changed, so a tar of the changed file is uploaded; the upload says it worked and copies nothing.
    std::fs::write(w.ws.join("tracked.txt"), "changed\n").unwrap();
    std::fs::write(w.world.join("upload-copies-nothing-for"), ".incoming.").unwrap();
    let again = w.run(&command);
    assert!(again.passed && again.place.is_none(), "it ran here: {again:?}");
    assert!(notes_text(&again).contains("Warn") && notes_text(&again).contains("of what was sent is not at"), "{}", notes_text(&again));
    assert_eq!(w.ran_there(), 1, "the command did not run on the old copy there");
}

/// Rule 4: nothing of this Mac's environment is sent; the repository's `env` and `NK_CHECK=1` are there beside the machine's own.
#[test]
fn a_variable_of_this_process_is_not_seen_there_but_the_repositorys_env_and_nk_check_are() {
    assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok(), "cargo gives a test this variable: it is the one that must not be seen there");
    let w = World::new(r#", "env": {"ENVA": "b"}"#, "");
    let result = w.run("test \"$MACHINE_OWN\" = yes && test -z \"$CARGO_MANIFEST_DIR\" && test -z \"$CARGO_PKG_NAME\" && test \"$NK_CHECK\" = 1 && test \"$ENVA\" = b && echo env-ok #remote");
    assert!(result.passed && result.place.is_some() && result.output_tail.contains("env-ok"), "{result:?}");
}

/// Rule 3: an extra file is sent once, and again when its size or time changes; its absolute path resolves on the machine when nothing is
/// at that path, and what is already at a path is left alone. A stopped machine has none of it, so it is all sent again (W6).
#[test]
fn an_extra_file_is_sent_once_again_when_it_changes_and_its_absolute_path_resolves_there() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data.bin");
    let other = tmp.path().join("mine.bin");
    std::fs::write(&data, "version one").unwrap();
    std::fs::write(&other, "extra two").unwrap();
    let rule = format!(r#", "extra_files": ["{}", "{}"]"#, data.display(), other.display());
    let w = World::new(&rule, "");
    // Something is already at the second file's path on the machine: it must stay.
    let at = w.world.join("fs").join(other.strip_prefix("/").unwrap());
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    std::fs::write(&at, "what the machine had").unwrap();
    let show = format!("cat \"$NK_RUNNER_FS_ROOT{}\"; echo; cat \"$NK_RUNNER_FS_ROOT{}\" #remote", data.display(), other.display());
    let extra_uploads = |w: &World| std::fs::read_to_string(w.world.join("calls.log")).unwrap().lines().filter(|l| l.contains("/in-")).count();

    let first = w.run(&show);
    assert!(first.passed && first.output_tail.contains("version one") && first.output_tail.contains("what the machine had"), "{first:?}");
    assert_eq!(extra_uploads(&w), 2, "each extra file once");
    assert_eq!(std::fs::read_to_string(&at).unwrap(), "what the machine had", "a path that already has something is not replaced");
    let again = w.run(&show);
    assert!(again.passed);
    assert_eq!(extra_uploads(&w), 2, "not sent again while its size and time are what they were");
    std::fs::write(&data, "version two, longer").unwrap();
    let changed = w.run(&show);
    assert!(changed.passed && changed.output_tail.contains("version two, longer"), "{changed:?}");
    assert_eq!(extra_uploads(&w), 3, "sent again once it changed, and only that one");
    assert_eq!(w.checker.remote().stop_now(Duration::from_secs(5)).unwrap(), StopOutcome::Stopped);
    assert!(State::new(&w.state).extra_sent("anything").is_none() && std::fs::read_dir(&w.state).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with("extra-")), "the records of what was sent are forgotten with the machine");
    assert!(w.run(&show).passed);
    assert_eq!(extra_uploads(&w), 5, "a new machine has both sent again");
}

// ---------------------------------------------------------------------------------------------------- the machine

/// Rule 5: the machine is found by name, made when it is not there (with `--high-mem`), and not made twice.
#[test]
fn the_machine_is_found_by_name_made_when_missing_with_high_memory_and_not_made_twice() {
    let w = World::plain();
    assert!(!w.machine_up());
    assert!(w.run("echo a #remote").place.is_some());
    assert!(w.machine_up());
    assert!(w.world.join("machines/nk-test/high_mem").exists(), "`high_mem` is true by default");
    assert!(w.run("echo b #remote").place.is_some());
    assert_eq!(w.count("new"), 1, "made once");
    assert_eq!(w.count("usage"), 1, "the balance is read before a machine is made, and not again for a machine that is there");
    let log = std::fs::read_to_string(w.world.join("calls.log")).unwrap();
    assert!(log.contains("\"new\", \"-s\", \"nk-test\", \"--high-mem\""), "{log}");

    let low = World::new("", r#", "high_mem": false"#);
    assert!(low.run("echo a #remote").place.is_some());
    assert!(!low.world.join("machines/nk-test/high_mem").exists());
}

/// Rule 5: a repository's setup runs once on a machine (as a job of its own), again on a new machine, and not again when nothing
/// changed; a setup that fails is a fault of the machine (the check runs here, and the note says why).
#[test]
fn setup_runs_once_again_on_a_new_machine_and_a_failing_setup_makes_the_check_run_here_with_the_note() {
    let w = World::new(r#", "setup": ["echo ran >> setup-count.txt"]"#, "");
    let lines = "wc -l < setup-count.txt | tr -d ' ' #remote";
    assert_eq!(w.run(lines).output_tail.trim(), "1");
    assert_eq!(w.run(lines).output_tail.trim(), "1", "once");
    assert_eq!(w.count("exec-start"), 5, "the ask, the setup and the run the first time, the ask and the run alone the second");
    assert_eq!(w.checker.remote().stop_now(Duration::from_secs(5)).unwrap(), StopOutcome::Stopped);
    assert!(!w.machine_up());
    let new = w.run(lines);
    assert!(new.place.is_some() && new.output_tail.trim() == "2", "a new machine has its setup run again: {new:?}");
    assert_eq!(w.count("exec-start"), 8, "and on the new machine the ask, the setup and the run");

    let bad = World::new(r#", "setup": ["echo nope; exit 7"]"#, "");
    let here = bad.run("echo ran-here #remote");
    assert!(here.passed && here.place.is_none() && here.output_tail.contains("ran-here"), "{here:?}");
    let note = notes_text(&here);
    assert!(note.contains("Warn") && note.contains("setup command `echo nope; exit 7` failed (exit 7)") && note.contains("it ran here"), "{note}");
}

/// Rule 7 and 8: a call that hangs is ended at its limit and nothing is left running; the check runs here with the note; and the next
/// check within five minutes makes no call at all, and says why in a warning.
#[test]
fn a_call_that_hangs_is_ended_at_its_limit_the_check_runs_here_and_the_next_one_makes_no_call() {
    let w = World::plain();
    std::fs::write(w.world.join("hang-sessions"), "").unwrap();
    let checker = w.with(Limits { quick: Duration::from_secs(1), ..quick() });
    let began = Instant::now();
    let first = checker.run_with(&w.check("echo fell-back #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(began.elapsed() < Duration::from_secs(8), "ended at its limit: {:?}", began.elapsed());
    assert!(first.passed && first.place.is_none() && first.output_tail.contains("fell-back"), "{first:?}");
    let note = notes_text(&first);
    assert!(note.contains("Warn") && note.contains("ran over its limit of 1 s") && note.contains("it ran here"), "{note}");
    for pid in std::fs::read_to_string(w.world.join("hung.pid")).unwrap().lines() {
        assert!(gone(pid), "the call that hung is not left running");
    }
    assert_eq!(w.calls(), ["sessions"]);
    let second = checker.run_with(&w.check("echo second #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(second.passed && second.place.is_none());
    assert_eq!(w.calls(), ["sessions"], "no call within the five minutes");
    assert!(notes_text(&second).contains("not tried") && notes_text(&second).contains("Warn"), "a check that runs here because of a fault gets a warning: {}", notes_text(&second));
    assert_eq!(w.counts().ran_here_after_fault, 2);
    // A pause that has run out is not one.
    State::new(&w.state).pause(1, "old");
    std::fs::remove_file(w.world.join("hang-sessions")).unwrap();
    assert!(checker.run_with(&w.check("echo third #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap().place.is_some());
}

/// W5: an upload that hangs is ended at its limit and the check runs here.
#[test]
fn an_upload_that_hangs_is_ended_at_its_limit_and_the_check_runs_here() {
    let w = World::plain();
    std::fs::write(w.world.join("hang-upload"), "").unwrap();
    let checker = w.with(Limits { prepare: Duration::from_secs(1), upload_workspace: Duration::from_secs(1), ..quick() });
    let began = Instant::now();
    let here = checker.run_with(&w.check("echo fell-back #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(began.elapsed() < Duration::from_secs(20), "{:?}", began.elapsed());
    assert!(here.passed && here.place.is_none() && notes_text(&here).contains("ran over its limit of 1 s"), "{}", notes_text(&here));
    for pid in std::fs::read_to_string(w.world.join("hung.pid")).unwrap().lines() {
        assert!(gone(pid), "the upload that hung is not left running");
    }
}

/// W5, W3: a start that never gets an answer is asked three times, then the job is ended (the mark is left) and the check runs here;
/// the command is not run there.
#[test]
fn a_start_that_gets_no_answer_is_asked_three_times_then_ended_and_the_check_runs_here() {
    let w = World::plain();
    std::fs::write(w.world.join("hang-exec-start"), "").unwrap();
    let checker = w.with(Limits { cell: Duration::from_secs(1), ..quick() });
    let command = format!("{}; true #remote", w.there_marker());
    let here = checker.run_with(&w.check(&command, 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(here.passed && here.place.is_none(), "{here:?}");
    assert!(notes_text(&here).contains("no answer to 3 asks to start the job"), "{}", notes_text(&here));
    assert_eq!(w.count("exec-start"), 3);
    assert_eq!(w.count("exec-end"), 1, "the job was ended once, so that a start that is still on its way never runs");
    assert_eq!(w.ran_there(), 0);
    for pid in std::fs::read_to_string(w.world.join("hung.pid")).unwrap().lines() {
        assert!(gone(pid));
    }
}

/// W5: a result that is asked for and never answered (each ask is ended at its limit) is given up on after three, and the command is ended.
#[test]
fn asks_for_a_result_that_hang_are_ended_at_their_limit_given_up_on_and_the_command_is_ended() {
    let w = World::plain();
    std::fs::write(w.world.join("hang-exec-result"), "").unwrap();
    let checker = w.with(Limits { cell: Duration::from_secs(3), result_poll: Duration::from_secs(1), ..quick() });
    let pid_file = w.root.join("pid");
    let command = format!("if [ \"$MACHINE_OWN\" = yes ]; then echo $$ > {}; sleep 60; fi #remote", pid_file.display());
    let began = Instant::now();
    let here = checker.run_with(&w.check(&command, 600), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(began.elapsed() < Duration::from_secs(40), "{:?}", began.elapsed());
    assert!(here.passed && here.place.is_none() && notes_text(&here).contains("no marked answer to 3 asks for the result"), "{}", notes_text(&here));
    assert_eq!(w.count("exec-result"), 3);
    assert!(gone(&std::fs::read_to_string(&pid_file).unwrap()), "the command was ended there");
    for pid in std::fs::read_to_string(w.world.join("hung.pid")).unwrap().lines() {
        assert!(gone(pid), "what hung is gone");
    }
}

/// Rule 8: a tool that fails (not signed in, say) is a fault of the machine; what it said is cut to a line and an account name is hidden.
#[test]
fn a_tool_that_fails_makes_the_check_run_here_and_its_note_holds_no_account_name() {
    let w = World::plain();
    std::fs::write(w.world.join("fail-sessions"), "").unwrap();
    let here = w.run("echo ok #remote");
    assert!(here.passed && here.place.is_none());
    let note = notes_text(&here);
    assert!(note.contains("`colab sessions` failed (exit 1)") && !note.contains("tester@example.com") && note.contains("<hidden>"), "{note}");
    let missing = {
        let w = World::plain();
        std::fs::remove_file(w.world.parent().unwrap().join("colab")).unwrap();
        w.run("echo ok #remote")
    };
    assert!(missing.passed && missing.place.is_none() && notes_text(&missing).contains("could not start"), "{}", notes_text(&missing));
}

/// Rule 8: the balance is read before a machine is made; under the floor no machine is made and the check runs here with the note.
#[test]
fn a_balance_under_the_floor_runs_here_with_the_note_and_makes_no_machine() {
    let w = World::plain();
    std::fs::write(w.world.join("balance"), "5.5").unwrap();
    let here = w.run("echo ok #remote");
    assert!(here.passed && here.place.is_none());
    let note = notes_text(&here);
    assert!(note.contains("5.50 compute units, under the floor of 20.00"), "{note}");
    assert_eq!(w.calls(), ["sessions", "usage"], "no `new`");
    assert!(!w.machine_up());

    // A floor of 5 lets the same balance through.
    let ok = World::new("", r#", "min_balance_units": 5"#);
    std::fs::write(ok.world.join("balance"), "5.5").unwrap();
    assert!(ok.run("echo ok #remote").place.is_some());
}

/// W6: a machine that was reset (same name, same endpoint, its folder gone) gives a fault once, and the next visit puts its folder
/// and its runner on again instead of trusting the record.
#[test]
fn a_machine_that_lost_its_files_is_prepared_again_after_the_fault() {
    let w = World::plain();
    assert!(w.run("echo a #remote").place.is_some());
    assert_eq!(w.count("exec-root"), 1);
    std::fs::remove_dir_all(w.root.join("machine-root")).unwrap();
    let here = w.run("echo b #remote");
    assert!(here.place.is_none() && notes_text(&here).contains("did not run on nk-test"), "{}", notes_text(&here));
    std::fs::remove_file(w.state.join("paused")).unwrap();
    let there = w.run("echo c #remote");
    assert!(there.place.is_some() && there.output_tail.contains('c'), "{there:?}");
    assert_eq!(w.count("exec-root"), 2, "the folder was made again");
}

// ---------------------------------------------------------------------------------------------------- the run

/// Rule 6: a start call that is lost after the command started still gets the result, by asking again: the command runs once.
#[test]
fn a_start_call_that_is_lost_after_the_command_started_still_gets_the_result_and_the_command_runs_once() {
    let w = World::plain();
    // The first `exec-start` of a visit is its ask: the lost one is the run's, the second.
    std::fs::write(w.world.join("lose-exec-start"), "1 1").unwrap();
    let runs = w.root.join("runs.log");
    let result = w.run(&format!("echo run >> {}; sleep 1; echo finished-late; exit 0 #remote", runs.display()));
    assert!(result.passed && result.place.is_some() && result.output_tail.contains("finished-late"), "{result:?}");
    assert_eq!(w.count("exec-start"), 3, "the ask, the run, the run asked again: {:?}", w.calls());
    assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1, "the command ran once, not once for each ask");
    // And a command that failed: the fail is the fail.
    let failed = World::new(r#", "confirm_fail_here": false"#, "");
    std::fs::write(failed.world.join("lose-exec-start"), "1 1").unwrap();
    let result = failed.run("sleep 1; echo bad; exit 4 #remote");
    assert!(!result.passed && result.exit_code == Some(4) && result.place.is_some(), "{result:?}");
}

/// R2-4: a start that failed outright (the call itself, nothing was started) is asked again, and the command runs once.
#[test]
fn a_start_that_failed_before_anything_ran_is_asked_again() {
    let w = World::plain();
    std::fs::write(w.world.join("fail-exec-start"), "1 1").unwrap();
    let command = format!("{}; true #remote", w.there_marker());
    let result = w.run(&command);
    assert!(result.passed && result.place.is_some(), "{result:?}");
    assert_eq!((w.count("exec-start"), w.ran_there()), (3, 1), "the ask, the run that failed, the run asked again");
}

/// R2-3: a command that takes longer than one call may wait is answered by later `result` calls, and no cell takes 10 s.
#[test]
fn a_slow_command_is_answered_by_later_result_calls_and_no_cell_takes_ten_seconds() {
    let w = World::plain();
    let result = w.run("sleep 9; echo slow-done #remote");
    assert!(result.passed && result.place.is_some() && result.output_tail.contains("slow-done"), "{result:?}");
    assert!(w.count("exec-result") >= 1, "{:?}", w.calls());
    assert!(w.cell_seconds().iter().all(|s| *s < 10.0), "{:?}", w.cell_seconds());
}

/// Rule 6: the check's time limit counts from the command's start there; over it the command is ended there and the result is `timed_out`.
#[test]
fn a_command_over_the_checks_limit_is_ended_there_and_is_timed_out() {
    let w = World::new(r#", "confirm_fail_here": false"#, "");
    let pid_file = w.root.join("pid");
    let began = Instant::now();
    let result = w.try_run(&format!("echo $$ > {}; sleep 30 #remote", pid_file.display()), 2, &CancelToken::new()).unwrap();
    assert!(result.timed_out && !result.passed && result.place.is_some(), "{result:?}");
    assert!(began.elapsed() < Duration::from_secs(15), "ended at the limit, not when the command would have: {:?}", began.elapsed());
    assert!(gone(&wait_for_file(&pid_file)), "the command is gone");
    assert!(result.duration_ms >= 2000 && result.duration_ms < 10_000, "the time of the command there: {}", result.duration_ms);
}

/// Rule 11: a cancel ends the call in flight, asks the machine once to end the command, returns the same fault `ProcessChecker` does, and
/// leaves the machine up.
#[test]
fn a_cancel_ends_the_call_asks_the_machine_to_end_the_command_and_is_the_fault_a_local_check_gives() {
    let w = World::plain();
    let pid_file = w.root.join("pid");
    let token = CancelToken::new();
    let for_thread = token.clone();
    let watched = pid_file.clone();
    let canceller = std::thread::spawn(move || {
        wait_for_file(&watched);
        for_thread.cancel();
    });
    let began = Instant::now();
    let fault = w.try_run(&format!("echo $$ > {}; sleep 30 #remote", pid_file.display()), 600, &token).err().unwrap();
    canceller.join().unwrap();
    assert!(began.elapsed() < Duration::from_secs(25), "{:?}", began.elapsed());
    let local = ProcessChecker::new().run(&w.check("sleep 30", 600), &w.ws, &{
        let t = CancelToken::new();
        t.cancel();
        t
    });
    let local = local.err().unwrap();
    assert_eq!((fault.kind, &fault.message), (FaultKind::Cancelled, &local.message), "the same fault a local check gives");
    assert_eq!(w.count("exec-end"), 1, "the machine was asked once to end the command");
    assert!(gone(&std::fs::read_to_string(&pid_file).unwrap()), "the command is gone");
    assert!(w.machine_up(), "the machine stays up");
}

/// W3: an `end` that reaches the machine before the `start` makes the start answer that the job was ended: the command never runs.
/// (The runner is run directly: this is the rule of the runner.)
#[test]
fn a_job_that_was_ended_before_it_started_never_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let runner = tmp.path().join("nk-runner.py");
    std::fs::write(&runner, crate::RUNNER).unwrap();
    let root = tmp.path().join("root");
    let marker = tmp.path().join("ran");
    let job = serde_json::json!({
        "kind": "run", "id": "j1", "nonce": "n1", "root": root, "key": "k", "env": {}, "incoming": null, "moves": [], "links": [],
        "command": format!("touch {}", marker.display()), "timeout_secs": 5
    });
    let run = |args: &[&str], stdin: &str| -> String {
        let mut child = Command::new(crate::testing::python()).arg(&runner).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), stdin.as_bytes()).unwrap();
        String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned()
    };
    let jobdir = root.join("k/jobs/j1");
    assert!(run(&["end", &jobdir.display().to_string()], "").contains("NK-ENDED"));
    let said = run(&["start"], &job.to_string());
    assert!(said.contains("NK-RESULT") && said.contains("ended before it started") && said.contains("\"nonce\": \"n1\""), "{said}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!marker.exists(), "the command did not run");
}

/// W4: a result that cannot be had after the command started (three asks in a row with no marked answer) is a fault, and the command is
/// ended there before the check runs here, so that nothing is left running when the machine's lock is given back.
#[test]
fn a_command_whose_result_cannot_be_had_is_ended_there_before_the_check_runs_here() {
    let w = World::plain();
    std::fs::write(w.world.join("fail-exec-result"), "").unwrap();
    let pid_file = w.root.join("pid");
    let command = format!("if [ \"$MACHINE_OWN\" = yes ]; then echo $$ > {}; sleep 60; fi #remote", pid_file.display());
    let here = w.try_run(&command, 600, &CancelToken::new()).unwrap();
    assert!(here.passed && here.place.is_none() && notes_text(&here).contains("no marked answer to 3 asks for the result"), "{}", notes_text(&here));
    assert!(gone(&std::fs::read_to_string(&pid_file).unwrap()), "the command was ended there");
    assert_eq!(w.count("exec-end"), 1);
}

/// W9: a command the machine ended with a signal short of its limit is a fault of the machine (the check runs here), not a fail of
/// the command that would be confirmed here.
#[test]
fn a_command_the_machine_killed_is_a_fault_of_the_machine_and_not_a_fail_of_the_command() {
    let w = World::plain();
    let here = w.run("if [ \"$MACHINE_OWN\" = yes ]; then kill -9 $$; fi; echo ok-here #remote");
    assert!(here.passed && here.place.is_none() && here.output_tail.contains("ok-here"), "{here:?}");
    assert!(notes_text(&here).contains("signal 9"), "{}", notes_text(&here));
    assert_eq!(w.counts().ran_here_after_fault, 1);
}

/// N2: a command cannot write its own result: the result a job is believed to have carries the nonce nk made for it, which is in no
/// file the command can read.
#[test]
fn a_command_that_writes_a_result_of_its_own_is_not_believed() {
    let w = World::new(r#", "confirm_fail_here": false"#, "");
    let forge = r#"if [ "$MACHINE_OWN" = yes ]; then for d in ../jobs/*; do echo "{\"id\":\"$(basename $d)\",\"nonce\":\"guess\",\"exit_code\":0,\"seconds\":0,\"timed_out\":false,\"tail\":\"forged\"}" > $d/result.json; done; sleep 3; fi; exit 5 #remote"#;
    let result = w.run(forge);
    // The forged file sits there for three seconds while nk asks for the result: it is never taken for the verdict (the check may be
    // given up on and run here, where the command is left alone: it fails there too).
    assert!(!result.passed && result.exit_code == Some(5) && !result.output_tail.contains("forged"), "{result:?}");
}

// ---------------------------------------------------------------------------------------------------- the runner's own rules

/// W10: what is going to be written is in the manifest before it is written, so a run cut short leaves files the next one still knows to
/// remove. (The runner is run directly.)
#[test]
fn an_interrupted_put_in_place_leaves_the_manifest_naming_what_may_be_there() {
    let tmp = tempfile::tempdir().unwrap();
    let runner = tmp.path().join("nk-runner.py");
    std::fs::write(&runner, crate::RUNNER).unwrap();
    let root = tmp.path().join("root");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    let tar = |names: &[&str], to: &Path| {
        let ok = Command::new("tar").env("COPYFILE_DISABLE", "1").arg("-cf").arg(to).arg("-C").arg(&src).args(names).status().unwrap().success();
        assert!(ok);
    };
    let job = |id: &str, tar: &Path| {
        serde_json::json!({
            "kind": "run", "id": id, "nonce": "n", "root": root, "key": "k", "env": {}, "incoming": tar, "moves": [], "links": [],
            "command": "true", "timeout_secs": 5
        })
        .to_string()
    };
    let start = |id: &str, tar: &Path| {
        let mut child = Command::new(crate::testing::python()).arg(&runner).arg("start").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), job(id, tar).as_bytes()).unwrap();
        String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned()
    };
    std::fs::write(src.join("a.txt"), "a").unwrap();
    std::fs::write(src.join("sub/b.txt"), "b").unwrap();
    std::fs::write(src.join("c.txt"), "c").unwrap();
    let (one, two) = (tmp.path().join("one.tar"), tmp.path().join("two.tar"));
    tar(&["a.txt", "sub/b.txt"], &one);
    assert!(start("j1", &one).contains("NK-RESULT"));
    let manifest = root.join("k/placed.json");
    assert_eq!(std::fs::read_to_string(&manifest).unwrap().matches(".txt").count(), 2);
    // The second batch cannot be written in `sub` (it is not writable): the run is a fault, and the manifest names the whole batch.
    // (`sub/b.txt` has other bytes in it: a file with the same bytes is left alone, so it would need no writing.)
    std::fs::write(src.join("sub/b.txt"), "b, changed").unwrap();
    tar(&["c.txt", "sub/b.txt"], &two);
    let sub = root.join("k/ws/sub");
    std::fs::set_permissions(&sub, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
    let said = start("j2", &two);
    std::fs::set_permissions(&sub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert!(said.contains("\"fault\""), "{said}");
    let text = std::fs::read_to_string(&manifest).unwrap();
    assert!(text.contains("a.txt") && text.contains("c.txt") && text.contains("sub/b.txt"), "the old names and the whole new batch: {text}");
}

// ---------------------------------------------------------------------------------------------------- confirming, and the counts

/// Rule 9: a fail there is run here, the result here counts, and the note says whether the two agreed (a warning when not).
#[test]
fn a_fail_on_the_machine_is_confirmed_here_and_the_result_here_counts() {
    let w = World::plain();
    let agree = w.run("echo failing; exit 3 #remote");
    assert!(!agree.passed && agree.exit_code == Some(3) && agree.place.is_none(), "the result here is the one that counts: {agree:?}");
    let note = notes_text(&agree);
    assert!(note.contains("Info: check t failed on nk-test (exited 3") && note.contains("and failed here too: the two agree"), "{note}");

    // It fails there (the machine's own variable is set) and passes here (it is not).
    let split = w.run("test \"$MACHINE_OWN\" = yes && exit 1; exit 0 #remote");
    assert!(split.passed && split.place.is_none(), "{split:?}");
    let note = notes_text(&split);
    assert!(note.contains("Warn: check t failed on nk-test") && note.contains("but passed here: the two do not agree"), "{note}");
    let counts = w.counts();
    assert_eq!((counts.failed_there_and_here, counts.failed_there_passed_here, counts.passed_there), (1, 1, 0));
}

/// Rule 9: with `confirm_fail_here` false the machine's fail counts and nothing runs here.
#[test]
fn with_confirm_fail_here_false_the_machines_fail_counts_and_is_not_run_here() {
    let w = World::new(r#", "confirm_fail_here": false"#, "");
    let marker = w.root.join("ran-here");
    // `MACHINE_OWN` is set only there: here this would touch the marker.
    let result = w.run(&format!("test \"$MACHINE_OWN\" = yes && exit 1; touch {} #remote", marker.display()));
    assert!(!result.passed && result.exit_code == Some(1) && result.place.as_deref() == Some("nk-test"), "{result:?}");
    assert!(!marker.exists(), "it did not run here");
    assert!(notes_text(&result).contains("not run here"), "{}", notes_text(&result));
    assert_eq!(w.counts().failed_there_not_confirmed, 1);
}

/// Rule 9: the four counts, kept per repository in the state folder, and the repository named in them.
#[test]
fn the_four_counts_are_kept_per_repository() {
    let w = World::plain();
    assert!(w.run("echo ok #remote").place.is_some()); // passed there
    assert!(!w.run("exit 2 #remote").passed); // failed there and here
    assert!(w.run("test \"$MACHINE_OWN\" = yes && exit 1; exit 0 #remote").passed); // failed there, passed here
    std::fs::write(w.world.join("fail-sessions"), "").unwrap();
    assert!(w.run("echo ok #remote").place.is_none()); // ran here after a fault
    assert_eq!(w.counts(), Counts { passed_there: 1, failed_there_and_here: 1, failed_there_passed_here: 1, ran_here_after_fault: 1, failed_there_not_confirmed: 0, ran_here_busy: 0, failed_there_before_work: 0 });
    let listed = State::new(&w.state).all_counts();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, std::fs::canonicalize(&w.repo).unwrap().display().to_string(), "the repository's real path is in the record");
    State::new(&w.state).add_count("x", Path::new("/r/x"), Count::PassedThere);
    assert_eq!(State::new(&w.state).all_counts().len(), 2);
}

// ---------------------------------------------------------------------------------------------------- one at a time

/// Rule 10, N3: a check waits for the machine's lock and after the wait limit runs here with a warning, and a busy machine is not a
/// fault: nothing is paused, so the next check tries the machine; one whose wait ends in time runs there.
#[test]
fn a_second_check_waits_for_the_lock_and_after_the_wait_limit_runs_here_without_pausing_the_machine() {
    let w = World::plain();
    let held = State::new(&w.state).try_lock().unwrap().unwrap();
    let began = Instant::now();
    let here = w.run("echo waited #remote");
    assert!(began.elapsed() >= Duration::from_secs(3), "it waited the whole wait limit: {:?}", began.elapsed());
    assert!(here.passed && here.place.is_none() && notes_text(&here).contains("waited 3 s for another check"), "{}", notes_text(&here));
    assert!(notes_text(&here).contains("Info"), "N1: busy is not a fault, so it is an info note: {}", notes_text(&here));
    assert!(w.calls().is_empty(), "no call while another holds the machine");
    assert!(State::new(&w.state).paused(nk_core::now_ms()).is_none(), "a busy machine is not paused");
    assert_eq!((w.counts().ran_here_busy, w.counts().ran_here_after_fault), (1, 0), "and a count of its own, not the faults'");

    // The lock is given back in time: the check goes there.
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        drop(held);
    });
    let there = w.run("echo got-it #remote");
    releaser.join().unwrap();
    assert!(there.passed && there.place.is_some(), "{there:?}");
}

/// R2-7: a cancel while the check waits for the machine's lock is the fault a local check gives, and no call is made.
#[test]
fn a_cancel_while_waiting_for_the_machines_lock_is_the_local_fault_and_makes_no_call() {
    let w = World::plain();
    let checker = w.with(Limits { lock_wait: Duration::from_secs(60), ..quick() });
    let _held = State::new(&w.state).try_lock().unwrap().unwrap();
    let token = CancelToken::new();
    let for_thread = token.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        for_thread.cancel();
    });
    let began = Instant::now();
    let fault = checker.run_with(&w.check("echo x #remote", 30), &w.ws, &token, &[], &|_, _, _| Ok(())).err().unwrap();
    assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
    assert_eq!((fault.kind, fault.message.as_str()), (FaultKind::Cancelled, "check `t` was cancelled"));
    assert!(w.calls().is_empty(), "no call was made");
    assert_eq!(State::new(&w.state).last_use_ms(), None, "the machine was not used");
    assert!(State::new(&w.state).paused(nk_core::now_ms()).is_none());
}

/// Rule 14 (R2-5, R2-7): every call to the tool made for a check is told to the log (once without its process, once with it), and when
/// the log refuses a record the check stops: the command is not run here and there is no fall back.
#[test]
fn every_call_made_for_a_check_is_written_down_and_a_log_that_refuses_a_record_stops_the_check() {
    let w = World::plain();
    let records: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
    let result = w.checker.run_with(&w.check("echo x #remote", 30), &w.ws, &CancelToken::new(), &[], &|pid, _, tag| {
        records.lock().unwrap().push((pid, tag));
        Ok(())
    });
    assert!(result.unwrap().place.is_some());
    let records = records.into_inner().unwrap();
    let mut tags: Vec<u64> = records.iter().map(|r| r.1).collect();
    tags.sort_unstable();
    tags.dedup();
    assert_eq!(tags.len(), w.calls().len(), "one tag for each call to the tool, the one that runs the command among them: {:?}", w.calls());
    assert_eq!(records.len(), 2 * tags.len(), "each call is told twice: before it starts, and once it runs");
    assert!(records.iter().any(|r| r.0 != 0));

    // A log that refuses the record of the call that starts the command.
    let w = World::plain();
    let marker = w.root.join("ran-here");
    let world = w.world.clone();
    let refuse = |pid: u32, _: u64, _: u64| -> Outcome<()> {
        if pid == 0 && calls(&world).iter().filter(|c| c.as_str() == "upload").count() >= 2 { Err(Fault::io("the log refused the record")) } else { Ok(()) }
    };
    let fault = w.checker.run_with(&w.check(&format!("touch {} #remote", marker.display()), 30), &w.ws, &CancelToken::new(), &[], &refuse).err().unwrap();
    assert!(fault.message.contains("the log refused the record"), "{fault}");
    assert!(!marker.exists(), "the command was not run here");
    assert_eq!(w.count("exec-start"), 0, "nor there");
    assert!(State::new(&w.state).paused(nk_core::now_ms()).is_none(), "a refused record is no fault of the machine: nothing is paused");
    assert_eq!(w.counts(), Counts::default(), "and nothing is counted as a run here after a fault");
}

/// Rule 10: two checks at once use the machine one after the other (no two commands there at the same time).
#[test]
fn two_checks_at_once_use_the_machine_one_after_the_other() {
    let mut w = World::new("", "");
    // Starting a machine takes longer than a few seconds on a busy Mac: this test lets the second check wait for the first.
    w.checker = w.with(Limits { lock_wait: Duration::from_secs(120), ..quick() });
    let w = Arc::new(w);
    let log = w.root.join("order.log");
    let mut threads = Vec::new();
    for name in ["a", "b"] {
        let w = Arc::clone(&w);
        let log = log.display().to_string();
        threads.push(std::thread::spawn(move || {
            let result = w.try_run(&format!("echo start-{name} >> {log}; sleep 0.6; echo end-{name} >> {log} #remote"), 30, &CancelToken::new()).unwrap();
            assert!(result.passed && result.place.is_some(), "{result:?}");
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    let lines: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].starts_with("start-") && lines[1].starts_with("end-") && lines[0][6..] == lines[1][4..], "not interleaved: {lines:?}");
}

// ---------------------------------------------------------------------------------------------------- stopping

// ---------------------------------------------------------------------------------------------------- round 3

/// B1 (second review): what a visit uploaded and never got put in place stays on the machine under that visit's own name, so a later
/// visit whose upload copies nothing never finds it and never runs the command on it.
#[test]
fn a_workspace_left_on_the_machine_by_a_visit_that_faulted_is_never_run_by_the_next_one() {
    let w = World::plain();
    let command = format!("{}; true #remote", w.there_marker());
    assert!(w.run(&command).place.is_some());
    assert_eq!(w.ran_there(), 1);
    // The workspace changed: the next visit uploads the changed file, and then the run's start fails three times (the first start is the
    // ask's): the archive was uploaded and never put in place.
    std::fs::write(w.ws.join("tracked.txt"), "two, longer\n").unwrap();
    std::fs::write(w.world.join("fail-exec-start"), "1 3").unwrap();
    let faulted = w.run(&command);
    assert!(faulted.place.is_none() && notes_text(&faulted).contains("did not run on nk-test"), "{}", notes_text(&faulted));
    assert_eq!(w.ran_there(), 1);
    let sent = |w: &World| -> Vec<String> {
        std::fs::read_dir(w.root.join("machine-root")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains(".incoming.tar.gz.part-")).collect()
    };
    assert_eq!(sent(&w).len(), 1, "the archive that was uploaded and never put in place is still there: {:?}", sent(&w));
    // The next visit's upload says it worked and copies nothing: its own archive is not there, and the old one must not stand in.
    std::fs::remove_file(w.state.join("paused")).unwrap();
    std::fs::write(w.ws.join("tracked.txt"), "three, longer still\n").unwrap();
    std::fs::write(w.world.join("upload-copies-nothing-for"), ".incoming.").unwrap();
    let again = w.run(&command);
    assert!(again.passed && again.place.is_none(), "{again:?}");
    assert!(notes_text(&again).contains("not at"), "{}", notes_text(&again));
    assert_eq!(w.ran_there(), 1, "the command did not run on the archive an earlier visit left");
}

/// B1: a visit that does get its files in place removes what earlier visits left.
#[test]
fn a_visit_that_puts_its_files_in_place_removes_what_earlier_visits_left_behind() {
    let w = World::plain();
    assert!(w.run("echo a #remote").place.is_some());
    let root = w.root.join("machine-root");
    let key = crate::repo_key(&crate::real(&w.repo));
    std::fs::write(root.join(format!("{key}.dead.incoming.tar")), "old").unwrap();
    std::fs::write(root.join(format!("{key}.dead.incoming.tar.gz.part-0000")), "old").unwrap();
    std::fs::write(root.join(format!("{key}.dead.manifest.gz.part-0000")), "old").unwrap();
    std::fs::write(root.join("in-0123-dead"), "old").unwrap();
    assert!(w.run("echo b #remote").place.is_some());
    let names: Vec<String> = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(!names.iter().any(|n| n.contains(".incoming.tar") || n.contains(".manifest.gz") || n.starts_with("in-")), "{names:?}");
}

/// W1 (second review): a log that refuses a record while the command runs there stops the check, and the machine is still asked, by a
/// call that tells nobody, to end the command.
#[test]
fn a_log_that_refuses_a_record_while_the_command_runs_still_has_the_command_ended() {
    let w = World::plain();
    let pid_file = w.root.join("pid");
    let command = format!("if [ \"$MACHINE_OWN\" = yes ]; then echo $$ > {}; sleep 60; fi #remote", pid_file.display());
    let world = w.world.clone();
    let refuse = |pid: u32, _: u64, _: u64| -> Outcome<()> {
        let heard = calls(&world);
        // After the run's start (the second `exec-start` of the visit: the first is its ask), before any ask for the result.
        if pid == 0 && heard.iter().filter(|c| *c == "exec-start").count() >= 2 && !heard.iter().any(|c| c == "exec-result") { Err(Fault::io("the log refused the record")) } else { Ok(()) }
    };
    let fault = w.checker.run_with(&w.check(&command, 600), &w.ws, &CancelToken::new(), &[], &refuse).err().unwrap();
    assert!(fault.message.contains("the log refused the record"), "{fault}");
    assert_eq!(w.count("exec-end"), 1, "{:?}", w.calls());
    assert!(gone(&std::fs::read_to_string(&pid_file).unwrap()), "the command is gone");
}

/// W2 (second review): a job whose supervisor is gone is answered as a fault at once, not after the whole limit.
#[test]
fn a_job_whose_supervisor_is_gone_makes_the_check_run_here_without_waiting_for_the_limit() {
    let w = World::plain();
    let began = Instant::now();
    let here = w.try_run("if [ \"$MACHINE_OWN\" = yes ]; then kill -9 $PPID; sleep 60; fi; echo ok-here #remote", 600, &CancelToken::new()).unwrap();
    assert!(here.passed && here.place.is_none() && here.output_tail.contains("ok-here"), "{here:?}");
    assert!(notes_text(&here).contains("supervisor of the job is gone"), "{}", notes_text(&here));
    assert!(began.elapsed() < Duration::from_secs(40), "not the limit (600 s) plus the grace: {:?}", began.elapsed());
    assert_eq!(w.count("exec-end"), 1);
}

/// The runner, run directly: a folder to run jobs in, and the calls nk makes.
struct Direct {
    _tmp: tempfile::TempDir,
    runner: PathBuf,
    root: PathBuf,
}

impl Direct {
    fn new() -> Direct {
        let tmp = tempfile::tempdir().unwrap();
        let runner = tmp.path().join("nk-runner.py");
        std::fs::write(&runner, crate::RUNNER).unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        Direct { _tmp: tmp, runner, root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self._tmp.path().join(name)
    }

    fn jobdir(&self, id: &str) -> PathBuf {
        self.root.join("k/jobs").join(id)
    }

    /// A job of `command` (it waits 1 s for a result), with more of its JSON.
    fn job(&self, id: &str, command: &str, more: serde_json::Value) -> String {
        let mut job = serde_json::json!({
            "kind": "run", "id": id, "nonce": "n", "root": self.root, "key": "k", "env": {}, "incoming": null, "moves": [], "links": [],
            "command": command, "timeout_secs": 30, "wait": 1
        });
        job.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        job.to_string()
    }

    fn run(&self, args: &[&str], stdin: &str) -> String {
        let mut child = Command::new(crate::testing::python()).arg(&self.runner).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), stdin.as_bytes()).unwrap();
        String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned()
    }

    fn result(&self, id: &str, secs: &str) -> String {
        self.run(&["result", &self.jobdir(id).display().to_string(), secs], "")
    }
}

/// W2: the runner answers a job that nothing will finish as a fault with no nonce (at once for a dead supervisor and for a folder that
/// only holds an `end` mark, after 10 s for a job that no supervisor ever claimed), and keeps saying pending while there is hope.
#[test]
fn the_runner_says_so_when_no_supervisor_will_ever_write_a_result() {
    let d = Direct::new();
    let made = |id: &str| {
        let dir = d.jobdir(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("job.json"), "{}").unwrap();
        dir
    };
    // A job nobody claimed: young, it is pending; old, it is a fault.
    let young = made("young");
    assert!(d.result("young", "0").starts_with("NK-PENDING"));
    let old = made("old");
    let file = std::fs::File::options().write(true).open(old.join("job.json")).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(30)).unwrap();
    let said = d.result("old", "0");
    assert!(said.contains("NK-RESULT") && said.contains("\"nonce\": null") && said.contains("no supervisor was started"), "{said}");
    // A supervisor that is dead.
    let dead = Command::new("true").spawn().unwrap();
    let pid = dead.id();
    let mut dead = dead;
    dead.wait().unwrap();
    std::fs::write(young.join("sup.json"), format!("{{\"pid\": {pid}}}")).unwrap();
    assert!(d.result("young", "0").contains("supervisor of the job is gone"));
    // A folder that only `end` made.
    d.run(&["end", &d.jobdir("ended").display().to_string()], "");
    assert!(d.result("ended", "0").contains("ended before it started"));
    assert!(d.run(&["result", &d.jobdir("nothing").display().to_string(), "0"], "").starts_with("NK-NONE"));
}

/// N3: `NK-PENDING` says how long the command has run, once it has begun.
#[test]
fn a_pending_answer_says_how_long_the_command_has_run() {
    let d = Direct::new();
    assert!(d.run(&["start"], &d.job("j1", "sleep 4", serde_json::json!({}))).starts_with("NK-PENDING"));
    std::thread::sleep(Duration::from_millis(500));
    let said = d.result("j1", "0");
    let ran: f64 = said.trim().strip_prefix("NK-PENDING ").unwrap_or_else(|| panic!("{said}")).parse().unwrap();
    assert!((0.0..4.0).contains(&ran), "{said}");
}

/// W4 (second review): one job at a time works on the machine's copy of a workspace: a second waits for the first's command to end, and
/// gives up with a fault when it cannot have it in time.
#[test]
fn a_job_waits_for_the_machines_copy_of_the_workspace_and_gives_up_with_a_fault_when_it_cannot_have_it() {
    let d = Direct::new();
    assert!(d.run(&["start"], &d.job("j1", "sleep 3", serde_json::json!({}))).starts_with("NK-PENDING"));
    let marker = d.path("two");
    d.run(&["start"], &d.job("j2", &format!("touch {}", marker.display()), serde_json::json!({"lock_wait": 1})));
    let said = d.result("j2", "5");
    assert!(said.contains("\"fault\"") && said.contains("busy"), "{said}");
    assert!(!marker.exists(), "the second job did not work beside the first");
    // With time to wait it goes after the first.
    let after = d.path("three");
    d.run(&["start"], &d.job("j3", &format!("touch {}", after.display()), serde_json::json!({"lock_wait": 20})));
    let said = d.result("j3", "8");
    assert!(said.contains("\"exit_code\": 0"), "{said}");
    assert!(after.exists());
}

/// W3, W4 (second review): a job that is ended while it waits for the copy never runs: the supervisor looks at the mark itself.
#[test]
fn a_job_ended_while_it_waits_for_the_machines_copy_never_runs() {
    let d = Direct::new();
    assert!(d.run(&["start"], &d.job("j1", "sleep 3", serde_json::json!({}))).starts_with("NK-PENDING"));
    let marker = d.path("two");
    d.run(&["start"], &d.job("j2", &format!("touch {}", marker.display()), serde_json::json!({"lock_wait": 30})));
    d.run(&["end", &d.jobdir("j2").display().to_string()], "");
    let said = d.result("j2", "8");
    assert!(said.contains("\"fault\"") && said.contains("ended before it started"), "{said}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!marker.exists());
}

/// N6 (second review), through a worktree: a workspace nobody noted whose own git folder leads to a listed repository still runs here.
#[test]
fn an_unnoted_worktree_of_a_listed_repository_runs_here() {
    let w = World::plain();
    git(&w.repo, &["init", "-q", "-b", "main"]);
    std::fs::write(w.repo.join("a.txt"), "a\n").unwrap();
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-q", "-m", "one"]);
    let tree = w.root.join("tree");
    git(&w.repo, &["worktree", "add", "-q", tree.to_str().unwrap()]);
    let common = Command::new("git").args(["rev-parse", "--path-format=absolute", "--git-common-dir"]).current_dir(&tree).output().unwrap();
    assert!(String::from_utf8_lossy(&common.stdout).trim().starts_with(std::fs::canonicalize(&w.repo).unwrap().to_str().unwrap()), "the worktree leads back to the listed repository by git's own words");
    let here = w.checker.run_with(&w.check("echo unnoted #remote", 30), &tree, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(here.passed && here.place.is_none() && here.notes.is_empty(), "{here:?}");
    assert!(w.calls().is_empty());
}

/// W5 (second review): a cancel during an upload ends the upload and makes no other call.
#[test]
fn a_cancel_during_an_upload_ends_it_and_asks_the_machine_for_nothing_more() {
    let w = World::plain();
    std::fs::write(w.world.join("hang-upload"), "").unwrap();
    let token = CancelToken::new();
    let for_thread = token.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        for_thread.cancel();
    });
    let began = Instant::now();
    let fault = w.try_run("echo x #remote", 30, &token).err().unwrap();
    assert!(began.elapsed() < Duration::from_secs(15), "{:?}", began.elapsed());
    assert_eq!((fault.kind, fault.message.as_str()), (FaultKind::Cancelled, "check `t` was cancelled"));
    assert!(!w.calls().iter().any(|c| c == "exec-start" || c == "exec-end"), "{:?}", w.calls());
    for pid in std::fs::read_to_string(w.world.join("hung.pid")).unwrap_or_default().lines() {
        assert!(gone(pid), "the upload is not left running");
    }
}

/// W5: a cancel while the setup job runs ends the machine's command and is the local fault.
#[test]
fn a_cancel_during_the_setup_job_ends_the_setup_command_there() {
    let pid_file_dir = tempfile::tempdir().unwrap();
    let pid_file = pid_file_dir.path().join("pid");
    let w = World::new(&format!(r#", "setup": ["echo $$ > {}; sleep 60"]"#, pid_file.display()), "");
    let token = CancelToken::new();
    let for_thread = token.clone();
    let watched = pid_file.clone();
    let canceller = std::thread::spawn(move || {
        wait_for_file(&watched);
        for_thread.cancel();
    });
    let fault = w.try_run("echo x #remote", 30, &token).err().unwrap();
    canceller.join().unwrap();
    assert_eq!((fault.kind, fault.message.as_str()), (FaultKind::Cancelled, "check `t` was cancelled"));
    assert_eq!(w.count("exec-end"), 1, "{:?}", w.calls());
    assert!(gone(&std::fs::read_to_string(&pid_file).unwrap()), "the setup command is gone");
}

/// W5: a setup job whose start never gets an answer is asked three times, then ended; its commands do not run there, and the check runs here.
#[test]
fn a_hung_setup_job_is_given_up_on_and_its_command_never_runs_there() {
    let w = World::new(r#", "setup": ["echo s >> $HOME/s.log"]"#, "");
    std::fs::write(w.world.join("hang-exec-start"), "").unwrap();
    let checker = w.with(Limits { cell: Duration::from_secs(1), ..quick() });
    let here = checker.run_with(&w.check("echo x #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(here.passed && here.place.is_none() && notes_text(&here).contains("no answer to 3 asks to start the job"), "{}", notes_text(&here));
    assert_eq!((w.count("exec-start"), w.count("exec-end")), (3, 1));
    assert!(!w.world.join("machines/nk-test/s.log").exists(), "the setup did not run there");
}

/// R2-6: a cell that waits behind a busy kernel is waited for inside its limit.
#[test]
fn a_cell_that_waits_behind_a_busy_kernel_is_waited_for() {
    let w = World::plain();
    std::fs::write(w.world.join("busy"), "3").unwrap();
    let began = Instant::now();
    let result = w.run("echo patient #remote");
    assert!(result.passed && result.place.is_some(), "{result:?}");
    assert!(began.elapsed() >= Duration::from_secs(3), "{:?}", began.elapsed());
}

/// R2-6: a call that hangs after its cell was queued is ended at its limit, the cell runs on, and the asked-again `start` gets the result:
/// the command ran once.
#[test]
fn a_start_whose_caller_hangs_after_the_cell_was_queued_still_gets_its_result_and_the_command_runs_once() {
    let w = World::plain();
    std::fs::write(w.world.join("hang-after-exec-start"), "1 1").unwrap();
    let checker = w.with(Limits { cell: Duration::from_secs(2), ..quick() });
    let command = format!("{}; sleep 1; echo done #remote", w.there_marker());
    let result = checker.run_with(&w.check(&command, 60), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(result.passed && result.place.is_some() && result.output_tail.contains("done"), "{result:?}");
    assert_eq!((w.count("exec-start"), w.ran_there()), (3, 1), "the ask, the run whose caller hung, the run asked again");
}

/// R2-6: an `end` that has to wait behind an earlier cell still gets done inside its limit.
#[test]
fn an_end_that_waits_behind_a_busy_kernel_is_still_done_inside_its_limit() {
    let w = World::plain();
    let pid_file = w.root.join("pid");
    let token = CancelToken::new();
    let for_thread = token.clone();
    let watched = pid_file.clone();
    let busy = w.world.join("busy");
    let canceller = std::thread::spawn(move || {
        wait_for_file(&watched);
        std::fs::write(busy, "3").unwrap();
        for_thread.cancel();
    });
    let began = Instant::now();
    let fault = w.try_run(&format!("echo $$ > {}; sleep 60 #remote", pid_file.display()), 600, &token).err().unwrap();
    canceller.join().unwrap();
    assert_eq!(fault.kind, FaultKind::Cancelled);
    assert!(began.elapsed() >= Duration::from_secs(3), "the end waited behind the busy kernel: {:?}", began.elapsed());
    assert_eq!(w.count("exec-end"), 1);
    assert!(gone(&std::fs::read_to_string(&pid_file).unwrap()), "the command is gone");
}

/// N2 (second review): after a fault once the machine was found, everything nk remembers of it is forgotten: the setup runs again too.
#[test]
fn after_a_fault_the_setup_and_the_runner_are_done_again() {
    let w = World::new(r#", "setup": ["echo x >> $HOME/setups.log"]"#, "");
    assert!(w.run("echo a #remote").place.is_some());
    std::fs::remove_dir_all(w.root.join("machine-root")).unwrap();
    assert!(w.run("echo b #remote").place.is_none());
    std::fs::remove_file(w.state.join("paused")).unwrap();
    assert!(w.run("echo c #remote").place.is_some());
    let lines = std::fs::read_to_string(w.world.join("machines/nk-test/setups.log")).unwrap().lines().count();
    assert_eq!(lines, 2, "the setup ran again on the machine that lost its files");
}

/// N4: the cell file is made for its owner alone.
#[test]
fn a_cell_file_is_made_with_no_access_for_anyone_else() {
    let w = World::plain();
    assert!(w.run("echo a #remote").place.is_some());
    for sub in ["exec-root", "exec-start"] {
        assert_eq!(std::fs::read_to_string(w.world.join(format!("cell-mode-{sub}"))).unwrap().trim(), "600", "{sub}");
    }
}

/// N6 (second review): a cell is copied when the call is made: a call that is lost at once still has its cell run, even though nk
/// removed its own file long before the kernel got to it.
#[test]
fn a_cell_whose_call_was_lost_still_runs_though_its_file_is_gone() {
    let w = World::plain();
    std::fs::write(w.world.join("lose-exec-root"), "once").unwrap();
    std::fs::write(w.world.join("busy"), "2").unwrap();
    let here = w.run("echo x #remote");
    assert!(here.place.is_none(), "the lost call is a fault: {here:?}");
    for _ in 0..200 {
        if w.root.join("machine-root").is_dir() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(w.root.join("machine-root").is_dir(), "the cell ran after its caller was gone and its file removed");
}

/// Rule 12: the machine is stopped past the idle limit, and not while the lock is held or the last use is recent; `stop_now` stops it by hand.
#[test]
fn the_machine_is_stopped_past_the_idle_limit_and_not_while_the_lock_is_held_or_the_last_use_is_recent() {
    let w = World::new("", r#", "idle_stop_minutes": 10"#);
    assert_eq!(w.checker.remote().stop_if_idle(u64::MAX / 4).unwrap(), IdleStop::NotDue, "never used by this nk: nothing to judge");
    assert!(w.run("echo ok #remote").place.is_some());
    let used = State::new(&w.state).last_use_ms().unwrap();
    let remote = w.checker.remote();
    assert_eq!(remote.stop_if_idle(used + 9 * 60_000).unwrap(), IdleStop::NotDue, "used 9 minutes ago");
    assert!(w.machine_up());
    let held = State::new(&w.state).try_lock().unwrap().unwrap();
    assert_eq!(remote.stop_if_idle(used + 11 * 60_000).unwrap(), IdleStop::Busy, "a check holds the lock");
    assert!(w.machine_up());
    drop(held);
    assert_eq!(remote.stop_if_idle(used + 11 * 60_000).unwrap(), IdleStop::Stopped);
    assert!(!w.machine_up());
    assert_eq!(State::new(&w.state).last_use_ms(), None);
    assert_eq!(remote.stop_if_idle(used + 12 * 60_000).unwrap(), IdleStop::NotDue, "once stopped it is not stopped again");
    assert_eq!(remote.stop_now(Duration::from_secs(2)).unwrap(), StopOutcome::NotRunning);
    // A stop that fails is said, and tried again on a later turn.
    assert!(w.run("echo ok #remote").place.is_some());
    std::fs::write(w.world.join("fail-stop"), "").unwrap();
    let used = State::new(&w.state).last_use_ms().unwrap();
    assert!(matches!(remote.stop_if_idle(used + 11 * 60_000).unwrap(), IdleStop::Failed(_)));
    assert!(State::new(&w.state).last_use_ms().is_some(), "it is tried again");
    assert!(remote.stop_now(Duration::from_secs(2)).is_err());
}

/// W7: the last use is read again once the lock is held: a check that used the machine after the first look makes it not due.
#[test]
fn a_use_between_the_first_look_and_the_lock_makes_the_machine_not_due_for_a_stop() {
    let w = World::new("", r#", "idle_stop_minutes": 10"#);
    assert!(w.run("echo ok #remote").place.is_some());
    let used = State::new(&w.state).last_use_ms().unwrap();
    let remote = w.checker.remote();
    // By the first reading the machine is idle (used 12 minutes ago); a check uses it after that look and before the lock is taken: the
    // second reading, with the lock held, sees it and the machine is not stopped.
    let now = used + 12 * 60_000;
    let state = State::new(&w.state);
    assert_eq!(remote.stop_if_idle_with(now, &|| state.touch_use(now - 1000)).unwrap(), IdleStop::NotDue);
    assert!(w.machine_up(), "a machine that was just used is not stopped");
    // And with no use in between, the same look stops it.
    state.touch_use(used);
    assert_eq!(remote.stop_if_idle_with(now, &|| {}).unwrap(), IdleStop::Stopped);
}

#[path = "remote_check_rules_tests.rs"]
mod remote_check_rules_tests;

#[path = "workspace_content_sync_tests.rs"]
mod workspace_content_sync_tests;

#[path = "parallel_check_tests.rs"]
mod parallel_check_tests;

#[path = "manifest_send_tests.rs"]
mod manifest_send_tests;

#[path = "placement_safety_tests.rs"]
mod placement_safety_tests;

/// Rule 11 and 12: a check that is not sent (everything here) never touches the machine's state: no last use, no lock.
#[test]
fn a_check_that_runs_here_leaves_the_machines_state_alone() {
    let w = World::plain();
    assert!(w.run("echo here").place.is_none());
    assert_eq!(State::new(&w.state).last_use_ms(), None);
    assert!(w.calls().is_empty());
}
