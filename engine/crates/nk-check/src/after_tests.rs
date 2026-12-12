//! The check runner owns what it starts, tells the engine how to find it
//! again, and leaves nothing behind.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::fs;
use std::process::{Command, Stdio};
use std::sync::Mutex;

fn sh(name: &str, script: &str, timeout_secs: u64) -> CheckSpec {
    CheckSpec { name: name.into(), argv: vec!["sh".into(), "-c".into(), script.into()], timeout_secs }
}

fn alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

fn gone(pid: &str) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if !alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

fn read_pid(path: &Path) -> String {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if let Ok(text) = fs::read_to_string(path)
            && !text.trim().is_empty()
        {
            return text.trim().to_string();
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("pid file {} never appeared", path.display());
}

/// Every call of `started`, in order.
fn marked(check: &CheckSpec, dir: &Path, cancel: &CancelToken) -> (Outcome<CheckResult>, Vec<(u32, u64, u64)>) {
    let calls: Mutex<Vec<(u32, u64, u64)>> = Mutex::new(Vec::new());
    let result = ProcessChecker::new().run_marked(check, dir, cancel, &|pid, started, tag| {
        calls.lock().unwrap().push((pid, started, tag));
        Ok(())
    });
    let calls = calls.into_inner().unwrap();
    (result, calls)
}

/// A tool that leaves a command in a session of its own behind, writes that command's pid
/// to `$1`, and ends by itself. The command is `sleep`, one of the system's own programs: it
/// shows no tag, so only a watch can find it.
const LEAVES_ONE_BEHIND: &str = r#"perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 </dev/null >/dev/null 2>&1 & echo \$! > \"$ARGV[0]\"; sleep 0.5"' "$1" </dev/null >/dev/null 2>&1 &
sleep 1; exit 0"#;

fn leaving(pid_file: &Path) -> CheckSpec {
    CheckSpec {
        name: "leaves".into(),
        argv: vec!["sh".into(), "-c".into(), LEAVES_ONE_BEHIND.into(), "sh".into(), pid_file.display().to_string()],
        timeout_secs: 60,
    }
}

#[test]
fn a_check_tells_its_tag_alone_before_it_starts_and_all_three_numbers_when_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("self.pid");
    let check = CheckSpec {
        name: "who".into(),
        argv: vec!["sh".into(), "-c".into(), "echo $$ > \"$0\"".into(), pid_file.display().to_string()],
        timeout_secs: 10,
    };
    let (result, calls) = marked(&check, dir.path(), &CancelToken::new());
    assert!(result.unwrap().passed);
    assert_eq!(calls.len(), 2, "told twice: {calls:?}");
    let (first, second) = (calls[0], calls[1]);
    assert_eq!((first.0, first.1), (0, 0), "before the start: the tag alone");
    assert_ne!(first.2, 0, "a tag marks something");
    assert_eq!(second.2, first.2, "the same tag both times");
    assert_eq!(second.0.to_string(), read_pid(&pid_file), "the second call names the command itself");
    assert_ne!(second.1, 0, "and when it started");
}

#[test]
fn the_tag_is_told_before_the_command_has_started() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let seen_first: Mutex<Option<bool>> = Mutex::new(None);
    let check = sh("touch", &format!("touch '{}'", marker.display()), 10);
    let result = ProcessChecker::new().run_marked(&check, dir.path(), &CancelToken::new(), &|pid, _, _| {
        let mut seen = seen_first.lock().unwrap();
        if pid == 0 && seen.is_none() {
            *seen = Some(marker.exists());
        }
        Ok(())
    });
    assert!(result.unwrap().passed);
    assert_eq!(*seen_first.lock().unwrap(), Some(false), "the command had not run yet when the tag was told");
}

#[test]
fn a_check_carries_the_tag_it_told_in_its_environment() {
    let dir = tempfile::tempdir().unwrap();
    let (result, calls) = marked(&sh("env", "env | grep '^NK_OWNED_'", 10), dir.path(), &CancelToken::new());
    let result = result.unwrap();
    assert!(result.passed, "{}", result.output_tail);
    let tag = calls[0].2;
    assert!(result.output_tail.contains(&format!("NK_OWNED_{tag:016x}=1")), "{}", result.output_tail);
}

#[test]
fn a_command_that_cannot_start_tells_the_tag_and_never_the_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let check = CheckSpec { name: "nope".into(), argv: vec!["nk-no-such-program-xyz".into()], timeout_secs: 5 };
    let (result, calls) = marked(&check, dir.path(), &CancelToken::new());
    assert!(!result.unwrap().passed);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!((calls[0].0, calls[0].1), (0, 0));
}

