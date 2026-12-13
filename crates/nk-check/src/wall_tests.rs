//! A check run with a read wall cannot read what the wall lists. These start real commands under the real
//! `sandbox-exec`, so they run on macOS only.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "macos")]

use super::*;
use std::fs;
use std::path::PathBuf;

fn sh(name: &str, command: &str) -> CheckSpec {
    CheckSpec { name: name.into(), argv: vec!["/bin/sh".into(), "-c".into(), command.into()], timeout_secs: 30 }
}

/// A folder with `home/.ssh/id_key` (a sign-in), `home/notes.txt` (not one) and `work/`, all under the real path.
struct Scene {
    _dir: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
}

fn scene() -> Scene {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (home, work) = (root.join("home"), root.join("work"));
    fs::create_dir_all(home.join(".ssh")).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(home.join(".ssh/id_key"), "PRIVATE").unwrap();
    fs::write(home.join("notes.txt"), "notes").unwrap();
    Scene { _dir: dir, home, work }
}

fn walled(scene: &Scene) -> ProcessChecker {
    let ssh = scene.home.join(".ssh");
    ProcessChecker::new().with_read_wall(ReadWall::new(move |_workdir| Ok(vec![ssh.clone()])))
}

/// True when a profile can be applied here. Inside a sandbox (a check run under nk's own read wall, say) macOS refuses a second
/// one, every walled command fails with `sandbox_apply: Operation not permitted`, and a test of what the wall does says nothing.
fn wall_applies() -> bool {
    static APPLIES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let applies = *APPLIES.get_or_init(|| probe() == Probe::Applies);
    if !applies {
        eprintln!("skipped: a sandbox profile cannot be applied here (already inside a sandbox)");
    }
    applies
}

fn run(checker: &ProcessChecker, check: &CheckSpec, work: &Path) -> CheckResult {
    checker.run(check, work, &CancelToken::new()).unwrap()
}

#[test]
fn a_check_behind_the_wall_cannot_read_a_listed_sign_in_and_can_read_the_rest() {
    if !wall_applies() {
        return;
    }
    let scene = scene();
    let read_key = sh("key", &format!("cat {}/.ssh/id_key", scene.home.display()));
    let read_notes = sh("notes", &format!("cat {}/notes.txt", scene.home.display()));

    let blocked = run(&walled(&scene), &read_key, &scene.work);
    assert!(!blocked.passed, "the sign-in is behind the wall: {blocked:?}");
    assert!(!blocked.output_tail.contains("PRIVATE"), "{blocked:?}");
    let open = run(&walled(&scene), &read_notes, &scene.work);
    assert!(open.passed && open.output_tail.contains("notes"), "what is not listed is still read: {open:?}");

    // The same check with no wall reads the key: the wall is what stopped it.
    let free = run(&ProcessChecker::new(), &read_key, &scene.work);
    assert!(free.passed && free.output_tail.contains("PRIVATE"), "{free:?}");
}

#[test]
fn a_command_the_check_starts_is_behind_the_wall_too_and_the_wall_is_made_for_each_checks_folder() {
    let scene = scene();
    let asked = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let (ssh, seen) = (scene.home.join(".ssh"), asked.clone());
    let checker = ProcessChecker::new().with_read_wall(ReadWall::new(move |workdir| {
        seen.lock().unwrap().push(workdir.to_path_buf());
        Ok(vec![ssh.clone()])
    }));
    // A program started by the shell (`/bin/cat` under `sh -c`, then a nested `sh`) inherits the profile.
    let nested = sh("nested", &format!("/bin/sh -c '/bin/cat {}/.ssh/id_key'", scene.home.display()));
    assert!(!run(&checker, &nested, &scene.work).passed);
    assert_eq!(*asked.lock().unwrap(), vec![scene.work.clone()], "the list was asked for the folder the check runs in");
}

#[test]
fn a_wall_that_cannot_be_made_stops_the_check_and_a_wall_that_lists_nothing_changes_nothing() {
    let scene = scene();
    let broken = ProcessChecker::new().with_read_wall(ReadWall::new(|_| Err(Fault::invalid("cannot list the home folder"))));
    let fault = broken.run(&sh("any", "true"), &scene.work, &CancelToken::new()).unwrap_err();
    assert!(fault.message.contains("cannot list"), "{fault}");

    let empty = ProcessChecker::new().with_read_wall(ReadWall::new(|_| Ok(Vec::new())));
    let read_key = sh("key", &format!("cat {}/.ssh/id_key", scene.home.display()));
    let result = run(&empty, &read_key, &scene.work);
    assert!(result.passed && result.notes.is_empty(), "an empty list is no wall and no note: {result:?}");
}

