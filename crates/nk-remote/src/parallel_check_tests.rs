//! Several checks on the machine at once, each in a slot of its own (`checks_at_once`, off unless the settings say so). A child of
//! `remote_check_tests`, so it uses the same world: the stand-in tool, a repository, and a checker. Here two (and more) checks of one or two
//! repositories are on the machine at the same moment, in threads, as two runs of the loop would be. No test calls the real `colab` tool.
//! Every wait is a few seconds at most and nothing is left running.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::{AtOnce, Call, CallLock, Called, SlotUse, call_serialized, real, repo_key};
use nk_proc::HeldLock;
use std::os::unix::fs::MetadataExt;

impl World {
    /// Runs a command as a check of `ws` through the world's own checker.
    fn run_via(&self, ws: &Path, command: &str) -> CheckResult {
        run_in(&self.checker, self, ws, command)
    }
}

/// A world whose settings say `checks_at_once` `n`.
fn at_once(n: u32) -> World {
    World::new("", &format!(r#", "checks_at_once": {n}"#))
}

/// The world's checker with the machine's lock and the slots waited for up to 25 s (two checks at once get the machine ready one after
/// the other, and the first of them makes the machine).
fn patient(w: &World) -> RemoteChecker {
    // A check that waits for its result asks the tool again and again, and the tool takes one call at a time from this Mac (rule 8): so a
    // second check's calls wait for the first one's asks, each as long as the poll. A short poll keeps these tests short.
    w.with(Limits { lock_wait: Duration::from_secs(60), result_poll: Duration::from_secs(1), ..quick() })
}

/// Waits up to a minute for a marker that a command on the "machine" writes (the first of two checks may wait for the second one's calls).
fn wait_long(path: &str) {
    for _ in 0..2400 {
        if std::fs::read_to_string(path).is_ok_and(|text| !text.trim().is_empty()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("{path} never appeared");
}

/// A workspace of the world's repository: a git folder with `tracked.txt` and these files, noted as being for that repository.
fn workspace(w: &World, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let ws = w.root.join(name);
    std::fs::create_dir_all(&ws).unwrap();
    git(&ws, &["init", "-q"]);
    std::fs::write(ws.join("tracked.txt"), "tracked\n").unwrap();
    for (file, text) in files {
        let path = ws.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-q", "-m", "one"]);
    w.repos.note(&ws, &w.repo);
    ws
}

/// Runs a command as a check of `ws` through `checker`.
fn run_in(checker: &RemoteChecker, w: &World, ws: &Path, command: &str) -> CheckResult {
    try_in(checker, w, ws, command, &CancelToken::new()).unwrap_or_else(|f| panic!("{f}"))
}

fn try_in(checker: &RemoteChecker, w: &World, ws: &Path, command: &str, cancel: &CancelToken) -> Outcome<CheckResult> {
    checker.run_with(&w.check(command, 150), ws, cancel, &[], &|_, _, _| Ok(()))
}

/// The slot a result's note says the check had on the machine (`... to nk-test (slot 2) in 1.2 s`).
fn slot_of(result: &CheckResult) -> Option<u32> {
    result.notes.iter().find_map(|(_, text)| text.split_once("(slot ").and_then(|(_, rest)| rest.split_once(')')).and_then(|(n, _)| n.parse().ok()))
}

/// A file in the stand-in's world, as the commands that run "on the machine" write their markers there.
fn at(w: &World, name: &str) -> String {
    w.world.join(name).display().to_string()
}

fn state_of(w: &World) -> State {
    State::new(&w.state)
}

/// The key of the world's repository, as the machine's folders are named.
fn key_of(w: &World) -> String {
    repo_key(&real(&w.repo))
}

/// The machine's folder (`remote_root`).
fn machine_root(w: &World) -> PathBuf {
    w.root.join("machine-root")
}

/// A command that says it is up (a marker), waits for the file `go` and passes when it is there. Not a light command.
fn hold(up: &str, go: &str) -> String {
    format!("echo up > {up}; i=0; while [ ! -e {go} ] && [ $i -lt 1000 ]; do sleep 0.1; i=$((i+1)); done; test -e {go} #remote")
}

/// The stand-in's Python running `code` (no double quote, no `$` and no backtick in it).
fn py(code: &str) -> String {
    format!("{} -c \"{}\"", crate::testing::python().display(), code)
}

/// A script that says whether the file named by its first argument is locked (`held`, exit 0) or free (`free`, exit 1).
fn probe_script(w: &World) -> PathBuf {
    let path = w.root.join("probe.py");
    std::fs::write(
        &path,
        "import fcntl, sys\nf = open(sys.argv[1], 'a')\ntry:\n    fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)\nexcept OSError:\n    print('held')\n    sys.exit(0)\nprint('free')\nsys.exit(1)\n",
    )
    .unwrap();
    path
}

/// Every name in the state folder that starts with `prefix`.
fn state_names(w: &World, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&w.state).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(prefix)).collect()).unwrap_or_default();
    names.sort();
    names
}

/// Runs two checks at the same moment, each on a thread of its own, and gives both results.
fn together(checker: &RemoteChecker, w: &World, first: (&Path, &str), second: (&Path, &str)) -> (CheckResult, CheckResult) {
    std::thread::scope(|scope| {
        let a = scope.spawn(|| run_in(checker, w, first.0, first.1));
        let b = scope.spawn(|| run_in(checker, w, second.0, second.1));
        (a.join().unwrap(), b.join().unwrap())
    })
}

// ---------------------------------------------------------------------------------------------------- rule 1

/// Rule 1 (a): 0, 5, 1.5 and `"2"` are refused by name, and so is anything else that is no whole number from 1 to 4; 1 to 4 are accepted;
/// no key means 1.
#[test]
fn checks_at_once_is_a_whole_number_from_1_to_4_refused_by_name_otherwise_and_1_when_not_written() {
    let parse = |more: &str| RemoteSettings::parse(&format!(r#"{{"program": "/bin/colab"{more}}}"#), Path::new("/x/remote.json"));
    assert_eq!(parse("").unwrap().checks_at_once, 1, "no key means 1");
    for n in 1..=4u32 {
        assert_eq!(parse(&format!(r#", "checks_at_once": {n}"#)).unwrap().checks_at_once, n);
    }
    for bad in ["0", "5", "1.5", "\"2\"", "-1", "true", "null", "2.0", "[2]", "100"] {
        let said = parse(&format!(r#", "checks_at_once": {bad}"#)).err().map(|f| f.message).unwrap_or_default();
        assert!(said.contains("`checks_at_once`") && said.contains("from 1 to 4"), "{bad}: {said}");
    }
}

// ---------------------------------------------------------------------------------------------------- rule 2

/// Rule 2 (b): with no key and with 1 nothing changes. After a check there is no `slot-*` and no `call.lock` in the state folder and no
/// folder named for a slot on the machine, the copy is `R/<key>/ws`, and `machine.lock` is held while the command runs (the command, on
/// the "machine", tries the lock file's flock and fails).
#[test]
fn with_no_key_and_with_1_there_is_no_slot_and_no_call_lock_and_the_machine_lock_is_held_while_the_command_runs() {
    for top in ["", r#", "checks_at_once": 1"#] {
        let w = World::new("", top);
        let probe = probe_script(&w);
        let lock = w.state.join("machine.lock");
        let command = format!("{} {} {} #remote", crate::testing::python().display(), probe.display(), lock.display());
        let held = w.run(&command);
        assert!(held.passed && held.place.is_some() && held.output_tail.contains("held"), "{top}: the command saw the machine's lock held: {held:?} {}", notes_text(&held));
        let pwd = w.run("pwd #remote");
        assert!(pwd.output_tail.trim_end().ends_with(&format!("{}/ws", key_of(&w))), "{top}: the old folder `R/<key>/ws`: {}", pwd.output_tail);
        assert!(slot_of(&held).is_none() && !held.notes.iter().any(|(_, t)| t.contains("slot")), "{top}: the note names no slot: {}", notes_text(&held));
        assert!(state_names(&w, "slot-").is_empty(), "{top}: no slot lock or record: {:?}", state_names(&w, "slot-"));
        assert!(!w.state.join("call.lock").exists(), "{top}: no call lock");
        let folders: Vec<String> = std::fs::read_dir(machine_root(&w)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        let slot_folder = |name: &String| name.rsplit_once("-s").is_some_and(|(_, tail)| !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()));
        assert!(!folders.iter().any(slot_folder), "{top}: no folder for a slot on the machine: {folders:?}");
        assert!(folders.contains(&key_of(&w)), "{top}: {folders:?}");
        assert!(w.checker.remote().slot_views().is_empty(), "{top}: no slots to show");
    }
}

// ---------------------------------------------------------------------------------------------------- rule 3

/// Rule 3 (c): with 2, two checks of two workspaces of one repository are on the machine at the same moment: each command waits until it
/// sees a marker the other writes after it started, so neither can pass alone. A file with different bytes in the two workspaces is read by
/// each command as its own. The two ran in two different folders, and neither is `R/<key>/ws`.
#[test]
fn two_checks_of_one_repository_are_on_the_machine_at_once_each_in_a_folder_of_its_own() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let (mark_a, mark_b) = (at(&w, "up-a"), at(&w, "up-b"));
    let meet = |mine: &str, other: &str, text: &str| {
        format!("echo up > {mine}; i=0; while [ ! -e {other} ] && [ $i -lt 1000 ]; do sleep 0.1; i=$((i+1)); done; test -e {other} && test \"$(cat f.txt)\" = {text} && pwd #remote")
    };
    let (a, b) = together(&patient(&w), &w, (&one, &meet(&mark_a, &mark_b, "one")), (&two, &meet(&mark_b, &mark_a, "two")));
    assert!(a.passed && a.place.is_some(), "{a:?} {}", notes_text(&a));
    assert!(b.passed && b.place.is_some(), "{b:?} {}", notes_text(&b));
    let (folder_a, folder_b) = (a.output_tail.trim().to_string(), b.output_tail.trim().to_string());
    assert_ne!(folder_a, folder_b, "two folders");
    let key = key_of(&w);
    for folder in [&folder_a, &folder_b] {
        assert!(folder.contains(&format!("{key}-s")) && folder.ends_with("/ws"), "a slot's folder: {folder}");
        assert!(!folder.ends_with(&format!("{key}/ws")), "never the old folder: {folder}");
    }
    assert_eq!({ let mut slots = vec![slot_of(&a), slot_of(&b)]; slots.sort(); slots }, vec![Some(1), Some(2)], "two slots: {} / {}", notes_text(&a), notes_text(&b));
    assert!(!machine_root(&w).join(&key).exists(), "the old way's folder was never made");
}

/// Rule 3 (d), which slot: a workspace's second check goes back to its slot while the other slot is free too, and a file of it keeps the
/// time the machine gave it (nothing was written again); with its slot held by another check it takes the other.
#[test]
fn a_workspace_goes_back_to_its_own_slot_and_takes_the_other_when_its_own_is_held() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let show = format!("{} #remote", py("import os;print(os.stat('f.txt').st_mtime_ns)"));
    let state = state_of(&w);
    // `one` is the first there: slot 1. Then, with slot 1 held, `two` has to take slot 2.
    let first = w.run_via(&one, &show);
    assert_eq!(slot_of(&first), Some(1), "{}", notes_text(&first));
    let held = state.try_slot(1).unwrap().expect("slot 1 is free between checks");
    let second = w.run_via(&two, &show);
    assert_eq!(slot_of(&second), Some(2), "slot 1 was held: {}", notes_text(&second));
    drop(held);
    // Both are free now: `two` goes back to slot 2 (not the lowest), and its file was not written again.
    let again = w.run_via(&two, &show);
    assert_eq!(slot_of(&again), Some(2), "{}", notes_text(&again));
    assert_eq!(again.output_tail.trim(), second.output_tail.trim(), "the file kept the time the machine gave it");
    // `one` goes back to slot 1 the same way.
    let back = w.run_via(&one, &show);
    assert_eq!(slot_of(&back), Some(1));
    assert_eq!(back.output_tail.trim(), first.output_tail.trim());
    // With its own slot held, `two` takes the other one.
    let held = state.try_slot(2).unwrap().expect("slot 2 is free between checks");
    let other = w.run_via(&two, &show);
    assert_eq!(slot_of(&other), Some(1), "its own slot (2) was held: {}", notes_text(&other));
    drop(held);
}

/// Rule 3 (d), the third order: a workspace that was never there takes the slot that holds a copy of its repository before an empty one,
/// though the empty one is lower.
#[test]
fn a_workspace_that_was_never_there_takes_the_slot_with_a_copy_of_its_repository_before_an_empty_one() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let three = workspace(&w, "three", &[("f.txt", "three")]);
    let state = state_of(&w);
    let held = state.try_slot(1).unwrap().expect("free");
    let first = w.run_via(&one, "echo a #remote");
    assert_eq!(slot_of(&first), Some(2), "slot 1 was held: {}", notes_text(&first));
    drop(held);
    let new = w.run_via(&three, "echo b #remote");
    assert_eq!(slot_of(&new), Some(2), "slot 2 holds a copy of this repository and slot 1 is empty: {}", notes_text(&new));
}

/// Rule 3 (e), no slot free: a third check with 2 slots waits and takes the slot that comes free.
#[test]
fn a_check_with_no_slot_free_waits_and_takes_the_slot_that_comes_free() {
    let w = at_once(2);
    let state = state_of(&w);
    let (one, two) = (state.try_slot(1).unwrap().unwrap(), state.try_slot(2).unwrap().unwrap());
    let checker = patient(&w);
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| run_in(&checker, &w, &w.ws, "echo waited #remote"));
        std::thread::sleep(Duration::from_millis(700));
        assert!(!waiting.is_finished(), "it is waiting for a slot");
        assert!(w.calls().is_empty(), "and has asked the machine nothing");
        drop(two);
        let result = waiting.join().unwrap();
        assert!(result.passed && result.place.is_some(), "{result:?} {}", notes_text(&result));
        assert_eq!(slot_of(&result), Some(2), "the one that came free: {}", notes_text(&result));
    });
    drop(one);
}

/// Rule 3 (e): with the wait limit made short, a check that finds no slot runs here with the busy note and the count, and no pause is written.
#[test]
fn a_check_that_finds_no_slot_for_the_whole_wait_runs_here_with_the_busy_note_and_nothing_is_paused() {
    let w = at_once(2);
    let state = state_of(&w);
    let _held = (state.try_slot(1).unwrap().unwrap(), state.try_slot(2).unwrap().unwrap());
    let checker = w.with(Limits { lock_wait: Duration::from_secs(1), ..quick() });
    let began = Instant::now();
    let result = run_in(&checker, &w, &w.ws, "echo here #remote");
    assert!(result.passed && result.place.is_none(), "{result:?}");
    assert!(began.elapsed() >= Duration::from_secs(1) && began.elapsed() < Duration::from_secs(8), "{:?}", began.elapsed());
    let text = notes_text(&result);
    assert!(text.contains("Info") && text.contains("ran here: waited 1 s for another check to finish on the machine"), "today's busy note: {text}");
    assert_eq!(w.counts().ran_here_busy, 1, "and the count");
    assert!(!w.state.join("paused").exists(), "nothing is paused");
    assert!(w.calls().is_empty(), "the machine was asked nothing");
}

/// Rule 3 (e): a cancel while a check waits for a slot is the fault a local check gives, and makes no call.
#[test]
fn a_cancel_while_waiting_for_a_slot_is_the_local_fault_and_makes_no_call() {
    let w = at_once(2);
    let state = state_of(&w);
    let _held = (state.try_slot(1).unwrap().unwrap(), state.try_slot(2).unwrap().unwrap());
    let checker = patient(&w);
    let token = CancelToken::new();
    let waiter = token.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        waiter.cancel();
    });
    let began = Instant::now();
    let fault = try_in(&checker, &w, &w.ws, "echo never #remote", &token).expect_err("a cancelled check is a fault");
    assert_eq!(fault.kind, FaultKind::Cancelled, "{fault:?}");
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(w.calls().is_empty(), "no call was made");
}

/// Rule 3 (f), two repositories: a check of each at the same moment, in two slots (slots are the machine's, not a repository's).
#[test]
fn checks_of_two_repositories_are_on_the_machine_at_once_in_two_slots() {
    let other_repo = tempfile::tempdir().unwrap();
    let rule = format!(r##"}}, {{"repo": "{}", "send_when": ["#remote"]"##, other_repo.path().display());
    let w = World::new(&rule, r#", "checks_at_once": 2"#);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let elsewhere = w.root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    git(&elsewhere, &["init", "-q"]);
    std::fs::write(elsewhere.join("f.txt"), "elsewhere").unwrap();
    git(&elsewhere, &["add", "."]);
    git(&elsewhere, &["commit", "-q", "-m", "x"]);
    w.repos.note(&elsewhere, other_repo.path());
    let (mark_a, mark_b) = (at(&w, "up-a"), at(&w, "up-b"));
    let meet = |mine: &str, other: &str| format!("echo up > {mine}; i=0; while [ ! -e {other} ] && [ $i -lt 1000 ]; do sleep 0.1; i=$((i+1)); done; test -e {other} && pwd #remote");
    let (a, b) = together(&patient(&w), &w, (&one, &meet(&mark_a, &mark_b)), (&elsewhere, &meet(&mark_b, &mark_a)));
    assert!(a.passed && a.place.is_some(), "{a:?} {}", notes_text(&a));
    assert!(b.passed && b.place.is_some(), "{b:?} {}", notes_text(&b));
    assert_eq!({ let mut slots = vec![slot_of(&a), slot_of(&b)]; slots.sort(); slots }, vec![Some(1), Some(2)]);
    let (key_a, key_b) = (key_of(&w), repo_key(&real(other_repo.path())));
    assert!(a.output_tail.contains(&format!("{key_a}-s")) && b.output_tail.contains(&format!("{key_b}-s")), "each in the folder of its own repository: {} / {}", a.output_tail, b.output_tail);
}

// ---------------------------------------------------------------------------------------------------- rule 4

/// Rule 4 (g), extra files: an extra file changes; two checks start together; each command reads the NEW bytes at the Mac's absolute path
/// (as the stand-in maps it). The file was uploaded and moved while the machine's lock was held, and its record on this Mac was written
/// only after.
#[test]
fn an_extra_file_that_changed_is_in_place_for_both_of_two_checks_that_start_together() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data.bin");
    std::fs::write(&data, "version one").unwrap();
    let w = World::new(&format!(r#", "extra_files": ["{}"]"#, data.display()), r#", "checks_at_once": 2"#);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let checker = patient(&w);
    let read = format!("test \"$(cat \"$NK_RUNNER_FS_ROOT{}\")\" = \"version one\" #remote", data.display());
    assert!(run_in(&checker, &w, &one, &read).passed, "the first version is in place");
    std::fs::write(&data, "version two, longer").unwrap();
    let want = |tag: &str| format!("echo {tag}; test \"$(cat \"$NK_RUNNER_FS_ROOT{}\")\" = \"version two, longer\" #remote", data.display());
    let (a, b) = together(&checker, &w, (&one, &want("a")), (&two, &want("b")));
    assert!(a.passed && a.place.is_some(), "{a:?} {}", notes_text(&a));
    assert!(b.passed && b.place.is_some(), "{b:?} {}", notes_text(&b));
    let uploads = std::fs::read_to_string(w.world.join("calls.log")).unwrap().lines().filter(|l| l.contains("/in-")).count();
    assert_eq!(uploads, 2, "the extra file was uploaded once for version one and once for version two, not once for each check");
}

/// Rule 4 (g), what a job in a slot removes: it removes the other archives of its own slot's name and nothing else. A fresh `in-*` holding
/// file, an archive named for another slot and an archive of the old way, all planted, are still there after a job in a slot ran; its own
/// slot's stale archive is gone. A holding file over an hour old is removed by the getting ready that moves a file.
#[test]
fn a_job_in_a_slot_removes_only_its_own_slots_archives_and_never_a_holding_file() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data.bin");
    std::fs::write(&data, "version one").unwrap();
    let w = World::new(&format!(r#", "extra_files": ["{}"]"#, data.display()), r#", "checks_at_once": 2"#);
    assert!(w.run("echo first #remote").passed, "the machine is there, and its folder");
    let (root, key) = (machine_root(&w), key_of(&w));
    let planted = ["in-fresh-planted".to_string(), format!("{key}-s2.planted.incoming.tar"), format!("{key}.planted.incoming.tar"), format!("{key}-s1.stale.incoming.tar")];
    for name in &planted {
        std::fs::write(root.join(name), "planted").unwrap();
    }
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
    std::fs::write(root.join("in-stale-planted"), "planted").unwrap();
    std::fs::File::options().write(true).open(root.join("in-stale-planted")).unwrap().set_modified(long_ago).unwrap();
    let second = w.run("echo second #remote");
    assert_eq!(slot_of(&second), Some(1), "{}", notes_text(&second));
    assert!(root.join("in-fresh-planted").exists(), "a holding file belongs to whoever holds the machine's lock");
    assert!(root.join(format!("{key}-s2.planted.incoming.tar")).exists(), "another slot's archive");
    assert!(root.join(format!("{key}.planted.incoming.tar")).exists(), "the old way's archive");
    assert!(!root.join(format!("{key}-s1.stale.incoming.tar")).exists(), "its own slot's other archive is removed");
    assert!(root.join("in-stale-planted").exists(), "no move was needed, so the getting ready did not sweep");
    // A changed extra file makes the getting ready move a file: that job may remove what is over an hour old, and only that.
    std::fs::write(&data, "version two, longer").unwrap();
    assert!(w.run("echo third #remote").passed);
    assert!(!root.join("in-stale-planted").exists(), "over an hour old: swept by the getting ready");
    assert!(root.join("in-fresh-planted").exists(), "a fresh one is not");
}

/// Rule 4 (h), links: a link that points right keeps its inode over two jobs; a link that must change is replaced in one step, so that a
/// reader that polls it never finds it missing.
#[test]
fn a_link_that_points_right_is_left_alone_and_one_that_must_change_is_never_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data.bin");
    std::fs::write(&data, "version one").unwrap();
    let w = World::new(&format!(r#", "extra_files": ["{}"]"#, data.display()), r#", "checks_at_once": 2"#);
    assert!(w.run("echo a #remote").passed);
    let link = w.world.join("fs").join(data.strip_prefix("/").unwrap());
    let before = std::fs::symlink_metadata(&link).unwrap();
    assert!(before.file_type().is_symlink());
    assert!(w.run("echo b #remote").passed);
    assert_eq!(std::fs::symlink_metadata(&link).unwrap().ino(), before.ino(), "left alone over two jobs");

    // A link that must change: the runner's own function, called again and again while another thread polls the path.
    let driver = w.root.join("drive.py");
    std::fs::write(
        &driver,
        // After every call that changes a name (remove, unlink, symlink, replace, rename) the link's path must still be there: that is what a
        // reader that polls it would need, and it does not depend on where a polling thread happens to land.
        "import importlib.util, os, sys\nspec = importlib.util.spec_from_file_location('nkr', sys.argv[1])\nm = importlib.util.module_from_spec(spec)\nspec.loader.exec_module(m)\npath = sys.argv[3]\nmissing = []\ndef watch(name):\n    real = getattr(os, name)\n    def wrapped(*a, **k):\n        r = real(*a, **k)\n        if not os.path.lexists(path):\n            missing.append(name)\n        return r\n    setattr(os, name, wrapped)\nfor n in ('remove', 'unlink', 'symlink', 'replace', 'rename'):\n    watch(n)\nm.apply_moves_and_links({'root': sys.argv[2], 'moves': [], 'links': [{'path': path, 'copy': sys.argv[4]}]})\nif missing:\n    print('MISSING after', missing)\n    sys.exit(3)\n",
    )
    .unwrap();
    let runner = w.root.join("nk-runner.py");
    std::fs::write(&runner, crate::RUNNER).unwrap();
    let (root, path) = (w.root.join("files-root"), w.root.join("shared-link"));
    let (copy, other) = (root.join("files").join("copy"), root.join("files").join("other"));
    std::fs::create_dir_all(root.join("files")).unwrap();
    let swap = |target: &Path| {
        // Made beside and renamed over, so that the test's own change never leaves the path missing either.
        let beside = w.root.join("beside-link");
        let _ = std::fs::remove_file(&beside);
        std::os::unix::fs::symlink(target, &beside).unwrap();
        std::fs::rename(&beside, &path).unwrap();
    };
    swap(&other);
    for _ in 0..5 {
        swap(&other);
        let out = Command::new(crate::testing::python()).args([driver.as_os_str(), runner.as_os_str(), root.as_os_str(), path.as_os_str(), copy.as_os_str()]).output().unwrap();
        assert!(out.status.success(), "the link was missing while it changed: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_link(&path).unwrap(), copy, "it points where it should after each job");
    }
}

/// Rule 4 (i), setup: two checks of one repository start together on a new machine with 2 slots; the setup command ran once.
#[test]
fn two_checks_that_start_together_on_a_new_machine_run_the_setup_once() {
    let w = World::new("", r#", "checks_at_once": 2"#);
    // The rule's setup is written after the world exists, since it names a file in the world.
    let text = std::fs::read_to_string(w.root.join("cfg").join("remote.json")).unwrap();
    let with_setup = text.replace(r##""send_when": ["#remote"]"##, &format!(r##""send_when": ["#remote"], "setup": ["echo ran >> {}"]"##, at(&w, "setup.log")));
    let settings = RemoteSettings::parse(&with_setup, &w.root.join("cfg").join("remote.json")).unwrap();
    let remote = Remote::new(Arc::new(settings)).with_limits(Limits { lock_wait: Duration::from_secs(25), ..quick() });
    let checker = RemoteChecker::new(ProcessChecker::new(), remote, w.repos.clone());
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let (a, b) = together(&checker, &w, (&one, "sleep 0.2; echo a #remote"), (&two, "sleep 0.2; echo b #remote"));
    assert!(a.passed && a.place.is_some(), "{a:?} {}", notes_text(&a));
    assert!(b.passed && b.place.is_some(), "{b:?} {}", notes_text(&b));
    assert_eq!(std::fs::read_to_string(w.world.join("setup.log")).unwrap().lines().count(), 1, "the setup command ran once");
}

/// Rule 4 (j), the lock: while one check's command runs in its slot, `machine.lock` is free (a test takes it) and the slot is held;
/// the command itself sees the machine's lock free.
#[test]
fn the_machines_lock_is_free_while_a_check_runs_in_its_slot() {
    let w = at_once(2);
    let probe = probe_script(&w);
    let (up, go) = (at(&w, "up"), at(&w, "go"));
    let probing = format!("echo up > {up}; i=0; while [ ! -e {go} ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; ! {} {} {} #remote", crate::testing::python().display(), probe.display(), w.state.join("machine.lock").display());
    let state = state_of(&w);
    let checker = patient(&w);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| run_in(&checker, &w, &w.ws, &probing));
        wait_for_file(Path::new(&up));
        let lock = state.try_lock().unwrap();
        assert!(lock.is_some(), "the machine's lock is free while the command runs");
        assert!(state.try_slot(1).unwrap().is_none(), "and the slot is held");
        drop(lock);
        std::fs::write(&go, "go").unwrap();
        let result = running.join().unwrap();
        assert!(result.passed && result.place.is_some(), "the command saw the lock free: {result:?} {}", notes_text(&result));
    });
    assert!(state.try_slot(1).unwrap().is_some(), "the slot is given back when the result is in");
}

/// Rule 4 (j), the other half: while a test holds `machine.lock`, a check with 2 slots has its slot and waits to get the machine ready; past
/// the limit it gives its slot back (the slot lock is free again) and runs here.
#[test]
fn a_check_waits_for_the_machines_lock_with_its_slot_and_gives_the_slot_back_when_it_runs_here() {
    let w = at_once(2);
    let state = state_of(&w);
    let held = state.try_lock().unwrap().expect("free");
    let checker = w.with(Limits { lock_wait: Duration::from_secs(2), ..quick() });
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| run_in(&checker, &w, &w.ws, "echo here #remote"));
        std::thread::sleep(Duration::from_millis(700));
        assert!(!waiting.is_finished(), "it is waiting for the machine's lock");
        assert!(state.try_slot(1).unwrap().is_none(), "with its slot");
        assert!(w.calls().is_empty(), "and has asked the machine nothing");
        let result = waiting.join().unwrap();
        assert!(result.passed && result.place.is_none(), "{result:?}");
        assert!(notes_text(&result).contains("waited 2 s for another check to finish on the machine"), "{}", notes_text(&result));
    });
    assert!(state.try_slot(1).unwrap().is_some() && state.try_slot(2).unwrap().is_some(), "the slot was given back");
    assert_eq!(w.counts().ran_here_busy, 1);
    assert!(!w.state.join("paused").exists(), "nothing is paused");
    drop(held);
}

// ---------------------------------------------------------------------------------------------------- rule 6

/// Rule 6 (k): the idle stop with the last use made old says `Busy` while a slot is held and stops once it is free; `nk remote stop`
/// refuses with the line while a slot is held and stops the machine, and forgets the slots' records, when they are free.
#[test]
fn the_machine_is_not_stopped_under_a_check_in_a_slot() {
    let w = at_once(2);
    assert!(w.run("echo a #remote").place.is_some());
    let state = state_of(&w);
    assert!(!state_names(&w, "slot-1-").is_empty(), "the slot's copy is written down: {:?}", state_names(&w, "slot-"));
    state.touch_use(1);
    let remote = w.checker.remote();
    let held = state.try_slot(2).unwrap().expect("free");
    assert_eq!(remote.stop_if_idle(nk_core::now_ms()).unwrap(), IdleStop::Busy, "a slot is held");
    assert!(w.machine_up());
    let refused = remote.stop_now(Duration::from_secs(1)).expect_err("refused while a slot is held");
    assert_eq!(refused.message, "a check is using the machine; waited 1 s for it and did not stop the machine");
    assert!(w.machine_up());
    assert!(state.try_lock().unwrap().is_some(), "and the machine's lock was given back after each try");
    drop(held);
    assert_eq!(remote.stop_if_idle(nk_core::now_ms()).unwrap(), IdleStop::Stopped, "stops once it is free");
    assert!(!w.machine_up());
    assert!(state_names(&w, "slot-").iter().all(|n| n.ends_with(".lock")), "the records are forgotten with the machine, the lock files are not records: {:?}", state_names(&w, "slot-"));
    // `nk remote stop`, with the slots free, stops a machine that is there.
    assert!(w.run("echo b #remote").place.is_some());
    assert_eq!(remote.stop_now(Duration::from_secs(5)).unwrap(), StopOutcome::Stopped);
}

/// Rule 6 (k): the last use moves forward while a slow check waits for its result (the interval is a value the test shortens).
#[test]
fn the_last_use_moves_forward_while_a_slow_check_waits_for_its_result() {
    let w = at_once(2);
    let remote = w.checker.remote().clone().with_limits(Limits { result_poll: Duration::from_secs(1), ..quick() }).with_at_once(AtOnce { touch_every: Duration::from_millis(200), ..AtOnce::default() });
    let checker = RemoteChecker::new(ProcessChecker::new(), remote, w.repos.clone());
    let (up, go) = (at(&w, "up"), at(&w, "go"));
    let state = state_of(&w);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| run_in(&checker, &w, &w.ws, &hold(&up, &go)));
        wait_for_file(Path::new(&up));
        let first = state.last_use_ms().expect("a check wrote the last use");
        std::thread::sleep(Duration::from_millis(2500));
        let later = state.last_use_ms().unwrap();
        assert!(later >= first + 1000, "the last use moved forward while the command ran: {first} then {later}");
        std::fs::write(&go, "go").unwrap();
        assert!(running.join().unwrap().passed);
    });
}

