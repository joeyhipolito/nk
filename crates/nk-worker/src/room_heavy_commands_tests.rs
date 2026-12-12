//! A worker's own heavy commands can take room. The sandbox opens the room's folder and
//! nothing else new, the standing rule tells the worker to use `nk room run`, and `nk` is on the
//! worker's `PATH`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::command::{self, HEAVY_COMMAND_RULE};
use crate::confine::Plan;
use crate::{ClaudeWriteSandbox, ProcessWorker, WorkerConfig, path_with_nk, report, room_environment};
use nk_core::{CancelToken, Event, EventKind, EventSink, Fault, Outcome, PhaseId, RunId, Runtime, Tier, WorkRequest, Worker, WorkerExit};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A home folder like the person's: the engine's folders, the secrets, and the workspace of the attempt.
struct Home {
    _dir: tempfile::TempDir,
    root: PathBuf,
    room: PathBuf,
    own: PathBuf,
}

fn home() -> Home {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for folder in [".alluka/engine/room/slots", ".alluka/engine/room/tickets", ".alluka/engine/runs/run_a", ".alluka/engine/worktrees/run_a/repo", ".alluka/secrets", ".alluka/bin"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    fs::write(root.join(".alluka/engine/room/slots/slot-0.lock"), "1\n").unwrap();
    fs::write(root.join(".alluka/engine/room/room.json"), "{\"heavy_slots\": 1}\n").unwrap();
    let (room, own) = (root.join(".alluka/engine/room"), root.join(".alluka/engine/worktrees/run_a/repo"));
    Home { _dir: dir, root, room, own }
}

fn config(home: &Home, runtime_sandbox_off: bool) -> WorkerConfig {
    WorkerConfig {
        hidden_home: Some(home.root.clone()),
        unreadable_paths: Vec::new(),
        discover_tool_caches: false,
        room_dir: Some(home.room.clone()),
        claude_write_sandbox: if runtime_sandbox_off { ClaudeWriteSandbox::Off } else { ClaudeWriteSandbox::Confined },
        ..WorkerConfig::default()
    }
}

fn request(runtime: Runtime, workdir: &Path, may_write: bool) -> WorkRequest {
    WorkRequest {
        run: RunId::from("run_w36"),
        phase: PhaseId::from("build"),
        attempt: 1,
        workdir: workdir.to_path_buf(),
        prompt: "do the thing".into(),
        runtime,
        model: String::new(),
        tier: Tier::Work,
        timeout: Duration::from_secs(20),
        may_write,
        resume_session: None,
        skills: Vec::new(),
    }
}

/// The plan an attempt of `runtime` in the home's workspace is given, made as a real attempt makes it.
fn plan_of(home: &Home, runtime: Runtime) -> (WorkerConfig, Plan) {
    let attempt = config(home, false).for_attempt(runtime, &home.own).unwrap();
    let plan = report::plan_for(&attempt, runtime, true, &home.own).plan;
    (attempt, plan)
}

#[test]
fn the_codex_profile_allows_the_rooms_folder_and_still_refuses_the_runs_and_the_secrets() {
    let h = home();
    let (attempt, plan) = plan_of(&h, Runtime::Codex);
    let args = command::invocation(&attempt, &request(Runtime::Codex, &h.own, true), "", None, &[], &plan).args;
    let table = args.iter().find(|a| a.starts_with("permissions.nk-worker.filesystem=")).expect("the profile's table").clone();
    let room = h.room.display().to_string();
    // Only what a worker's `nk room run` writes: the slots and the tickets. The room's folder as a whole, and so its
    // settings file `room.json`, are not writable (a worker that could write them could turn the room off for the Mac).
    for writable in ["slots", "tickets"] {
        assert!(table.contains(&format!("\"{room}/{writable}\"=\"write\"")), "{writable} is writable: {table}");
    }
    for never in [room.clone(), format!("{room}/room.json")] {
        assert!(!table.contains(&format!("\"{never}\"=\"write\"")), "{never} is not writable: {table}");
    }
    for refused in [".alluka/engine/runs", ".alluka/secrets"] {
        let path = h.root.join(refused).display().to_string();
        assert!(table.contains(&format!("\"{path}\"=\"deny\"")), "{refused} is still refused: {table}");
    }
    assert!(!table.contains(&format!("\"{room}\"=\"deny\"")), "the room is not hidden from a worker that is granted it: {table}");
    assert!(!attempt.unreadable_paths.contains(&h.room), "the hidden list leaves the granted room readable");
    assert!(!plan.codex_writable.contains(&h.room), "and the room is not one of the writable roots");
}

#[test]
fn a_worker_that_is_not_granted_the_room_cannot_read_it_either() {
    let h = home();
    let mut cfg = config(&h, false);
    cfg.room_dir = None;
    let hidden = cfg.for_attempt(Runtime::Claude, &h.own).unwrap().unreadable_paths;
    assert!(hidden.contains(&h.room), "with no grant the room's folder is hidden like the rest of the engine's: {hidden:?}");
    let granted = config(&h, false).for_attempt(Runtime::Claude, &h.own).unwrap().unreadable_paths;
    assert!(!granted.contains(&h.room), "with the grant it is readable: {granted:?}");
    assert!(granted.contains(&h.root.join(".alluka/engine/runs")), "and the runs stay hidden: {granted:?}");
}

#[test]
fn the_claude_sandbox_allows_the_rooms_folder_and_still_refuses_the_runs_and_the_secrets() {
    let h = home();
    let (attempt, plan) = plan_of(&h, Runtime::Claude);
    let args = command::invocation(&attempt, &request(Runtime::Claude, &h.own, true), "", None, &[], &plan).args;
    let settings: serde_json::Value = serde_json::from_str(&args[args.iter().position(|a| a == "--settings").unwrap() + 1]).unwrap();
    let list = |value: &serde_json::Value| value.as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect::<Vec<_>>();
    let room = h.room.display().to_string();
    let (slots, tickets) = (format!("{room}/slots"), format!("{room}/tickets"));
    let (shell, tools) = (list(&settings["sandbox"]["filesystem"]["allowWrite"]), list(&settings["permissions"]["additionalDirectories"]));
    for (who, writable) in [("the shell", &shell), ("the file tools", &tools)] {
        assert!(writable.contains(&slots) && writable.contains(&tickets), "{who} may write the slots and the tickets: {settings}");
        assert!(!writable.contains(&room) && !writable.contains(&format!("{room}/room.json")), "{who} may not write the room's settings: {settings}");
    }
    let denied = list(&settings["sandbox"]["filesystem"]["denyRead"]);
    for refused in [".alluka/engine/runs", ".alluka/secrets"] {
        assert!(denied.contains(&h.root.join(refused).display().to_string()), "{refused} is still unreadable: {denied:?}");
    }
    assert!(!denied.contains(&room), "the room is readable: {denied:?}");
}

#[test]
fn a_room_that_is_not_there_or_is_not_set_gives_no_grant_and_the_report_names_the_grant_when_there_is_one() {
    let h = home();
    let mut cfg = config(&h, false);
    cfg.room_dir = None;
    assert!(report::plan_for(&cfg, Runtime::Codex, true, &h.own).plan.room.is_empty(), "no room set, nothing granted");
    cfg.room_dir = Some(h.root.join("no-such-room"));
    assert!(report::plan_for(&cfg, Runtime::Codex, true, &h.own).plan.room.is_empty(), "a folder that is not there is not granted");
    cfg.room_dir = Some(h.room.clone());
    let writable = report::confinement_report(&cfg, &h.own, Runtime::Claude).writable_folders;
    assert!(writable.contains(&h.room.join("slots")) && writable.contains(&h.room.join("tickets")), "the report says what is granted: {writable:?}");
    assert!(!writable.contains(&h.room), "and not the room's folder as a whole: {writable:?}");
    // A read-only worker has nothing writable, the room included.
    assert!(report::plan_for(&cfg, Runtime::Claude, false, &h.own).plan.room.is_empty());
}

#[test]
fn a_room_folder_that_is_relative_the_home_folder_or_holds_the_engines_own_things_is_never_granted() {
    let h = home();
    let mut cfg = config(&h, false);
    // A relative path would mean a private room in the worker's own workspace.
    cfg.room_dir = Some(PathBuf::from("room"));
    assert!(cfg.room_grant().is_none(), "a relative room folder is not granted");
    // The home folder.
    cfg.room_dir = Some(h.root.clone());
    assert!(cfg.room_grant().is_none(), "the home folder is not a room");
    // `NK_ROOM_DIR=~/.alluka/engine` has `runs` and the serve settings in it.
    fs::write(h.root.join(".alluka/engine/serve.json"), "{}").unwrap();
    cfg.room_dir = Some(h.root.join(".alluka/engine"));
    assert!(cfg.room_grant().is_none(), "the engine's own folder is not a room");
    assert!(report::plan_for(&cfg, Runtime::Claude, true, &h.own).plan.room.is_empty(), "and nothing of it is writable");
    // A folder with `runs` or `worktrees` in it, whatever it is called.
    let elsewhere = h.root.join("elsewhere");
    fs::create_dir_all(elsewhere.join("slots")).unwrap();
    fs::create_dir_all(elsewhere.join("runs")).unwrap();
    cfg.room_dir = Some(elsewhere.clone());
    assert!(cfg.room_grant().is_none(), "a folder with runs in it is not a room");
    fs::remove_dir(elsewhere.join("runs")).unwrap();
    assert!(cfg.room_grant().is_some(), "without it, it is");
    // A link to the room is followed: what is granted is the real folder.
    let link = h.root.join("link-to-room");
    std::os::unix::fs::symlink(&h.room, &link).unwrap();
    cfg.room_dir = Some(link);
    assert_eq!(cfg.room_grant().map(|g| g.dir), Some(h.room.clone()), "the real path is granted");
}

#[test]
fn the_worker_is_given_the_room_folder_and_the_off_switch_as_the_engine_has_them() {
    let dir = Path::new("/the/room");
    assert_eq!(room_environment(dir, None), [("NK_ROOM_DIR", std::ffi::OsString::from("/the/room"))], "no switch, no NK_ROOM");
    assert_eq!(room_environment(dir, Some("".into())), room_environment(dir, None), "an empty switch is none");
    assert_eq!(
        room_environment(dir, Some("off".into())),
        [("NK_ROOM_DIR", std::ffi::OsString::from("/the/room")), ("NK_ROOM", std::ffi::OsString::from("off"))],
        "NK_ROOM=off reaches the worker as the folder does"
    );
}

#[test]
fn a_worker_that_may_change_files_is_told_to_run_a_build_or_a_test_suite_as_nk_room_run() {
    let cfg = WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Off, ..WorkerConfig::default() };
    for runtime in [Runtime::Claude, Runtime::Codex] {
        let writer = command::invocation(&cfg, &request(runtime, Path::new("/w"), true), "", None, &[], &Plan::default()).stdin;
        assert!(writer.starts_with("do the thing"), "the prompt comes first: {writer}");
        assert!(writer.ends_with(HEAVY_COMMAND_RULE), "and the rule after it: {writer}");
        assert!(writer.contains("`nk room run --wait-secs 90 -- <command>`") && writer.contains("take turns"), "the rule and its reason: {writer}");
        assert!(writer.contains("time limit") && writer.contains("90 seconds"), "and why the wait is short: {writer}");
        let reader = command::invocation(&cfg, &request(runtime, Path::new("/w"), false), "", None, &[], &Plan::default()).stdin;
        assert_eq!(reader, "do the thing", "a read-only worker is not told: it cannot write the room");
        let off = WorkerConfig { heavy_command_rule: false, ..cfg.clone() };
        let probe = command::invocation(&off, &request(runtime, Path::new("/w"), true), "", None, &[], &Plan::default()).stdin;
        assert_eq!(probe, "do the thing", "a probe that builds nothing can leave the rule out");
    }
}

