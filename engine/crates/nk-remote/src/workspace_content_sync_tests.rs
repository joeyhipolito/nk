//! The machine's copy of a workspace changes by content, never by time. A child of `remote_check_tests`, so that it uses the same
//! world: the stand-in tool, a repository, and a checker. Here two workspaces of ONE repository take turns on the machine, as two runs
//! of one repository do. No test calls the real `colab` tool.
//!
//! Every command below starts a program that is not on the list of light programs (a light check never goes to the machine).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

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

/// Runs a command as a check of `ws`.
fn run_in(w: &World, ws: &Path, command: &str) -> CheckResult {
    w.checker.run_with(&w.check(command, 60), ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap_or_else(|f| panic!("{f}"))
}

/// A check before the work, as the engine asks for it, of `ws`.
fn before_in(w: &World, ws: &Path, command: &str) -> CheckResult {
    w.checker.run_before_work(&w.check(command, 60), ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap_or_else(|f| panic!("{f}"))
}

/// The stand-in's Python running `code` (no double quote, no `$` and no backtick in it).
fn py(code: &str) -> String {
    format!("{} -c \"{}\"", crate::testing::python().display(), code)
}

/// Gives a file of this Mac the time `stamp` (`touch -t` form).
fn set_time(path: &Path, stamp: &str) {
    assert!(Command::new("touch").args(["-t", stamp]).arg(path).status().unwrap().success());
}

fn ns(text: &str) -> u128 {
    text.trim().parse().unwrap_or_else(|_| panic!("not a time: {text:?}"))
}

fn now_ns() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

// ---------------------------------------------------------------------------------------------------- rule 1

/// Rule 1 (a), the fault itself: run A's check put `f.txt` there, a command made a marker after that, then run B's workspace, whose
/// `f.txt` has other bytes and a time on this Mac OLDER than the marker, is put in place. The machine has B's bytes, and its time is
/// later than the marker (so a tool that goes by time sees a change). With the times of the archive the file got its old time,
/// was "older than the marker", and the check failed there.
#[test]
fn a_file_whose_bytes_changed_is_newer_on_the_machine_than_everything_built_before_whatever_its_time_here() {
    let w = World::plain();
    let one = workspace(&w, "one", &[("f.txt", "one")]);
    let two = workspace(&w, "two", &[("f.txt", "two")]);
    set_time(&two.join("f.txt"), "202001020304.05");
    let first = run_in(&w, &one, "test \"$(cat f.txt)\" = one && touch ../marker #remote");
    assert!(first.passed && first.place.is_some(), "{first:?} {}", notes_text(&first));
    let newer = py("import os,sys;sys.exit(0 if os.stat('f.txt').st_mtime_ns > os.stat('../marker').st_mtime_ns else 1)");
    let second = run_in(&w, &two, &format!("test \"$(cat f.txt)\" = two && {newer} && echo newer-than-the-marker #remote"));
    assert!(second.passed && second.place.is_some() && second.output_tail.contains("newer-than-the-marker"), "{second:?} {}", notes_text(&second));
}

/// Rule 1 (b): a file with the same bytes in both workspaces keeps the time the machine gave it when it first arrived, across three
/// placements, though its time on this Mac is another in each workspace. That time is the machine's clock at that moment.
#[test]
fn a_file_with_the_same_bytes_keeps_the_time_it_arrived_with_across_three_placements() {
    let w = World::plain();
    let one = workspace(&w, "one", &[("same.txt", "same\n")]);
    let two = workspace(&w, "two", &[("same.txt", "same\n")]);
    set_time(&one.join("same.txt"), "202001020304.05");
    set_time(&two.join("same.txt"), "202101020304.05");
    let stat = py("import os;print(os.stat('same.txt').st_mtime_ns)");
    let command = format!("{stat} #remote");
    let (a, b, c) = (run_in(&w, &one, &command), run_in(&w, &two, &command), run_in(&w, &one, &command));
    for result in [&a, &b, &c] {
        assert!(result.passed && result.place.is_some(), "{result:?} {}", notes_text(result));
    }
    let arrived = ns(&a.output_tail);
    assert!(now_ns() - arrived < 3_600_000_000_000, "its time is the machine's clock when it arrived, not the 2020 of this Mac: {arrived}");
    assert_eq!((ns(&b.output_tail), ns(&c.output_tail)), (arrived, arrived), "no placement touched it");
}

/// Rule 1 (c): a file that is gone from the second workspace is gone there, with the folder that held it; the build folder, and a file in
/// it, which nothing sent, are still there.
#[test]
fn a_file_gone_from_the_second_workspace_is_gone_there_and_the_build_folder_stays() {
    let w = World::plain();
    let one = workspace(&w, "one", &[("gone.txt", "g"), ("sub/inner.txt", "i")]);
    let two = workspace(&w, "two", &[]);
    let build = py("import os;os.makedirs('target',exist_ok=True);open('target/out','w').write('built');print(os.path.exists('gone.txt'), os.path.exists('sub/inner.txt'))");
    let first = run_in(&w, &one, &format!("{build} #remote"));
    assert!(first.passed && first.place.is_some() && first.output_tail.trim() == "True True", "{first:?} {}", notes_text(&first));
    let look = py("import os;print(os.path.exists('gone.txt'), os.path.exists('sub'), open('target/out').read(), os.path.exists('tracked.txt'))");
    let second = run_in(&w, &two, &format!("{look} #remote"));
    assert!(second.passed && second.place.is_some() && second.output_tail.trim() == "False False built True", "{second:?} {}", notes_text(&second));
}

/// Rule 1 (d): a changed mode alone rewrites the file (so it has a new time), and the same mode again leaves it alone.
#[test]
fn a_changed_mode_alone_rewrites_the_file_and_the_same_mode_does_not() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::plain();
    let one = workspace(&w, "one", &[("m.sh", "echo\n")]);
    let show = py("import os;s=os.stat('m.sh');print(s.st_mtime_ns, oct(s.st_mode & 0o777))");
    let command = format!("{show} #remote");
    let read = |result: &CheckResult| {
        assert!(result.passed && result.place.is_some(), "{result:?} {}", notes_text(result));
        let words: Vec<String> = result.output_tail.split_whitespace().map(str::to_string).collect();
        (ns(&words[0]), words[1].clone())
    };
    let first = read(&run_in(&w, &one, &command));
    assert_eq!(read(&run_in(&w, &one, &command)), first, "the same bytes and the same mode: left alone");
    std::fs::set_permissions(one.join("m.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let third = read(&run_in(&w, &one, &command));
    assert_eq!(third.1, "0o755");
    assert!(third.0 > first.0, "the new mode is a new file, with a time later than the old one: {first:?} {third:?}");
    assert_eq!(read(&run_in(&w, &one, &command)), third, "and it is left alone again");
}

/// Rule 1 (e): a link that points where the sent one points is left (its time too); one that changes its target is replaced.
#[test]
fn a_link_that_changes_its_target_is_replaced_and_one_that_does_not_is_left() {
    let w = World::plain();
    let one = workspace(&w, "one", &[("other.txt", "o\n")]);
    std::os::unix::fs::symlink("tracked.txt", one.join("ln")).unwrap();
    let show = py("import os;print(os.readlink('ln'), os.lstat('ln').st_mtime_ns)");
    let command = format!("{show} #remote");
    let read = |result: &CheckResult| {
        assert!(result.passed && result.place.is_some(), "{result:?} {}", notes_text(result));
        let words: Vec<String> = result.output_tail.split_whitespace().map(str::to_string).collect();
        (words[0].clone(), ns(&words[1]))
    };
    let first = read(&run_in(&w, &one, &command));
    assert_eq!(first.0, "tracked.txt");
    assert_eq!(read(&run_in(&w, &one, &command)), first, "a link that points where it pointed is left alone");
    std::fs::remove_file(one.join("ln")).unwrap();
    std::os::unix::fs::symlink("other.txt", one.join("ln")).unwrap();
    let third = read(&run_in(&w, &one, &command));
    assert_eq!(third.0, "other.txt");
    assert!(third.1 > first.1, "a link with another target is replaced: {first:?} {third:?}");
    assert_eq!(read(&run_in(&w, &one, &command)), third, "and left alone again");
}

// ---------------------------------------------------------------------------------------------------- rule 2

/// A command that fails on "the machine" only with `code`, after printing 500 letters A and the word `end`; here it touches `marker`.
fn fails_there_after_output(marker: &Path, code: i32) -> String {
    let print = py("print('A'*500);print('end')");
    format!("test \"$MACHINE_OWN\" = yes && {{ {print}; exit {code}; }}; touch {} #remote", marker.display())
}

/// The note that follows the one that says the two do not agree, when there is such a note.
fn after_disagreement(result: &CheckResult) -> Option<(Level, String)> {
    let at = result.notes.iter().position(|(_, text)| text.contains("the two do not agree"))?;
    result.notes.get(at + 1).cloned()
}

/// Rule 2: when the two places do not agree, the log keeps what the machine said: a second note at the same level, with the last 400
/// characters of the output there and its newlines as ` | `. Also for a result before the work that is not a plain fail.
#[test]
fn when_the_two_places_do_not_agree_the_log_keeps_the_end_of_what_the_machine_said() {
    let w = World::plain();
    let one = workspace(&w, "one", &[]);
    let marker = w.root.join("ran-here");
    let result = run_in(&w, &one, &fails_there_after_output(&marker, 1));
    assert!(result.passed && result.place.is_none() && marker.exists(), "the result here counts: {result:?}");
    let agree = result.notes.iter().find(|(_, text)| text.contains("the two do not agree")).unwrap_or_else(|| panic!("{}", notes_text(&result)));
    assert_eq!(agree.0, Level::Warn);
    let (level, said) = after_disagreement(&result).unwrap_or_else(|| panic!("a second note follows: {}", notes_text(&result)));
    assert_eq!(level, Level::Warn, "at the same level");
    assert_eq!(said, format!("on nk-test its output ended: {} | end", "A".repeat(396)), "400 characters (396 letters, the newline, `end`), the newline as ` | `");

    // The form of a check before the work: before the work, a 127 that passes here.
    let marker = w.root.join("ran-here-before");
    let result = before_in(&w, &one, &fails_there_after_output(&marker, 127));
    assert!(result.passed && marker.exists(), "{result:?}");
    let (level, said) = after_disagreement(&result).unwrap_or_else(|| panic!("a second note follows: {}", notes_text(&result)));
    assert!(level == Level::Warn && said.starts_with("on nk-test its output ended: AAAA") && said.ends_with(" | end"), "{level:?} {said}");
}

/// Rule 2: nothing is added when the two agree (a fail in both places), or when the machine passes.
#[test]
fn when_the_two_places_agree_there_is_no_such_note() {
    let w = World::plain();
    let one = workspace(&w, "one", &[]);
    let marker = w.root.join("ran-here");
    let both = run_in(&w, &one, &format!("touch {}; exit 2 #remote", marker.display()));
    assert!(!both.passed && both.place.is_none(), "{both:?}");
    assert!(notes_text(&both).contains("and failed here too: the two agree"), "{}", notes_text(&both));
    assert!(!notes_text(&both).contains("its output ended"), "{}", notes_text(&both));
    let pass = run_in(&w, &one, &format!("touch {} #remote", w.root.join("other").display()));
    assert!(pass.passed && pass.place.is_some() && !notes_text(&pass).contains("its output ended"), "{}", notes_text(&pass));
}

// ---------------------------------------------------------------------------------------------------- rule 4 (round 2)
//
// A copy is judged by content only when the last placement on it was by content. An older runner writes `manifest.json` in the key's
// folder and gives files the time they had where they were sent from; these tests play it by doing what it did.

/// The folder of the machine's copy of the world's repository: `<key>/` (the workspace is `ws` in it).
fn key_dir(w: &World) -> PathBuf {
    w.root.join("machine-root").join(crate::repo_key(&crate::real(&w.repo)))
}

/// What the older runner leaves behind: `manifest.json`, a list of names.
fn play_the_old_runner_manifest(w: &World, names: &[&str]) {
    std::fs::write(key_dir(w).join("manifest.json"), serde_json::to_string(names).unwrap()).unwrap();
}

/// A mark made now on the machine, beside the copy: whatever is newer than it was written after it.
fn mark_now(w: &World) {
    std::fs::write(key_dir(w).join("marker"), "m").unwrap();
}

fn placed_names(w: &World) -> Vec<String> {
    let text = std::fs::read_to_string(key_dir(w).join("placed.json")).unwrap();
    let mut names: Vec<String> = serde_json::from_str(&text).unwrap();
    names.sort();
    names
}

/// (g) A copy the old way: a file with the sent bytes and mode and an OLD time, and a `manifest.json`. One placement later the file is
/// newer than a marker made just before it, `manifest.json` is gone and `placed.json` holds the sent names.
#[test]
fn r2_a_copy_an_older_runner_put_in_place_is_written_whole_once() {
    let w = World::plain();
    let one = workspace(&w, "one", &[("f.txt", "same")]);
    let first = run_in(&w, &one, &format!("{} #remote", py("print('placed')")));
    assert!(first.passed && first.place.is_some(), "{first:?} {}", notes_text(&first));
    // The copy as the old runner leaves it: the same bytes, an old time, no `placed.json`, a `manifest.json`.
    set_time(&key_dir(&w).join("ws/f.txt"), "202001020304.05");
    let _ = std::fs::remove_file(key_dir(&w).join("placed.json"));
    play_the_old_runner_manifest(&w, &["f.txt", "tracked.txt"]);
    mark_now(&w);
    let newer = py("import os,sys;sys.exit(0 if os.stat('f.txt').st_mtime_ns > os.stat('../marker').st_mtime_ns else 1)");
    let second = run_in(&w, &one, &format!("{newer} && echo newer-than-the-marker #remote"));
    assert!(second.passed && second.place.is_some() && second.output_tail.contains("newer-than-the-marker"), "{second:?} {}", notes_text(&second));
    assert!(!key_dir(&w).join("manifest.json").exists(), "the older runner's list is gone once the placement is done");
    assert_eq!(placed_names(&w), ["f.txt", "tracked.txt"]);
}

/// (h) By content; then the old way on one file (new bytes, an old time, a `manifest.json`); then by content with a workspace whose file
/// has those same bytes: the file is newer than a marker made before that placement. A fourth placement of the same workspace leaves its
/// time alone (rule 1 holds again: the whole placement happened once).
#[test]
fn r2_by_content_then_the_old_way_then_by_content_writes_whole_once_and_then_leaves_alone() {
    let w = World::plain();
    let one = workspace(&w, "one", &[("f.txt", "v1")]);
    let first = run_in(&w, &one, &format!("{} #remote", py("print('one')")));
    assert!(first.passed && first.place.is_some(), "{first:?} {}", notes_text(&first));
    // The old runner put "v2" there with an old time.
    let there = key_dir(&w).join("ws/f.txt");
    std::fs::write(&there, "v2").unwrap();
    set_time(&there, "202001020304.05");
    play_the_old_runner_manifest(&w, &["f.txt", "tracked.txt"]);
    mark_now(&w);
    // The workspace now holds "v2" too.
    std::fs::write(one.join("f.txt"), "v2").unwrap();
    let command = format!("{} #remote", py("import os,sys;t=os.stat('f.txt').st_mtime_ns;print(t);sys.exit(0 if t > os.stat('../marker').st_mtime_ns else 1)"));
    let third = run_in(&w, &one, &command);
    assert!(third.passed && third.place.is_some(), "newer than the marker: {third:?} {}", notes_text(&third));
    let fourth = run_in(&w, &one, &command);
    assert!(fourth.passed && fourth.place.is_some(), "{fourth:?} {}", notes_text(&fourth));
    assert_eq!(ns(&fourth.output_tail), ns(&third.output_tail), "the whole placement happened once: the time is left alone now");
}

/// (i) A name that is only in `manifest.json` and is not sent is removed from the copy; the build folder and a file in it stay.
#[test]
fn r2_a_name_only_the_older_runner_knew_is_removed_and_the_build_folder_stays() {
    let w = World::plain();
    let one = workspace(&w, "one", &[("f.txt", "same")]);
    let build = py("import os;os.makedirs('target',exist_ok=True);open('target/out','w').write('built');print('built')");
    let first = run_in(&w, &one, &format!("{build} #remote"));
    assert!(first.passed && first.place.is_some(), "{first:?} {}", notes_text(&first));
    let ws = key_dir(&w).join("ws");
    std::fs::write(ws.join("old-only.txt"), "x").unwrap();
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    std::fs::write(ws.join("sub/old-two.txt"), "y").unwrap();
    play_the_old_runner_manifest(&w, &["f.txt", "tracked.txt", "old-only.txt", "sub/old-two.txt"]);
    let look = py("import os;print(os.path.exists('old-only.txt'), os.path.exists('sub'), open('target/out').read(), os.path.exists('f.txt'))");
    let second = run_in(&w, &one, &format!("{look} #remote"));
    assert!(second.passed && second.place.is_some() && second.output_tail.trim() == "False False built True", "{second:?} {}", notes_text(&second));
    assert_eq!(placed_names(&w), ["f.txt", "tracked.txt"]);
}

/// (j) A link in a whole placement is written again even when it points where the sent one points; in the placement after, it is left.
#[test]
fn r2_a_link_in_a_whole_placement_is_written_again_and_left_alone_after() {
    let w = World::plain();
    let one = workspace(&w, "one", &[]);
    std::os::unix::fs::symlink("tracked.txt", one.join("ln")).unwrap();
    let show = py("import os;print(os.readlink('ln'), os.lstat('ln').st_mtime_ns)");
    let command = format!("{show} #remote");
    let read = |result: &CheckResult| {
        assert!(result.passed && result.place.is_some(), "{result:?} {}", notes_text(result));
        let words: Vec<String> = result.output_tail.split_whitespace().map(str::to_string).collect();
        (words[0].clone(), ns(&words[1]))
    };
    let first = read(&run_in(&w, &one, &command));
    play_the_old_runner_manifest(&w, &["ln", "tracked.txt"]);
    let second = read(&run_in(&w, &one, &command));
    assert_eq!(second.0, "tracked.txt");
    assert!(second.1 > first.1, "the same link, written again: {first:?} {second:?}");
    assert_eq!(read(&run_in(&w, &one, &command)), second, "and left alone in the placement after");
}