// ---------------------------------------------------------------------------------------------------- rule 7

/// The seconds each ask for a result stayed in the kernel, as the stand-in measured them.
fn result_cell_seconds(w: &World) -> Vec<f64> {
    let text = std::fs::read_to_string(w.world.join("cells.log")).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["kind"] == "result").filter_map(|v| v["seconds"].as_f64()).collect()
}

/// Rule 7 (l): with 2 or more no cell stays in the kernel longer than 3 s (plus what the machine needs to start Python); with 1 the cells of
/// the first remote checks stay as they are (up to 8 s: a command of 5 s is answered by the `start` itself).
#[test]
fn no_cell_stays_in_the_kernel_longer_than_3_seconds_with_slots_and_8_stays_for_1() {
    let slotted = at_once(2);
    let wide = Limits { result_poll: Duration::from_secs(8), ..quick() };
    let checker = slotted.with(wide.clone());
    // 8 s: the start waits its 3 s, then asks for the result wait 3 s each, so that at least one ask is a whole 3 s.
    let result = run_in(&checker, &slotted, &slotted.ws, "sleep 8; echo done #remote");
    assert!(result.passed && result.place.is_some(), "{result:?} {}", notes_text(&result));
    // Only the ask for a result is held to the cap (round 2, W5). Each cell is two starts of Python (the cell, then the runner) and the
    // 3 s, so the bound is 3 s and what the test measures of a start of Python itself (the slowest of five), twice, and a little.
    let started_python = (0..5)
        .map(|_| {
            let began = Instant::now();
            assert!(Command::new(crate::testing::python()).args(["-c", "import json, subprocess, sys"]).status().unwrap().success());
            began.elapsed().as_secs_f64()
        })
        .fold(0.0, f64::max);
    let results = result_cell_seconds(&slotted);
    let longest = results.iter().copied().fold(0.0, f64::max);
    assert!(longest <= 3.0 + 2.0 * started_python + 0.2, "no ask for a result longer than 3 s and the runner's start ({started_python:.3} s each): {results:?}");
    assert!(longest >= 2.5, "a cell did wait its 3 s: {results:?}");
    assert!(slotted.cell_seconds().len() >= 3, "a slow command is answered by a later ask for the result, not by the start alone: {:?}", slotted.cell_seconds());

    let alone = World::plain();
    let checker = alone.with(wide);
    let result = run_in(&checker, &alone, &alone.ws, "sleep 5; echo done #remote");
    assert!(result.passed && result.place.is_some(), "{result:?}");
    assert!(alone.cell_seconds().into_iter().fold(0.0, f64::max) >= 4.8, "with 1 the start waits for the result as before: {:?}", alone.cell_seconds());
}