#[test]
fn a_check_whose_tool_leaves_something_in_a_session_of_its_own_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("left.pid");
    let result = ProcessChecker::new().run(&leaving(&pid_file), dir.path(), &CancelToken::new()).unwrap();
    assert!(result.passed, "{}", result.output_tail);
    let left = read_pid(&pid_file);
    assert!(gone(&left), "process {left}, left in a session of its own, still runs after the check");
}

#[test]
fn a_timeout_ends_what_a_tool_started_in_a_session_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("left.pid");
    let script = r#"perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 </dev/null >/dev/null 2>&1 & echo \$! > \"$ARGV[0]\"; sleep 300"' "$1" </dev/null >/dev/null 2>&1 &
sleep 300"#;
    let check = CheckSpec {
        name: "hang".into(),
        argv: vec!["sh".into(), "-c".into(), script.into(), "sh".into(), pid_file.display().to_string()],
        timeout_secs: 2,
    };
    let result = ProcessChecker::new().run(&check, dir.path(), &CancelToken::new()).unwrap();
    assert!(result.timed_out);
    let left = read_pid(&pid_file);
    assert!(gone(&left), "process {left} outlived the timeout");
}

#[test]
fn a_cancel_ends_what_a_tool_started_in_a_session_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("left.pid");
    let script = r#"perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 </dev/null >/dev/null 2>&1 & echo \$! > \"$ARGV[0]\"; sleep 300"' "$1" </dev/null >/dev/null 2>&1 &
sleep 300"#;
    let check = CheckSpec {
        name: "long".into(),
        argv: vec!["sh".into(), "-c".into(), script.into(), "sh".into(), pid_file.display().to_string()],
        timeout_secs: 120,
    };
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let waiting = pid_file.clone();
    let handle = thread::spawn(move || {
        let _ = read_pid(&waiting);
        trigger.cancel();
    });
    let fault = ProcessChecker::new().run(&check, dir.path(), &cancel).unwrap_err();
    handle.join().unwrap();
    assert_eq!(fault.kind, FaultKind::Cancelled);
    let left = read_pid(&pid_file);
    assert!(gone(&left), "process {left} outlived the cancel");
}


#[test]
fn a_check_that_leaves_a_system_program_in_its_own_session_and_ends_at_once_leaves_nothing() {
    // No look of the watch can have seen the `sleep` under the command.
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("left.pid");
    let check = CheckSpec {
        name: "orphans".into(),
        argv: vec!["sh".into(), "-c".into(), "sleep 300 >/dev/null 2>&1 </dev/null & echo $! > \"$1\"; exit 0".into(), "sh".into(), pid_file.display().to_string()],
        timeout_secs: 60,
    };
    let result = ProcessChecker::new().run(&check, dir.path(), &CancelToken::new()).unwrap();
    assert!(result.passed, "{}", result.output_tail);
    let left = read_pid(&pid_file);
    assert!(gone(&left), "process {left}, orphaned the moment the command ended, still runs");
}

// ------------------------------------------------------------ round 3: a record that cannot be written

/// The first record fails: the command is never started (the stand-in would leave a file).
#[test]
fn a_check_whose_first_record_cannot_be_written_is_not_started_and_the_fault_is_the_checks() {
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("ran");
    let check = sh("touches", &format!("touch '{}'", trace.display()), 10);
    let calls = Mutex::new(0);
    let fault = ProcessChecker::new()
        .run_marked(&check, dir.path(), &CancelToken::new(), &|_, _, _| {
            *calls.lock().unwrap() += 1;
            Err(Fault::io("disk full"))
        })
        .unwrap_err();
    assert_eq!(fault, Fault::io("disk full"));
    assert_eq!(*calls.lock().unwrap(), 1, "told once, and then nothing was started");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!trace.exists(), "the command did not run");
}

/// The second record fails: the command is ended through the watch and collected.
#[test]
fn a_check_whose_second_record_cannot_be_written_is_ended_and_the_fault_is_the_checks() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("left.pid");
    let check = CheckSpec {
        name: "long".into(),
        argv: vec!["sh".into(), "-c".into(), "sleep 300 & echo $! > \"$1\"; wait".into(), "sh".into(), pid_file.display().to_string()],
        timeout_secs: 120,
    };
    let command_pid = Mutex::new(0u32);
    let fault = ProcessChecker::new()
        .run_marked(&check, dir.path(), &CancelToken::new(), &|pid, _, _| {
            if pid == 0 {
                return Ok(());
            }
            *command_pid.lock().unwrap() = pid;
            Err(Fault::io("disk full"))
        })
        .unwrap_err();
    assert_eq!(fault, Fault::io("disk full"));
    let pid = command_pid.lock().unwrap().to_string();
    assert!(gone(&pid), "the command {pid} was ended");
}