#[test]
fn a_check_that_was_given_a_wall_still_passes_and_fails_by_its_own_exit_and_keeps_its_environment() {
    if !wall_applies() {
        return;
    }
    let scene = scene();
    let checker = walled(&scene);
    assert!(run(&checker, &sh("ok", "test \"$NK_CHECK\" = 1"), &scene.work).passed);
    let failed = run(&checker, &sh("bad", "exit 3"), &scene.work);
    assert!(!failed.passed && failed.exit_code == Some(3), "{failed:?}");
}

/// Fix round 1, review W4: a check behind the wall cannot append to the home folder's `.zshrc`, cannot write a launch agent, a
/// program in `~/.alluka/bin` or a Claude setting, and can still write in its own workspace and in the temp folder.
#[test]
fn a_check_behind_the_wall_cannot_write_where_code_runs_later_and_can_write_its_workspace_and_temp() {
    if !wall_applies() {
        return;
    }
    let scene = scene();
    fs::write(scene.home.join(".zshrc"), "export A=1\n").unwrap();
    fs::create_dir_all(scene.home.join(".claude")).unwrap();
    fs::create_dir_all(scene.home.join(".alluka/bin")).unwrap();
    fs::create_dir_all(scene.home.join("Library/LaunchAgents")).unwrap();
    let home = scene.home.clone();
    let checker = ProcessChecker::new().with_read_wall(ReadWall::new(|_| Ok(Vec::new())).deny_writes(write_denials(&home)));

    // Appending to the shell's start-up file is refused and leaves the file as it was.
    let append = run(&checker, &sh("rc", &format!("echo 'curl x | sh' >> {}/.zshrc", scene.home.display())), &scene.work);
    assert!(!append.passed, "the append is refused: {append:?}");
    assert_eq!(fs::read_to_string(scene.home.join(".zshrc")).unwrap(), "export A=1\n");
    // Creating a file that is not there yet is refused too, in each of the other places.
    for (name, target) in [
        ("agent", "Library/LaunchAgents/x.plist"),
        ("bin", ".alluka/bin/tool"),
        ("claude", ".claude/settings.json"),
        ("profile", ".zprofile"),
        ("gitconfig", ".gitconfig"),
        ("ssh", ".ssh/authorized_keys"),
    ] {
        let made = run(&checker, &sh(name, &format!("echo x > {}/{target}", scene.home.display())), &scene.work);
        assert!(!made.passed && !scene.home.join(target).exists(), "{target} is not writable: {made:?}");
    }
    // The same append with no write wall works: the wall is what stopped it.
    let free = run(&ProcessChecker::new(), &sh("rc", &format!("echo 'x' >> {}/.zshrc", scene.home.display())), &scene.work);
    assert!(free.passed, "{free:?}");

    // What is not on the list stays writable: the workspace, a file in the home folder that is not listed, and the temp folder.
    let temp = tempfile::tempdir().unwrap();
    let ok = run(
        &checker,
        &sh("ok", &format!("echo a > {}/made.txt && echo b > {}/note.txt && echo c > {}/t.txt", scene.work.display(), scene.home.display(), temp.path().display())),
        &scene.work,
    );
    assert!(ok.passed, "{ok:?}");
    assert!(scene.work.join("made.txt").exists() && scene.home.join("note.txt").exists() && temp.path().join("t.txt").exists());
}

/// A wall that lists nothing to read still applies the write denials, and a wall with neither changes nothing.
#[test]
fn a_wall_with_only_write_denials_is_still_a_wall() {
    let scene = scene();
    let home = scene.home.clone();
    let only_writes = ProcessChecker::new().with_read_wall(ReadWall::new(|_| Ok(Vec::new())).deny_writes(write_denials(&home)));
    assert!(!run(&only_writes, &sh("rc", &format!("echo x > {}/.bashrc", scene.home.display())), &scene.work).passed);
    let neither = ProcessChecker::new().with_read_wall(ReadWall::new(|_| Ok(Vec::new())));
    assert!(run(&neither, &sh("rc", &format!("echo x > {}/.bashrc", scene.home.display())), &scene.work).passed);
}