// ---------------------------------------------------------------------------------------------------- rule 8

/// Rule 8 (m): with 2 and two checks at once, no two calls in the stand-in's record overlap in time.
#[test]
fn with_two_checks_at_once_the_tool_gets_one_call_at_a_time() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let (mark_a, mark_b) = (at(&w, "up-a"), at(&w, "up-b"));
    let meet = |mine: &str, other: &str| format!("echo up > {mine}; i=0; while [ ! -e {other} ] && [ $i -lt 1000 ]; do sleep 0.1; i=$((i+1)); done; test -e {other} #remote");
    let (a, b) = together(&patient(&w), &w, (&one, &meet(&mark_a, &mark_b)), (&two, &meet(&mark_b, &mark_a)));
    assert!(a.passed && a.place.is_some() && b.passed && b.place.is_some(), "{} / {}", notes_text(&a), notes_text(&b));
    let text = std::fs::read_to_string(w.world.join("calls-time.log")).unwrap();
    let mut spans: Vec<(f64, f64, String)> = text.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).map(|v| (v["start"].as_f64().unwrap(), v["end"].as_f64().unwrap(), v["sub"].as_str().unwrap().to_string())).collect();
    spans.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap());
    assert!(spans.len() >= 10, "{spans:?}");
    for pair in spans.windows(2) {
        assert!(pair[0].1 <= pair[1].0, "two calls overlapped in time: {pair:?}");
    }
    assert!(w.state.join("call.lock").exists());
}