/// A panic in the caller's record function unwinds through the runner: the command goes too.
#[test]
fn a_check_that_unwinds_ends_the_command_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let check = sh("long", "sleep 300 & wait", 120);
    let command_pid = Mutex::new(0u32);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = ProcessChecker::new().run_marked(&check, dir.path(), &CancelToken::new(), &|pid, _, _| {
            if pid != 0 {
                *command_pid.lock().unwrap() = pid;
                panic!("the caller's record function panicked");
            }
            Ok(())
        });
    }));
    assert!(unwound.is_err());
    let pid = command_pid.lock().unwrap().to_string();
    assert!(pid != "0" && gone(&pid), "the command {pid} was ended when the runner unwound");
}

// ---------------------------------------------------------------- `run_with`

/// A check that passes only when `NK_BASE` holds exactly `abc123`.
fn wants_base() -> CheckSpec {
    sh("wants-base", r#"test "$NK_BASE" = abc123"#, 10)
}

#[test]
fn a_check_that_needs_nk_base_passes_only_when_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let checker = ProcessChecker::new();
    let with = checker.run_with(&wants_base(), dir.path(), &CancelToken::new(), &[("NK_BASE", "abc123")], &|_, _, _| Ok(())).unwrap();
    assert!(with.passed, "{}", with.output_tail);
    let without = checker.run_marked(&wants_base(), dir.path(), &CancelToken::new(), &|_, _, _| Ok(())).unwrap();
    assert!(!without.passed, "no variable given, none set");
    let plain = checker.run(&wants_base(), dir.path(), &CancelToken::new()).unwrap();
    assert!(!plain.passed);
}

#[test]
fn a_variable_that_is_not_the_engines_own_is_refused_and_the_command_is_not_started() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let check = sh("would-run", &format!("touch '{}'", marker.display()), 10);
    for name in ["GH_TOKEN", "ANTHROPIC_API_KEY", "PATH", "nk_base", "NK_base", "NK", "NK-BASE", "NK_BA SE", "NK_BASE=x", "", "NKX_BASE", "NK_ÅÄ"] {
        let calls = Mutex::new(0u32);
        let result = ProcessChecker::new().run_with(&check, dir.path(), &CancelToken::new(), &[("NK_BASE", "abc123"), (name, "x")], &|_, _, _| {
            *calls.lock().unwrap() += 1;
            Ok(())
        });
        let fault = result.expect_err(name);
        assert_eq!(fault.kind, FaultKind::Invalid, "{name}: {fault}");
        assert!(fault.message.contains("would-run"), "the fault names the check: {fault}");
        assert_eq!(*calls.lock().unwrap(), 0, "{name}: nothing was written down, so nothing was started");
        assert!(!marker.exists(), "{name}: the command was started");
    }
}

#[test]
fn a_variable_the_engine_names_with_capitals_digits_and_underscores_after_nk_reaches_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let check = sh("sees-both", r#"test "$NK_BASE" = abc123 && test "$NK_PHASE_BASE" = def456 && test "$NK_X_2" = y"#, 10);
    let vars = [("NK_BASE", "abc123"), ("NK_PHASE_BASE", "def456"), ("NK_X_2", "y")];
    let result = ProcessChecker::new().run_with(&check, dir.path(), &CancelToken::new(), &vars, &|_, _, _| Ok(())).unwrap();
    assert!(result.passed, "{}", result.output_tail);
}

#[test]
fn run_with_still_marks_the_command_the_way_run_marked_does() {
    let dir = tempfile::tempdir().unwrap();
    let calls: Mutex<Vec<(u32, u64, u64)>> = Mutex::new(Vec::new());
    let result = ProcessChecker::new()
        .run_with(&wants_base(), dir.path(), &CancelToken::new(), &[("NK_BASE", "abc123")], &|pid, started, tag| {
            calls.lock().unwrap().push((pid, started, tag));
            Ok(())
        })
        .unwrap();
    assert!(result.passed);
    let calls = calls.into_inner().unwrap();
    assert_eq!(calls.len(), 2, "once before the start, once when it runs");
    assert_eq!((calls[0].0, calls[0].1), (0, 0));
    assert!(calls[1].0 != 0);
}