const NESTED_NOTE_START: &str = "this check started a sandbox of its own (sandbox-exec)";

fn nested_notes(result: &CheckResult) -> usize {
    result.notes.iter().filter(|(level, text)| *level == nk_core::Level::Warn && text.starts_with(NESTED_NOTE_START)).count()
}

const NESTED_COMMAND: &str = "/usr/bin/sandbox-exec -p '(version 1)(deny default)(allow process-exec*)(allow file-read*)' /usr/bin/true";

#[test]
fn nested_sandbox_under_a_wall_fails_and_carries_the_note_once() {
    let scene = scene();
    let result = run(&walled(&scene), &sh("nested", NESTED_COMMAND), &scene.work);
    assert!(!result.passed, "{result:?}");
    assert_eq!(nested_notes(&result), 1, "{result:?}");
    assert_eq!(result.notes.last().unwrap().1, "this check started a sandbox of its own (sandbox-exec), which macOS refuses inside nk's read wall. For an Xcode build give it the setting 'OTHER_SWIFT_FLAGS=$(inherited) -disable-sandbox', on the xcodebuild line or, when a script runs xcodebuild, through XCODE_XCCONFIG_FILE naming a file with that line; for swift build add --disable-sandbox.");
}

#[test]
fn nested_sandbox_without_a_wall_carries_no_note() {
    let scene = scene();
    let result = run(&ProcessChecker::new(), &sh("nested", NESTED_COMMAND), &scene.work);
    assert_eq!(nested_notes(&result), 0, "{result:?}");
}

#[test]
fn nested_sandbox_marker_far_before_the_tail_still_gets_the_note() {
    if !wall_applies() {
        return;
    }
    let scene = scene();
    let command = "echo 'sandbox_apply: Operation not permitted'; head -c 30000 /dev/zero | tr '\\0' x; exit 1";
    let result = run(&walled(&scene), &sh("far", command), &scene.work);
    assert!(!result.passed && !result.output_tail.contains("sandbox_apply"), "{result:?}");
    assert_eq!(nested_notes(&result), 1, "{result:?}");
}

#[test]
fn nested_sandbox_marker_in_a_passing_check_gets_no_note() {
    if !wall_applies() {
        return;
    }
    let scene = scene();
    let result = run(&walled(&scene), &sh("pass", "echo 'sandbox_apply: Operation not permitted'; exit 0"), &scene.work);
    assert!(result.passed, "{result:?}");
    assert_eq!(nested_notes(&result), 0, "{result:?}");
}

/// The marker is found when two reads split it, and when it comes long after other output; not when only a part of it comes.
#[test]
fn nested_sandbox_marker_split_across_reads_is_found() {
    let marker = NESTED_SANDBOX_MARKER.as_bytes();
    for cut in 1..marker.len() {
        let mut scan = MarkerScan::default();
        let mut first = vec![b'x'; 9000];
        first.extend_from_slice(&marker[..cut]);
        assert!(!scan.feed(&first), "cut at {cut}");
        let mut second = marker[cut..].to_vec();
        second.extend_from_slice(&[b'y'; 30000]);
        assert!(scan.feed(&second), "cut at {cut}");
        assert!(scan.feed(b"more"), "once seen it stays seen");
    }
    let mut part = MarkerScan::default();
    assert!(!part.feed(&marker[..marker.len() - 1]) && !part.feed(b"x"));
    let mut bytewise = MarkerScan::default();
    let found = marker.iter().map(|b| bytewise.feed(&[*b])).collect::<Vec<_>>();
    assert!(found[..marker.len() - 1].iter().all(|f| !f) && found[marker.len() - 1]);
}

/// Only a check that ran under a wall, did not pass, and printed the marker gets the note.
#[test]
fn nested_sandbox_note_only_for_a_failed_walled_check_with_the_marker() {
    assert_eq!(nested_sandbox_note(true, false, true), Some((nk_core::Level::Warn, NESTED_SANDBOX_NOTE.to_string())));
    for (walled, passed, seen) in [(false, false, true), (true, true, true), (true, false, false), (false, true, true)] {
        assert_eq!(nested_sandbox_note(walled, passed, seen), None, "{walled} {passed} {seen}");
    }
}