/// Rule 8 (m): a call that cannot get `call.lock` within its (shortened) wait counts as not answered (the call is not made), and a cancel
/// ends the wait. With no lock given the call is made as it always was.
#[test]
fn a_call_that_cannot_get_its_turn_is_not_made_and_a_cancel_ends_the_wait() {
    let tmp = tempfile::tempdir().unwrap();
    let lock_path = tmp.path().join("call.lock");
    let held = HeldLock::try_take(&lock_path).unwrap().expect("free");
    let args = vec!["-c".to_string(), format!("touch {}", tmp.path().join("ran").display())];
    let spec = Call { program: Path::new("/bin/sh"), args: &args, stdin: None, dir: None, limit: Duration::from_secs(5), keep_stdout: 64, env: &[] };
    let serial = CallLock { path: &lock_path, wait: Duration::from_millis(500) };
    let began = Instant::now();
    let called = call_serialized(&spec, &CancelToken::new(), &|_, _, _| Ok(()), Some(&serial)).unwrap();
    assert!(matches!(called, Called::NoTurn(ref why) if why.contains("in use by another call")), "{called:?}");
    assert!(began.elapsed() >= Duration::from_millis(500) && began.elapsed() < Duration::from_secs(4));
    assert!(!tmp.path().join("ran").exists(), "the call was not made");

    let token = CancelToken::new();
    let waiter = token.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        waiter.cancel();
    });
    let long = CallLock { path: &lock_path, wait: Duration::from_secs(60) };
    let began = Instant::now();
    let called = call_serialized(&spec, &token, &|_, _, _| Ok(()), Some(&long)).unwrap();
    assert!(matches!(called, Called::Cancelled), "{called:?}");
    assert!(began.elapsed() < Duration::from_secs(4), "a cancel ended the wait");
    assert!(!tmp.path().join("ran").exists());

    // Without a lock the call is made though the file is held; its own limit does not count the wait.
    assert!(matches!(call_serialized(&spec, &CancelToken::new(), &|_, _, _| Ok(()), None).unwrap(), Called::Exited { code: Some(0), .. }));
    drop(held);
    let free = call_serialized(&spec, &CancelToken::new(), &|_, _, _| Ok(()), Some(&serial)).unwrap();
    assert!(matches!(free, Called::Exited { code: Some(0), .. }), "{free:?}");
}

