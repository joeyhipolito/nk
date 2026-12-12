//! A fail before the work counts from the machine (rule 2), and a path that was not sent keeps the check here (rule 3). A child of
//! `remote_check_tests`, so that it uses the same world: the stand-in tool, a repository, a workspace, and a checker. No test calls the real
//! `colab` tool.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

/// A check before the work, as the engine asks for it.
fn before(w: &World, command: &str) -> CheckResult {
    w.checker.run_before_work(&w.check(command, 60), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap_or_else(|f| panic!("{f}"))
}

/// A command that fails on "the machine" only (`MACHINE_OWN` is set only there) and touches `marker` when it runs here.
fn fails_there_only(marker: &Path) -> String {
    format!("test \"$MACHINE_OWN\" = yes && exit 1; touch {} #remote", marker.display())
}

// ---------------------------------------------------------------------------------------------------- rule 2: before the work

/// Rule 2: a fail on the machine before the work is the result, with its place, whatever `confirm_fail_here` says; nothing runs here.
#[test]
fn a_fail_before_the_work_counts_from_the_machine_with_its_place_and_makes_no_second_run_here() {
    for rule in ["", r#", "confirm_fail_here": true"#, r#", "confirm_fail_here": false"#] {
        let w = World::new(rule, "");
        let marker = w.root.join("ran-here");
        let result = before(&w, &fails_there_only(&marker));
        assert!(!result.passed && result.exit_code == Some(1) && result.place.as_deref() == Some("nk-test"), "{rule}: {result:?}");
        assert!(!marker.exists(), "{rule}: it was not run again here");
        let notes = notes_text(&result);
        assert!(notes.contains("Info: sent "), "{rule}: {notes}");
        let said = result.notes.iter().map(|(_, text)| text.as_str()).find(|text| text.starts_with("check t failed on nk-test")).unwrap_or_else(|| panic!("{rule}: {notes}"));
        assert!(said.starts_with("check t failed on nk-test (exited 1 after ") && said.ends_with(" s) before the work: not run again here"), "{rule}: {said}");
        let counts = w.counts();
        assert_eq!((counts.failed_there_before_work, counts.failed_there_and_here, counts.failed_there_passed_here, counts.failed_there_not_confirmed, counts.passed_there), (1, 0, 0, 0, 0), "{rule}");
    }
}

/// Rule 2: the same check after the work IS confirmed here (and here it passes, so here counts).
#[test]
fn the_same_check_after_the_work_is_confirmed_here() {
    let w = World::plain();
    let marker = w.root.join("ran-here");
    let result = w.run(&fails_there_only(&marker));
    assert!(result.passed && result.place.is_none(), "the result here counts: {result:?}");
    assert!(marker.exists(), "it ran here");
    assert!(notes_text(&result).contains("but passed here: the two do not agree"), "{}", notes_text(&result));
    let counts = w.counts();
    assert_eq!((counts.failed_there_before_work, counts.failed_there_passed_here), (0, 1));
    // And one that fails both places is confirmed, and counted as it always was.
    let both = w.run("exit 2 #remote");
    assert!(!both.passed && both.place.is_none());
    assert!(notes_text(&both).contains("and failed here too: the two agree"));
    assert_eq!(w.counts().failed_there_and_here, 1);
}

/// B1 of the review, round 2b: a time-out before the work says something about the machine (it is cold and slow), not about the check, so
/// the check is confirmed here as a fail after the work is, whatever `confirm_fail_here` says; the machine is NOT paused, and it is counted by
/// what happened here, not as a fault and not as a fail before the work.
#[test]
fn a_check_that_times_out_before_the_work_is_confirmed_here_and_the_machine_is_not_paused() {
    let w = World::plain();
    let marker = w.root.join("ran-here");
    let command = format!("test \"$MACHINE_OWN\" = yes && sleep 30; touch {} #remote", marker.display());
    let result = w.checker.run_before_work(&w.check(&command, 2), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(result.passed && result.place.is_none() && marker.exists(), "it ran here and passed: {result:?}");
    let notes = notes_text(&result);
    assert!(notes.contains("Info: sent "), "{notes}");
    assert!(notes.contains("Warn: check t timed out on nk-test before the work and passed here: the two do not agree, and the result here counts"), "{notes}");
    let counts = w.counts();
    assert_eq!((counts.failed_there_before_work, counts.ran_here_after_fault, counts.failed_there_passed_here, counts.failed_there_and_here), (0, 0, 1, 0));
    // Nothing is paused: the next check before the work goes to the machine at once.
    assert!(State::new(&w.state).paused(0).is_none(), "the machine is not paused");
    let again = before(&w, "echo second #remote");
    assert!(again.passed && again.place.as_deref() == Some("nk-test"), "{again:?}");
    // And a check that fails here too is counted as failed there and here, with the agreeing note.
    let w3 = World::plain();
    let command = "test \"$MACHINE_OWN\" = yes && sleep 30; exit 3 #remote";
    let failed_both = w3.checker.run_before_work(&w3.check(command, 2), &w3.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(!failed_both.passed && failed_both.exit_code == Some(3) && failed_both.place.is_none(), "{failed_both:?}");
    assert!(notes_text(&failed_both).contains("Info: check t timed out on nk-test before the work and failed here too: the two agree"), "{}", notes_text(&failed_both));
    let counts = w3.counts();
    assert_eq!((counts.failed_there_and_here, counts.failed_there_passed_here, counts.ran_here_after_fault), (1, 0, 0));
}

/// B1: only a command that exited by itself with a code from 1 to 123 or 125 counts from the machine; 124 (its own `timeout`), 126 and 127
/// (cannot run, not found) and 128 and above (a signal) are confirmed here, whatever `confirm_fail_here` says, with no pause and no fault count.
#[test]
fn before_the_work_only_a_plain_exit_one_to_123_or_125_counts_from_the_machine() {
    for (code, counts) in [(1, true), (2, true), (42, true), (123, true), (125, true), (124, false), (126, false), (127, false), (128, false), (130, false), (137, false), (255, false)] {
        for rule in ["", r#", "confirm_fail_here": false"#] {
        let w = World::new(rule, "");
        let marker = w.root.join("ran-here");
        let command = format!("test \"$MACHINE_OWN\" = yes && exit {code}; touch {} #remote", marker.display());
        let result = before(&w, &command);
        let notes = notes_text(&result);
        let got = w.counts();
        if counts {
            assert!(!result.passed && result.exit_code == Some(code) && result.place.as_deref() == Some("nk-test") && !marker.exists(), "exit {code}: {result:?}");
            assert!(notes.contains("before the work: not run again here"), "exit {code}: {notes}");
            assert_eq!((got.failed_there_before_work, got.ran_here_after_fault, got.failed_there_passed_here), (1, 0, 0), "exit {code}");
        } else {
            assert!(result.passed && result.place.is_none() && marker.exists(), "exit {code} {rule}: it ran here: {result:?}");
            assert!(notes.contains(&format!("Warn: check t exited {code} (")) && notes.contains(" on nk-test before the work and passed here: the two do not agree, and the result here counts"), "exit {code} {rule}: {notes}");
            assert_eq!((got.failed_there_before_work, got.ran_here_after_fault, got.failed_there_passed_here, got.failed_there_not_confirmed), (0, 0, 1, 0), "exit {code} {rule}");
            assert!(State::new(&w.state).paused(0).is_none(), "exit {code} {rule}: nothing is paused");
        }
        }
    }
}

/// B1: what the result of the machine says, for each way that is not a plain fail, including a kill (no exit code at all).
#[test]
fn the_words_for_a_result_of_the_machine_that_is_not_a_plain_fail() {
    let result = |exit_code: Option<i32>, timed_out: bool| CheckResult { passed: false, exit_code, duration_ms: 1, timed_out, output_tail: String::new(), place: Some("m".into()), notes: Vec::new() };
    assert_eq!(super::super::checker::not_a_plain_fail(&result(Some(1), false)), None);
    assert_eq!(super::super::checker::not_a_plain_fail(&result(Some(125), false)), None);
    assert_eq!(super::super::checker::not_a_plain_fail(&result(None, true)).as_deref(), Some("timed out"));
    assert_eq!(super::super::checker::not_a_plain_fail(&result(Some(1), true)).as_deref(), Some("timed out"), "a time-out wins whatever code came with it");
    assert!(super::super::checker::not_a_plain_fail(&result(None, false)).unwrap().starts_with("was killed"));
    assert!(super::super::checker::not_a_plain_fail(&result(Some(124), false)).unwrap().contains("`timeout`"));
    assert!(super::super::checker::not_a_plain_fail(&result(Some(126), false)).unwrap().contains("could not be run"));
    assert!(super::super::checker::not_a_plain_fail(&result(Some(127), false)).unwrap().contains("not found"));
    assert!(super::super::checker::not_a_plain_fail(&result(Some(139), false)).unwrap().contains("signal"));
}

/// B1: the same codes AFTER the work are confirmed here as `confirm_fail_here` says, as always (a result after the work is not a baseline).
#[test]
fn a_time_out_or_a_127_after_the_work_is_confirmed_here_as_it_always_was() {
    for code in [124, 127, 137] {
        let w = World::plain();
        let marker = w.root.join("ran-here");
        let result = w.run(&format!("test \"$MACHINE_OWN\" = yes && exit {code}; touch {} #remote", marker.display()));
        assert!(result.passed && result.place.is_none() && marker.exists(), "exit {code}: {result:?}");
        assert!(notes_text(&result).contains("but passed here: the two do not agree"), "exit {code}: {}", notes_text(&result));
        assert_eq!(w.counts().failed_there_passed_here, 1);
    }
}

/// Rule 2: a fault of the machine before the work still makes the check run here, as before; and a pass there is unchanged.
#[test]
fn a_machine_fault_before_the_work_runs_here_and_a_pass_before_the_work_is_unchanged() {
    let w = World::plain();
    let passed = before(&w, "echo fine #remote");
    assert!(passed.passed && passed.place.as_deref() == Some("nk-test"), "{passed:?}");
    assert!(passed.notes.iter().all(|(_, text)| !text.contains("before the work")), "{}", notes_text(&passed));
    assert_eq!(w.counts().passed_there, 1);
    std::fs::write(w.world.join("fail-sessions"), "").unwrap();
    let marker = w.root.join("ran-here");
    let result = before(&w, &format!("touch {}; echo there-was-a-fault #remote", marker.display()));
    assert!(result.passed && result.place.is_none() && marker.exists(), "it ran here: {result:?}");
    assert!(notes_text(&result).contains("Warn: check t did not run on nk-test"), "{}", notes_text(&result));
    let counts = w.counts();
    assert_eq!((counts.ran_here_after_fault, counts.failed_there_before_work), (1, 0));
}

/// Rule 2: a checker that is asked in the ordinary way for a check that runs here is unchanged: a check of no listed repository, before the work.
#[test]
fn a_check_that_never_was_to_go_is_the_same_before_the_work() {
    let w = World::plain();
    let result = before(&w, "echo here; exit 3");
    assert!(!result.passed && result.exit_code == Some(3) && result.place.is_none() && result.notes.is_empty(), "{result:?}");
    assert!(w.calls().is_empty());
}

/// The fifth count is kept, and a state file written before that count existed (no such key) reads as 0 with the four others as they were.
#[test]
fn the_fifth_count_is_kept_and_a_state_file_from_before_that_count_reads_with_the_four_others_unchanged() {
    let w = World::plain();
    std::fs::create_dir_all(&w.state).unwrap();
    std::fs::write(
        w.state.join("counts-old-1.json"),
        r#"{"repo":"/r/old","passed_there":3,"failed_there_and_here":2,"failed_there_passed_here":1,"ran_here_after_fault":4,"failed_there_not_confirmed":5,"ran_here_busy":6}"#,
    )
    .unwrap();
    let old = State::new(&w.state).counts("old-1");
    assert_eq!(old, Counts { passed_there: 3, failed_there_and_here: 2, failed_there_passed_here: 1, ran_here_after_fault: 4, failed_there_not_confirmed: 5, ran_here_busy: 6, failed_there_before_work: 0 });
    State::new(&w.state).add_count("old-1", Path::new("/r/old"), Count::FailedThereBeforeWork);
    State::new(&w.state).add_count("old-1", Path::new("/r/old"), Count::FailedThereBeforeWork);
    let after = State::new(&w.state).counts("old-1");
    assert_eq!((after.failed_there_before_work, after.passed_there, after.failed_there_and_here, after.ran_here_busy), (2, 3, 2, 6));
}

// ---------------------------------------------------------------------------------------------------- rule 3: a path that was not sent

/// A world whose workspace has a folder git ignores (with a file), a file named like a secret, and a link that points outside. (The link is
/// not named `...link`: a command that holds `nk ` never goes, and `link #remote` holds it.)
fn with_unsent_paths(w: &World) {
    std::fs::write(w.ws.join(".gitignore"), "/ignored-dir\n").unwrap();
    std::fs::create_dir_all(w.ws.join("ignored-dir")).unwrap();
    std::fs::write(w.ws.join("ignored-dir/data.bin"), "data").unwrap();
    std::fs::write(w.ws.join("key.pem"), "secret").unwrap();
    let outside = w.root.join("outside.txt");
    std::fs::write(&outside, "o").unwrap();
    std::os::unix::fs::symlink(&outside, w.ws.join("escape")).unwrap();
}

/// Rule 3: a path git ignores, in every form a command names it, keeps the check here with the note, and no call to the machine is made.
#[test]
fn a_path_git_ignores_keeps_the_check_here_in_every_form_it_is_named() {
    let w = World::plain();
    with_unsent_paths(&w);
    std::fs::create_dir_all(w.ws.join("sub")).unwrap();
    for command in [
        "cat $PWD/ignored-dir/data.bin #remote",
        "cat ${PWD}/ignored-dir/data.bin #remote",
        "cat ./ignored-dir/data.bin #remote",
        "cat ignored-dir/data.bin #remote",
        "cat \"$PWD/ignored-dir/data.bin\" #remote",
        "cat 'ignored-dir/data.bin' #remote",
        "F=$PWD/ignored-dir/data.bin cat $F #remote",
        "F=\"./ignored-dir/data.bin\" cat $F #remote",
        "ls ignored-dir/ #remote",
        "cat sub/../ignored-dir/data.bin #remote",
        "echo --roads=ignored-dir/data.bin #remote",
        "test \"$(wc -c < ignored-dir/data.bin)\" -gt 0 #remote",
        &format!("cat {}/ignored-dir/data.bin #remote", w.ws.display()),
    ] {
        let result = w.run(command);
        assert!(result.passed && result.place.is_none(), "{command}: {result:?}");
        let said = result.notes.iter().map(|(_, text)| text.as_str()).find(|text| text.contains(" names ")).unwrap_or_else(|| panic!("{command}: {}", notes_text(&result)));
        assert!(
            said == "check t names ignored-dir/data.bin, which is not sent to nk-test (ignored by git): it ran here"
                || said == "check t names ignored-dir, which is not sent to nk-test (ignored by git): it ran here",
            "{command}: {said}"
        );
        assert!(result.notes.iter().any(|(level, text)| *level == Level::Warn && text == said), "a warning: {}", notes_text(&result));
    }
    assert!(w.calls().is_empty(), "no call to the tool: {:?}", w.calls());
    assert_eq!(w.counts(), Counts::default(), "not a fault of the machine and not a count");
    assert!(State::new(&w.state).paused(0).is_none(), "nothing is paused");
}

/// Rule 3: each reason is said in its own words.
#[test]
fn each_reason_a_path_is_not_sent_is_said_in_its_own_words() {
    let w = World::plain();
    with_unsent_paths(&w);
    for (command, reason, path) in [
        ("cat ignored-dir/data.bin #remote", "ignored by git", "ignored-dir/data.bin"),
        ("cat key.pem #remote", "left out as a secret", "key.pem"),
        ("cat ./escape #remote", "a link that is not sent", "escape"),
    ] {
        let result = w.run(command);
        assert!(result.passed && result.place.is_none(), "{command}: {result:?}");
        let expected = format!("check t names {path}, which is not sent to nk-test ({reason}): it ran here");
        assert!(result.notes.iter().any(|(_, text)| *text == expected), "{command}: wanted `{expected}` in\n{}", notes_text(&result));
    }
    assert!(w.calls().is_empty());
}

/// Rule 3: an absolute path, a word that names nothing, and a tracked or trackable path are let through: the check goes to the machine.
#[test]
fn an_absolute_path_a_word_that_names_nothing_and_a_path_that_is_sent_go_to_the_machine() {
    let w = World::plain();
    with_unsent_paths(&w);
    std::fs::write(w.ws.join("untracked.txt"), "u").unwrap();
    // An absolute path that is not under the workspace is an `extra_file` kind of path: it is put at the same place there.
    let absolute = format!("echo {}/ignored-dir/data.bin #remote", w.root.join("elsewhere").display());
    for command in [
        absolute.as_str(),
        // W4 of the review: a bare word that names a folder is a filter or a subcommand, not the folder.
        "echo ignored-dir #remote",
        "echo nothing/here.bin #remote",
        "echo $PWD/ignored-dir/not-there.bin #remote",
        "cat tracked.txt #remote",
        "cat $PWD/tracked.txt #remote",
        "cat untracked.txt #remote",
        "ls . #remote",
    ] {
        let result = w.run(command);
        assert!(result.passed && result.place.as_deref() == Some("nk-test"), "{command}: {result:?}");
        assert!(result.notes.iter().all(|(_, text)| !text.contains(" names ")), "{command}: {}", notes_text(&result));
    }
}

/// Rule 3: it applies before the work too.
#[test]
fn a_path_that_was_not_sent_keeps_a_check_here_before_the_work_too() {
    let w = World::plain();
    with_unsent_paths(&w);
    let result = before(&w, "cat ignored-dir/data.bin #remote");
    assert!(result.passed && result.place.is_none(), "{result:?}");
    assert!(notes_text(&result).contains("names ignored-dir/data.bin, which is not sent to nk-test (ignored by git): it ran here"));
    assert!(w.calls().is_empty());
}

/// Rule 3: when `git check-ignore` fails, the check runs here with a note that says so, and no call is made and nothing is paused.
#[test]
fn a_git_that_cannot_say_which_paths_are_ignored_makes_the_check_run_here_with_a_note() {
    let w = World::plain();
    with_unsent_paths(&w);
    let broken = w.root.join("broken-git");
    let log = w.root.join("git-asked.log");
    // The subcommand is not the first word: the call starts with the settings that make git safe on a workspace (`-c core.fsmonitor=false` ...).
    std::fs::write(&broken, format!("#!/bin/sh\nsub=\"$1\"\nfor a in \"$@\"; do [ \"$a\" = check-ignore ] && sub=check-ignore; done\necho \"$sub\" >> {}\necho 'fatal: not today' >&2\nexit 2\n", log.display())).unwrap();
    std::fs::set_permissions(&broken, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let checker = RemoteChecker::new(ProcessChecker::new(), w.checker.remote().clone().with_git(&broken), w.repos.clone());
    let result = checker.run_with(&w.check("cat tracked.txt #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(result.passed && result.place.is_none(), "{result:?}");
    let notes = notes_text(&result);
    assert!(notes.contains("Warn: check t ran here: it could not be looked at which paths it names") && notes.contains("git check-ignore failed (exit 2): fatal: not today"), "{notes}");
    assert!(w.calls().is_empty() && State::new(&w.state).paused(0).is_none());
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().collect::<Vec<_>>(), ["check-ignore"], "git was asked once, and only that");
    // A command that names no path that exists does not ask git which paths are ignored at all.
    let _ = checker.run_with(&w.check("echo plain #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    let asked = std::fs::read_to_string(&log).unwrap();
    assert_eq!(asked.lines().filter(|line| *line == "check-ignore").count(), 1, "no second look: {asked}");
}

/// W4 of the review: a path git cannot judge (exit 128: beyond a link, in a submodule) keeps the check here with a note that names that
/// path, and git is asked about the others one by one; it is not "the whole look failed".
#[test]
fn a_path_git_cannot_judge_is_named_and_does_not_fail_the_whole_look() {
    let w = World::plain();
    let picky = w.root.join("picky-git");
    // Exits 128 for a batch and for the path `tracked.txt`, 1 (nothing ignored) for any other single path.
    std::fs::write(&picky, "#!/bin/sh\ncase \" $* \" in *\" check-ignore \"*) ;; *) exec /usr/bin/git \"$@\";; esac\ninput=$(cat | tr '\\0' ' ')\ncase \"$input\" in *tracked.txt*) echo 'fatal: beyond a symbolic link' >&2; exit 128;; esac\nexit 1\n").unwrap();
    std::fs::set_permissions(&picky, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(w.ws.join("other.txt"), "o").unwrap();
    let checker = RemoteChecker::new(ProcessChecker::new(), w.checker.remote().clone().with_git(&picky), w.repos.clone());
    let result = checker.run_with(&w.check("cat other.txt tracked.txt #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(result.passed && result.place.is_none(), "{result:?}");
    assert!(notes_text(&result).contains("Warn: check t names tracked.txt, which is not sent to nk-test (git could not say whether it is sent): it ran here"), "{}", notes_text(&result));
    assert!(w.calls().is_empty() && State::new(&w.state).paused(0).is_none());
    // The path git can judge alone goes to the machine.
    let went = checker.run_with(&w.check("cat other.txt #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(went.place.as_deref() == Some("nk-test"), "{went:?}");
}

/// Rule 3 and rule 1: a check kept here for a path that was not sent is a check that never was to go, so when it is heavy it takes
/// room, and when it is light it takes none.
#[test]
fn a_check_kept_here_by_an_unsent_path_takes_room_when_it_is_heavy_and_none_when_it_is_light() {
    let w = World::plain();
    with_unsent_paths(&w);
    let tmp = tempfile::tempdir().unwrap();
    let room = nk_room::Room::at(tmp.path().join("room")).with_wait_limit(Duration::from_secs(1));
    let held = room.acquire("the test", &CancelToken::new()).unwrap();
    assert!(held.holds_a_slot());
    let checker = RemoteChecker::new(ProcessChecker::new().with_room(room), w.checker.remote().clone(), w.repos.clone());
    let _ = nk_room::take_wait_notes();
    // Light: `cat` and `wc` are light programs; it runs at once.
    let began = Instant::now();
    let light = checker.run_with(&w.check("cat ignored-dir/data.bin | wc -c #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(light.passed && light.place.is_none(), "{light:?}");
    assert!(began.elapsed() < Duration::from_millis(900), "a light check does not wait for the room: {:?}", began.elapsed());
    assert!(nk_room::take_wait_notes().is_empty());
    // Heavy: `sleep` is not light; the slot is held, so it waits for the limit and then runs without room, and says so.
    let heavy = checker.run_with(&w.check("sleep 0.1; cat ignored-dir/data.bin #remote", 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    assert!(heavy.passed && heavy.place.is_none(), "{heavy:?}");
    let notes = nk_room::take_wait_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].text.contains("ran without it") && notes[0].text.contains("the test"), "{}", notes[0].text);
    assert!(w.calls().is_empty(), "neither went to the machine");
    drop(held);
}

// ---------------------------------------------------------------------------------------------------- N4: a light check never goes

/// N4 of the review: a light check (every program it starts is in the room's list) runs here at once, whatever `send_when` it holds; a heavy
/// one with the same text goes. With no room given no check is light, as before.
#[test]
fn a_light_check_never_goes_to_the_machine_whatever_its_text_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let room = nk_room::Room::at(tmp.path().join("room"));
    let w = World::plain();
    let checker = RemoteChecker::new(ProcessChecker::new().with_room(room), w.checker.remote().clone(), w.repos.clone());
    let run = |command: &str| checker.run_with(&w.check(command, 30), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    let light = run("grep -q a tracked.txt || echo none #remote");
    assert!(light.passed && light.place.is_none() && light.notes.is_empty(), "{light:?}");
    assert!(w.calls().is_empty(), "a light check made no call to the machine: {:?}", w.calls());
    let heavy = run("sleep 0.1; echo goes #remote");
    assert!(heavy.passed && heavy.place.as_deref() == Some("nk-test"), "{heavy:?}");
    assert!(!w.calls().is_empty());
    // No room given: nothing is light (nothing is asked of the room either way), and the check goes as it did.
    let w2 = World::plain();
    let went = w2.run("echo goes-without-a-room #remote");
    assert!(went.place.as_deref() == Some("nk-test"), "{went:?}");
}

// ---------------------------------------------------------------------------------------------------- N3: the built-in texts

/// N3 of the review: the names of programs among the built-in texts match only where a word starts; the two variables match anywhere.
#[test]
fn the_built_in_texts_match_where_a_word_starts_and_nk_base_anywhere() {
    use crate::settings::RepoRule;
    let rule = RepoRule { repo: PathBuf::from("/r"), send_when: vec!["#remote".into()], never_when: Vec::new(), extra_files: Vec::new(), setup: Vec::new(), env: Vec::new(), confirm_fail_here: true, send_also: Vec::new(), refused: None };
    for goes in ["cat ./out-link #remote", "cat a-link #remote", "echo unlink x #remote", "cargo test --nkx #remote", "echo mygit x #remote", "echo reXcodebuild #remote"] {
        assert!(rule.chooses(goes), "should go: {goes}");
    }
    for stays in [
        "nk run x #remote",
        "grep x f && nk check y #remote",
        "echo a; git diff #remote",
        "(git diff) #remote",
        "true|git log #remote",
        "x\tgit status #remote",
        "xcodebuild -scheme A build #remote",
        "cd x && xcrun simctl list #remote",
        "echo $NK_BASE #remote",
        "echo a$NK_PHASE_BASE #remote",
        "git status #remote",
    ] {
        assert!(!rule.chooses(stays), "should stay here: {stays}");
    }
    // A repository's own `never_when` texts stay plain substring matches.
    let own = RepoRule { never_when: vec!["link".into()], ..rule };
    assert!(!own.chooses("cat a-link #remote"));
}