#[test]
fn the_path_gains_the_directory_of_nk_at_the_end_when_it_was_missing_and_is_untouched_when_it_was_there() {
    let dir = tempfile::tempdir().unwrap();
    let nk = dir.path().canonicalize().unwrap().join("nk-here");
    fs::create_dir(&nk).unwrap();
    let nk = nk.as_path();
    let added = path_with_nk(Some("/usr/bin:/bin".as_ref()), Some(nk)).unwrap();
    assert_eq!(added, std::ffi::OsString::from(format!("/usr/bin:/bin:{}", nk.display())), "at the end");
    assert_eq!(path_with_nk(Some(format!("/usr/bin:{}:/bin", nk.display()).as_ref()), Some(nk)), None, "already there");
    assert_eq!(path_with_nk(None, Some(nk)), None, "no PATH is not made into one folder");
    assert_eq!(path_with_nk(Some("/usr/bin".as_ref()), None), None, "no known directory, nothing to add");
    // Only an absolute directory that is there: a relative entry would be looked up in the worker's own workspace, where the
    // repository could put an `nk`; a folder that is not there is no folder to add.
    assert_eq!(path_with_nk(Some("/usr/bin".as_ref()), Some(Path::new("."))), None, "a relative directory is never added");
    assert_eq!(path_with_nk(Some("/usr/bin".as_ref()), Some(Path::new("target/debug"))), None, "nor is a relative path");
    assert_eq!(path_with_nk(Some("/usr/bin".as_ref()), Some(&nk.join("no-such-folder"))), None, "nor one that is not there");
    // What is added is the real path: a link to the folder is followed.
    let via = dir.path().canonicalize().unwrap().join("via");
    std::os::unix::fs::symlink(nk, &via).unwrap();
    assert_eq!(path_with_nk(Some("/usr/bin".as_ref()), Some(&via)).unwrap(), std::ffi::OsString::from(format!("/usr/bin:{}", nk.display())), "the real path");
    // Found through a link too: the same folder by another name is there.
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let path = std::env::join_paths(["/usr/bin".as_ref(), link.as_path()]).unwrap();
    assert_eq!(path_with_nk(Some(&path), Some(&real)), None, "a link to the folder counts");
}