/// Rule 8 (m), through a check (round 2, B1): when the tool is held by another call for the whole wait, the check's first call is not
/// made, and nothing was asked of the machine: so it is not a fault of it. The check runs here with the busy note, the busy count is
/// kept, nothing is paused, and no call reached the tool.
#[test]
fn a_check_whose_calls_get_no_turn_runs_here_with_the_note() {
    let w = at_once(2);
    std::fs::create_dir_all(&w.state).unwrap();
    let _held = HeldLock::try_take(&w.state.join("call.lock")).unwrap().expect("free");
    let remote = w.checker.remote().clone().with_at_once(AtOnce { call_wait: Duration::from_secs(1), ..AtOnce::default() });
    let checker = RemoteChecker::new(ProcessChecker::new(), remote, w.repos.clone());
    let result = run_in(&checker, &w, &w.ws, "echo here #remote");
    assert!(result.passed && result.place.is_none(), "{result:?}");
    assert!(notes_text(&result).contains("Info") && notes_text(&result).contains("ran here: the tool was in use by another call for 1 s"), "{}", notes_text(&result));
    assert_eq!(w.counts().ran_here_busy, 1, "the busy count");
    assert_eq!(w.counts().ran_here_after_fault, 0, "and not a fault");
    assert!(w.calls().is_empty(), "no call reached the tool");
    assert!(state_of(&w).paused(nk_core::now_ms()).is_none(), "nothing is paused: nothing went wrong with the machine");
    assert!(!w.state.join("paused").exists());
}

// ---------------------------------------------------------------------------------------------------- rule 9

/// Rule 9 (n): with two checks at once one faults when its files are put in place (its folder is made unwritable): it runs here with the
/// note; the other is not ended and gives its verdict with its place the machine.
#[test]
fn a_fault_in_one_slot_is_that_checks_fault_and_the_check_in_the_other_slot_gives_its_verdict() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let checker = patient(&w);
    // `one` is put in slot 1 and `two` in slot 2, so that each comes back to its own.
    assert_eq!(slot_of(&run_in(&checker, &w, &one, "echo a #remote")), Some(1));
    let held = state_of(&w).try_slot(1).unwrap().unwrap();
    assert_eq!(slot_of(&run_in(&checker, &w, &two, "echo b #remote")), Some(2));
    drop(held);
    let (key, root) = (key_of(&w), machine_root(&w));
    let folder = root.join(format!("{key}-s1"));
    set_mode(&folder, 0o555);
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            set_mode(&self.0, 0o755);
        }
    }
    let _restore = Restore(folder);
    let (up, go) = (at(&w, "up"), at(&w, "go"));
    std::thread::scope(|scope| {
        let faulty = scope.spawn(|| run_in(&checker, &w, &one, "echo fault-case #remote"));
        let steady = scope.spawn(|| run_in(&checker, &w, &two, &hold(&up, &go)));
        let ran_here = faulty.join().unwrap();
        assert!(ran_here.passed && ran_here.place.is_none(), "it ran here: {ran_here:?}");
        let text = notes_text(&ran_here);
        assert!(text.contains("did not run on nk-test") && text.contains("Permission denied") && text.contains("it ran here"), "{text}");
        std::fs::write(&go, "go").unwrap();
        let there = steady.join().unwrap();
        assert!(there.passed && there.place.as_deref() == Some("nk-test"), "the check in the other slot gave its verdict from the machine: {there:?} {}", notes_text(&there));
    });
    assert_eq!(w.counts().ran_here_after_fault, 1);
    assert!(state_of(&w).paused(nk_core::now_ms()).is_some(), "what a fault does today: new checks are paused");
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Rule 9 (n), a cancel: with two checks at once a cancel of one ends its own command (its marker stops) and the other passes.
#[test]
fn a_cancel_of_one_check_ends_its_own_command_and_no_other() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let checker = patient(&w);
    let (beat_a, beat_b, go) = (at(&w, "beat-a"), at(&w, "beat-b"), at(&w, "go"));
    let beating = |beat: &str| format!("i=0; while [ ! -e {go} ] && [ $i -lt 1000 ]; do echo x >> {beat}; sleep 0.1; i=$((i+1)); done; test -e {go} #remote");
    let token = CancelToken::new();
    std::thread::scope(|scope| {
        let cancelled = scope.spawn(|| try_in(&checker, &w, &one, &beating(&beat_a), &token));
        let other = scope.spawn(|| run_in(&checker, &w, &two, &beating(&beat_b)));
        wait_long(&beat_a);
        wait_long(&beat_b);
        token.cancel();
        let fault = cancelled.join().unwrap().expect_err("a cancelled check is a fault");
        assert_eq!(fault.kind, FaultKind::Cancelled);
        let lines = |path: &str| std::fs::read_to_string(path).unwrap().lines().count();
        let (a1, b1) = (lines(&beat_a), lines(&beat_b));
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(lines(&beat_a), a1, "the cancelled check's command stopped");
        assert!(lines(&beat_b) > b1, "the other one's command goes on");
        std::fs::write(&go, "go").unwrap();
        let result = other.join().unwrap();
        assert!(result.passed && result.place.is_some(), "{result:?} {}", notes_text(&result));
    });
}

// ---------------------------------------------------------------------------------------------------- rule 10

/// Rule 10 (o): a test plays the old way by holding `machine.lock` and running a job with key `<key>` through the runner while a slot's check
/// is in flight: both give their own results, and the old job's `remove_left_behind` removes nothing of the slot's.
#[test]
fn an_old_way_job_beside_a_check_in_a_slot_removes_nothing_of_the_slots() {
    let w = at_once(2);
    let (up, go) = (at(&w, "up"), at(&w, "go"));
    let state = state_of(&w);
    let checker = patient(&w);
    let (root, key) = (machine_root(&w), key_of(&w));
    std::thread::scope(|scope| {
        let in_slot = scope.spawn(|| run_in(&checker, &w, &w.ws, &hold(&up, &go)));
        wait_for_file(Path::new(&up));
        // The old way: the machine's lock for the whole visit, the old key's folder.
        let machine_lock = state.try_lock().unwrap().expect("free while the command runs in its slot");
        let planted = [format!("{key}-s1.planted.incoming.tar"), format!("{key}-s2.planted.incoming.tar")];
        for name in &planted {
            std::fs::write(root.join(name), "of a slot").unwrap();
        }
        std::fs::write(root.join("in-held-by-nobody"), "a holding file").unwrap();
        let sent = w.root.join("old-sent");
        std::fs::create_dir_all(&sent).unwrap();
        std::fs::write(sent.join("old.txt"), "old way").unwrap();
        let archive = root.join(format!("{key}.old.incoming.tar"));
        assert!(Command::new("tar").arg("-cf").arg(&archive).arg("-C").arg(&sent).arg("old.txt").status().unwrap().success());
        let job = serde_json::json!({
            "kind": "run", "id": "oldwayjob", "nonce": "n-old", "root": root.display().to_string(), "key": key, "env": {}, "wait": 8,
            "incoming": archive.display().to_string(), "moves": [], "links": [], "command": "cat old.txt; pwd", "timeout_secs": 30
        });
        // What an older nk puts there: with slots the check's own runner has the name of its hash.
        std::fs::write(root.join("nk-runner.py"), crate::RUNNER).unwrap();
        let mut child = Command::new(crate::testing::python()).arg(root.join("nk-runner.py")).arg("start").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(job.to_string().as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(said.contains("NK-RESULT") && said.contains("\"exit_code\": 0") && said.contains("old way") && said.contains(&format!("{key}/ws")), "the old job gave its own result: {said}");
        for name in &planted {
            assert!(root.join(name).exists(), "the old job removed an archive of a slot: {name}");
        }
        assert!(!root.join("in-held-by-nobody").exists(), "the old job still removes holding files, which exist only under the machine's lock (as it always did)");
        assert!(root.join(format!("{key}-s1")).join("ws").join("tracked.txt").exists(), "the slot's copy is whole");
        drop(machine_lock);
        std::fs::write(&go, "go").unwrap();
        let result = in_slot.join().unwrap();
        assert!(result.passed && result.place.is_some() && slot_of(&result) == Some(1), "the check in the slot gave its own result: {result:?} {}", notes_text(&result));
    });
}

// ---------------------------------------------------------------------------------------------------- rule 11 (the parts in nk-remote)

/// Rule 11 (p): the note of a check's sending names the slot, and with one check at a time it is byte for byte what it was.
#[test]
fn the_note_of_what_was_sent_names_the_slot_and_is_unchanged_without_one() {
    let slotted = at_once(2);
    let there = slotted.run("echo a #remote");
    let note = there.notes.iter().find(|(_, t)| t.starts_with("sent ")).map(|(_, t)| t.clone()).unwrap();
    assert!(note.contains(" in ") && note.ends_with("to nk-test (slot 1)"), "{note}");
    let alone = World::plain();
    let there = alone.run("echo a #remote");
    let note = there.notes.iter().find(|(_, t)| t.starts_with("sent ")).map(|(_, t)| t.clone()).unwrap();
    assert!(note.contains(" in ") && note.ends_with("to nk-test") && !note.contains("slot"), "{note}");
}

/// Rule 11 (p): what `nk remote status` shows of the slots, from the checker's side: free, in use (by this process), holding copies.
#[test]
fn the_slots_are_shown_free_in_use_and_holding_copies() {
    let w = at_once(2);
    assert!(w.run("echo a #remote").place.is_some());
    let state = state_of(&w);
    let held = state.try_slot(2).unwrap().unwrap();
    let views = w.checker.remote().slot_views();
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].using, SlotUse::Free);
    assert_eq!(views[0].copies, vec![(w.repo.display().to_string(), w.ws.display().to_string())], "the workspace last put there, for the repository as listed");
    assert_eq!(views[1].using, SlotUse::InUse(Some(std::process::id())), "in use, by this process");
    assert!(views[1].copies.is_empty());
    drop(held);
}

/// Rule 6 and rule 10: a process that read 1 (or whose file said nothing) makes no slot file when it stops the machine, and still does not
/// stop it under a slot that another nk holds (one that read 2 before the file changed).
#[test]
fn a_stop_with_one_makes_no_slot_file_and_still_respects_a_slot_another_nk_holds() {
    let w = World::plain();
    assert!(w.run("echo a #remote").place.is_some());
    let remote = w.checker.remote();
    let state = state_of(&w);
    state.touch_use(1);
    assert_eq!(remote.stop_if_idle(nk_core::now_ms()).unwrap(), IdleStop::Stopped);
    assert!(state_names(&w, "slot-").is_empty(), "no slot file was made by a stop with 1: {:?}", state_names(&w, "slot-"));
    assert!(w.run("echo b #remote").place.is_some());
    assert_eq!(remote.stop_now(Duration::from_secs(5)).unwrap(), StopOutcome::Stopped);
    assert!(state_names(&w, "slot-").is_empty());
    // Another nk (one that read 2) holds slot 2 of this machine: its lock file is there, and this process looks at it.
    assert!(w.run("echo c #remote").place.is_some());
    let other_nk = state.try_slot(2).unwrap().expect("free");
    state.touch_use(1);
    assert_eq!(remote.stop_if_idle(nk_core::now_ms()).unwrap(), IdleStop::Busy, "a slot held by another nk");
    assert!(remote.stop_now(Duration::from_millis(300)).is_err());
    assert!(w.machine_up());
    drop(other_nk);
    assert_eq!(remote.stop_if_idle(nk_core::now_ms()).unwrap(), IdleStop::Stopped);
}

// ================================================================================================== round 2 (the lead's verdicts on the review)