#[derive(Default)]
struct Sink;
impl EventSink for Sink {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        Ok(Event { seq: 1, at_ms: 0, run: RunId::from("run_w36"), phase: phase.cloned(), attempt, kind })
    }
}

#[test]
fn a_started_worker_has_nk_on_its_path_and_finds_the_room_the_sandbox_opened() {
    let h = home();
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("agent");
    fs::write(
        &program,
        "#!/bin/sh\ncat > \"$0.stdin\"\nprintf '%s\\n' \"$PATH\" > \"$0.path\"\nprintf '%s\\n' \"$NK_ROOM_DIR\" > \"$0.room\"\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}'\n",
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = WorkerConfig {
        claude_program: program.clone(),
        claude_write_sandbox: ClaudeWriteSandbox::Off,
        unreadable_paths: Vec::new(),
        discover_tool_caches: false,
        room_dir: Some(h.room.clone()),
        ..WorkerConfig::default()
    };
    let result = ProcessWorker::new(cfg).run(&request(Runtime::Claude, dir.path(), true), &Sink, &CancelToken::new()).unwrap_or_else(|e: Fault| panic!("{e}"));
    assert_eq!(result.exit, WorkerExit::Completed);
    let nk_dir = std::env::current_exe().unwrap().parent().unwrap().canonicalize().unwrap();
    let path = fs::read_to_string(dir.path().join("agent.path")).unwrap();
    assert!(
        std::env::split_paths(path.trim()).any(|folder| folder.is_absolute() && folder.canonicalize().ok().as_ref() == Some(&nk_dir)),
        "the directory of the running nk is on the worker's PATH, as an absolute path: {path}"
    );
    assert_eq!(fs::read_to_string(dir.path().join("agent.room")).unwrap().trim(), h.room.display().to_string(), "NK_ROOM_DIR names the room");
    assert!(fs::read_to_string(dir.path().join("agent.stdin")).unwrap().contains("nk room run --"), "and the rule reached it");
}