/// A checker whose calls wait `call_wait` for their turn at the tool (the default is 60 s), and that waits long for the machine and asks
/// for results every second.
fn short_turns(w: &World, call_wait: Duration) -> RemoteChecker {
    let remote = w.checker.remote().clone().with_limits(Limits { lock_wait: Duration::from_secs(60), result_poll: Duration::from_secs(1), ..quick() }).with_at_once(AtOnce { call_wait, ..AtOnce::default() });
    RemoteChecker::new(ProcessChecker::new(), remote, w.repos.clone())
}

/// The calls the stand-in heard whose `sub` is `sub`.
fn heard(w: &World, sub: &str) -> usize {
    std::fs::read_to_string(w.world.join("calls.log")).unwrap_or_default().lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["sub"] == sub).count()
}

/// Waits up to 30 s for `ready`.
fn wait_until(w: &World, what: &str, ready: impl Fn() -> bool) {
    for _ in 0..1200 {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let calls = std::fs::read_to_string(w.world.join("calls.log")).unwrap_or_default();
    let tail: Vec<&str> = calls.lines().rev().take(12).collect();
    panic!("{what} never happened; the last calls the stand-in heard: {tail:#?}");
}

/// B1 (a): check A waits for the result of a command while check B's upload holds the tool for much longer than three waits for a turn.
/// A gives its verdict from the machine: no fault, no pause, and no `start` was asked twice.
#[test]
fn r2_a_a_check_that_waits_for_its_result_is_not_faulted_by_another_checks_long_upload() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    // A turn is waited for 2 s, a bit more than one ask for a result takes (1 s of waiting and the runner's start), so that B gets in between
    // A's asks; the upload holds the tool for 8 s, more than three of those waits.
    let checker = short_turns(&w, Duration::from_secs(2));
    let (up, go) = (at(&w, "up"), at(&w, "go"));
    std::thread::scope(|scope| {
        let a = scope.spawn(|| run_in(&checker, &w, &one, &hold(&up, &go)));
        wait_long(&up);
        let before = heard(&w, "upload");
        std::fs::write(w.world.join("slow-upload-once"), "8").unwrap();
        let b = scope.spawn(|| run_in(&checker, &w, &two, "echo b #remote"));
        wait_until(&w, "B's upload", || heard(&w, "upload") > before);
        // Longer than three waits of 2 s: with e0038319 three asks in a row with no turn were a fault of A.
        std::thread::sleep(Duration::from_millis(6800));
        assert!(!a.is_finished(), "A is still waiting for its command");
        let b = b.join().unwrap();
        assert!(b.passed && b.place.is_some(), "{b:?} {}", notes_text(&b));
        std::fs::write(&go, "go").unwrap();
        let a = a.join().unwrap();
        assert!(a.passed && a.place.is_some(), "A gave its verdict from the machine: {a:?} {}", notes_text(&a));
        assert!(!notes_text(&a).contains("did not run"), "{}", notes_text(&a));
    });
    assert!(!w.state.join("paused").exists(), "no pause");
    assert_eq!(w.counts().ran_here_after_fault, 0);
    assert_eq!(heard(&w, "exec-start"), 4, "two starts for each check (its ask and its run), none asked again");
    let timed = std::fs::read_to_string(w.world.join("calls-time.log")).unwrap().lines().filter(|l| l.contains("\"exec-start\"") || l.contains("\"exec-result\"")).count();
    assert_eq!(timed, heard(&w, "exec-start") + heard(&w, "exec-result"), "every start and every ask for a result that was made ended in its own answer");
}

/// B1 (b): A is cancelled while B's long call holds the tool: A's `end` is in the stand-in's record after B's call, A's command's marker
/// stops, and A's slot was held until then.
#[test]
fn r2_b_the_end_of_a_cancelled_check_waits_for_the_tool_and_the_slot_is_held_until_then() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let checker = short_turns(&w, Duration::from_secs(2));
    let (beat, go) = (at(&w, "beat"), at(&w, "go"));
    let beating = format!("i=0; while [ ! -e {go} ] && [ $i -lt 1000 ]; do echo x >> {beat}; sleep 0.1; i=$((i+1)); done; test -e {go} #remote");
    let token = CancelToken::new();
    let state = state_of(&w);
    std::thread::scope(|scope| {
        let a = scope.spawn(|| try_in(&checker, &w, &one, &beating, &token));
        wait_long(&beat);
        let before = heard(&w, "upload");
        std::fs::write(w.world.join("slow-upload-once"), "9").unwrap();
        let b = scope.spawn(|| run_in(&checker, &w, &two, "echo b #remote"));
        wait_until(&w, "B's upload", || heard(&w, "upload") > before);
        std::thread::sleep(Duration::from_millis(300));
        token.cancel();
        std::thread::sleep(Duration::from_millis(3200));
        assert!(!a.is_finished(), "A's end is waiting for its turn at the tool, which B's upload holds");
        assert!(state.try_slot(1).unwrap().is_none(), "and A's slot is held until it has asked");
        let fault = a.join().unwrap().expect_err("a cancelled check is a fault");
        assert_eq!(fault.kind, FaultKind::Cancelled);
        let lines = |path: &str| std::fs::read_to_string(path).unwrap().lines().count();
        let n = lines(&beat);
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(lines(&beat), n, "A's command was ended");
        let b = b.join().unwrap();
        assert!(b.passed && b.place.is_some(), "{b:?} {}", notes_text(&b));
    });
    let text = std::fs::read_to_string(w.world.join("calls-time.log")).unwrap();
    let spans: Vec<(String, f64, f64)> = text.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).map(|v| (v["sub"].as_str().unwrap().to_string(), v["start"].as_f64().unwrap(), v["end"].as_f64().unwrap())).collect();
    let slow = spans.iter().filter(|s| s.0 == "upload").max_by(|x, y| (x.2 - x.1).partial_cmp(&(y.2 - y.1)).unwrap()).expect("the slow upload");
    assert!(slow.2 - slow.1 >= 8.5, "{slow:?}");
    let end = spans.iter().find(|s| s.0 == "exec-end").expect("A's end was asked of the machine");
    assert!(end.1 >= slow.2 - 0.05, "the end came after B's call: {end:?} after {slow:?}");
}

/// B1 (c): a check whose call gets no turn (here another check's upload holds the tool) runs here busy: the note, the count, no pause, and
/// the records of the machine (the runner, the setup, the extra file) are all still there, so nothing is done again.
#[test]
fn r2_c_a_check_whose_call_gets_no_turn_runs_here_busy_and_forgets_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data.bin");
    std::fs::write(&data, "data").unwrap();
    let w = World::new(&format!(r#", "extra_files": ["{}"], "setup": ["true"]"#, data.display()), r#", "checks_at_once": 2"#);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let three = workspace(&w, "three", &[("f.txt", "three")]);
    let state = state_of(&w);
    let warm = run_in(&patient(&w), &w, &one, "echo warm #remote");
    assert!(warm.passed && warm.place.is_some(), "{}", notes_text(&warm));
    let records = |w: &World| (state_names(w, "extra-"), state_names(w, "setup-"), state_names(w, "prepared-slotted"));
    let kept = records(&w);
    assert!(!kept.0.is_empty() && !kept.1.is_empty() && !kept.2.is_empty(), "{kept:?}");
    let checker = short_turns(&w, Duration::from_secs(1));
    std::thread::scope(|scope| {
        let before = heard(&w, "upload");
        std::fs::write(w.world.join("slow-upload-once"), "5").unwrap();
        let long = scope.spawn(|| run_in(&checker, &w, &two, "echo long #remote"));
        wait_until(&w, "the long upload", || heard(&w, "upload") > before);
        let busy = run_in(&checker, &w, &three, "echo here #remote");
        assert!(busy.passed && busy.place.is_none(), "{busy:?}");
        let text = notes_text(&busy);
        assert!(text.contains("Info") && text.contains("ran here: the tool was in use by another call for 1 s"), "{text}");
        let long = long.join().unwrap();
        assert!(long.passed && long.place.is_some(), "{long:?} {}", notes_text(&long));
    });
    assert_eq!(w.counts().ran_here_busy, 1, "the busy count");
    assert_eq!(w.counts().ran_here_after_fault, 0);
    assert!(!w.state.join("paused").exists() && state.paused(nk_core::now_ms()).is_none(), "nothing is paused");
    assert_eq!(records(&w), kept, "nothing is forgotten");
}

/// B1 (d): a command that finishes in time, whose result could not be asked for until after the old deadline because of waits with no turn,
/// is read as its real result.
#[test]
fn r2_d_the_deadline_moves_by_the_time_spent_with_no_turn() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    let remote = w.checker.remote().clone().with_limits(Limits { lock_wait: Duration::from_secs(60), result_poll: Duration::from_secs(1), job_grace: Duration::from_secs(2), ..quick() }).with_at_once(AtOnce { call_wait: Duration::from_secs(2), ..AtOnce::default() });
    let checker = RemoteChecker::new(ProcessChecker::new(), remote, w.repos.clone());
    let up = at(&w, "up");
    let command = format!("echo up > {up}; sleep 3; echo finished-in-time #remote");
    std::thread::scope(|scope| {
        // A's limit is 5 s and its grace 2 s, so its deadline is 7 s after its start; its command is done after 3 s, but B holds the tool for 10 s.
        let a = scope.spawn(|| checker.run_with(&w.check(&command, 5), &one, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap_or_else(|f| panic!("{f}")));
        wait_long(&up);
        std::fs::write(w.world.join("slow-upload-once"), "10").unwrap();
        let b = scope.spawn(|| run_in(&checker, &w, &two, "echo b #remote"));
        let a = a.join().unwrap();
        assert!(a.passed && a.place.is_some() && a.output_tail.contains("finished-in-time"), "A's real result: {a:?} {}", notes_text(&a));
        let b = b.join().unwrap();
        assert!(b.passed && b.place.is_some(), "B did upload: {b:?} {}", notes_text(&b));
    });
    assert!(!w.state.join("paused").exists());
}

/// W1: with slots the runner has a name of its own. While a slotted check waits, another runner's bytes are written over
/// `R/nk-runner.py` (as an older nk's visit would); the check's next asks are still run by its own runner (the stand-in's record names the
/// file each cell ran), and a workspace put into the slot after that is placed by content (its file is newer than a marker made before).
#[test]
fn r2_w1_a_runner_an_older_nk_writes_is_never_the_one_a_slots_job_runs() {
    let w = at_once(2);
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let checker = patient(&w);
    let (up, go) = (at(&w, "up"), at(&w, "go"));
    let machine_runner = machine_root(&w).join("nk-runner.py");
    std::thread::scope(|scope| {
        let a = scope.spawn(|| run_in(&checker, &w, &one, &format!("touch built.txt; {}", hold(&up, &go))));
        wait_long(&up);
        std::fs::write(&machine_runner, "print('NK-OTHER-RUNNER')\n").unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::write(&go, "go").unwrap();
        let a = a.join().unwrap();
        assert!(a.passed && a.place.is_some(), "{a:?} {}", notes_text(&a));
    });
    // The workspace's file changes: other bytes, and a time older than the marker `built.txt` that the first check made there.
    let file = one.join("f.txt");
    std::fs::write(&file, "changed").unwrap();
    std::fs::File::options().write(true).open(&file).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000)).unwrap();
    let second = run_in(&checker, &w, &one, "test f.txt -nt built.txt && cat f.txt #remote");
    assert!(second.passed && second.place.is_some() && second.output_tail.contains("changed"), "placed by content: {second:?} {}", notes_text(&second));
    let log = std::fs::read_to_string(w.world.join("cell-runners.log")).unwrap_or_default();
    let ran: Vec<(String, String)> = log
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| Some((v["kind"].as_str()?.to_string(), v["runner"].as_str()?.to_string())))
        .filter(|(kind, _)| ["start", "result", "end"].contains(&kind.as_str()))
        .collect();
    assert!(ran.iter().any(|(kind, _)| kind == "result") && ran.len() >= 3, "{ran:?}");
    for (kind, runner) in &ran {
        let name = runner.rsplit('/').next().unwrap();
        assert!(name.starts_with("nk-runner-") && name.ends_with(".py"), "a cell ({kind}) ran {runner}, not the runner of its own hash");
    }
    assert_eq!(std::fs::read_to_string(&machine_runner).unwrap(), "print('NK-OTHER-RUNNER')\n", "and the other runner was left as it was");
}

/// W2: with slots the setup runs where no workspace ever is: its folder holds no file of the workspace on a new machine, and also after a
/// fault forgot the records while a slot already holds a copy.
#[test]
fn r2_w2_the_setup_runs_in_a_folder_that_never_holds_a_workspace_each_time() {
    let setup = r##", "setup": ["echo \"$PWD\" >> \"$HOME/setup-pwd.log\"; ls -A >> \"$HOME/setup-ls.log\"; echo --- >> \"$HOME/setup-ls.log\""]"##;
    let w = World::new(setup, r#", "checks_at_once": 2"#);
    let log = |name: &str| std::fs::read_to_string(w.world.join("machines").join("nk-test").join(name)).unwrap_or_default();
    let first = run_in(&patient(&w), &w, &w.ws, "echo one #remote");
    assert!(first.passed && first.place.is_some() && slot_of(&first) == Some(1), "{first:?} {}", notes_text(&first));
    assert!(w.root.join("machine-root").join(format!("{}-s1", key_of(&w))).join("ws").join("tracked.txt").exists(), "the slot holds a copy now");
    // A fault forgot everything (the records of the machine), and the slot still holds its copy.
    w.checker.remote().state().forget_everything();
    let second = run_in(&patient(&w), &w, &w.ws, "echo two #remote");
    assert!(second.passed && second.place.is_some(), "{second:?} {}", notes_text(&second));
    let (pwd, ls) = (log("setup-pwd.log"), log("setup-ls.log"));
    assert_eq!(pwd.lines().count(), 2, "the setup ran twice: {pwd}");
    for line in pwd.lines() {
        assert!(line.ends_with(&format!("{}-setup/ws", key_of(&w))), "its folder is the setup's own: {line}");
    }
    assert_eq!(ls, "---\n---\n", "no file of the workspace was ever in the folder the setup ran in: {ls}");
}

/// W3: the move of an extra file fails on the machine (the holding file is not there: the stand-in copies nothing to it): the check runs
/// here, the record `extra-<hash>` is absent afterwards, and the next check uploads the file again.
#[test]
fn r2_w3_a_move_that_fails_leaves_no_record_and_the_next_check_uploads_the_file_again() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data.bin");
    std::fs::write(&data, "data").unwrap();
    let w = World::new(&format!(r#", "extra_files": ["{}"]"#, data.display()), r#", "checks_at_once": 2"#);
    std::fs::write(w.world.join("upload-copies-nothing-for"), "/in-").unwrap();
    let failed = w.run("echo a #remote");
    assert!(failed.passed && failed.place.is_none(), "{failed:?}");
    let text = notes_text(&failed);
    assert!(text.contains("Warn") && text.contains("did not run on nk-test") && text.contains("the sent file is not at"), "{text}");
    assert!(state_names(&w, "extra-").is_empty(), "no record of a file that was never put in place: {:?}", state_names(&w, "extra-"));
    let held_uploads = |w: &World| std::fs::read_to_string(w.world.join("calls.log")).unwrap().lines().filter(|l| l.contains("\"upload\"") && l.contains("/in-")).count();
    assert_eq!(held_uploads(&w), 1);
    std::fs::remove_file(w.world.join("upload-copies-nothing-for")).unwrap();
    // The first fault paused new checks for 5 minutes; the next check is made after the pause is taken away.
    let _ = std::fs::remove_file(w.state.join("paused"));
    let again = w.run("test -e \"$NK_RUNNER_FS_ROOT$(dirname $0)\" || true; echo b #remote");
    assert!(again.passed && again.place.is_some(), "{again:?} {}", notes_text(&again));
    assert_eq!(held_uploads(&w), 2, "the file was uploaded again");
    assert_eq!(state_names(&w, "extra-").len(), 1, "and its record is written now");
}

/// N6: `nk remote stop` waits, the slot comes free during the wait, and the stop then stops the machine.
#[test]
fn r2_n6_a_stop_that_waits_for_a_slot_stops_the_machine_when_it_comes_free() {
    let w = at_once(2);
    assert!(w.run("echo a #remote").place.is_some());
    let state = state_of(&w);
    let held = state.try_slot(2).unwrap().expect("free");
    let remote = w.checker.remote().clone();
    std::thread::scope(|scope| {
        let stopping = scope.spawn(|| remote.stop_now(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(700));
        assert!(!stopping.is_finished(), "the stop is waiting for the slot");
        assert!(w.machine_up());
        drop(held);
        assert_eq!(stopping.join().unwrap().unwrap(), StopOutcome::Stopped);
    });
    assert!(!w.machine_up());
}
