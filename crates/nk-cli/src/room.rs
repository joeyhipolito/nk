//! `nk room`: one limit on heavy work for the whole Mac. The room itself is `nk-room`;
//! this file is the two commands.
//!
//! - `nk room run [--name TEXT] [--wait-secs N] -- <command> [args...]` waits for room, then runs
//!   the command as its child with the terminal it was given, and exits with the command's own
//!   exit code (128 plus the signal when a signal ended it). While it waits it writes a line to
//!   stderr at the start and one each minute; when room is free at once it writes nothing.
//! - `nk room status [--json]` prints the slots, the waiters, and the Mac's own signals.
//! - `nk room usage [--hours N] [--json]` is in `room_usage.rs`.

use crate::commands::{EXIT_FAILED, EXIT_OK, EXIT_USAGE};
use crate::wiring::stderr_line;
use nk_core::{CancelToken, FaultKind, Outcome, now_ms};
use nk_room::{How, Room, human};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::time::Duration;

/// The command was found but could not be run (not executable).
const EXIT_CANNOT_RUN: i32 = 126;
/// The command was not found.
const EXIT_NOT_FOUND: i32 = 127;

/// The flags of `nk room run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoomRunArgs {
    /// `--name`: what the room calls this job. The command's program name when not given.
    pub name: Option<String>,
    /// `--wait-secs`: in place of the settings' `wait_secs`.
    pub wait_secs: Option<u64>,
    /// The program and its arguments, as written after `--`. Never empty.
    pub command: Vec<String>,
}

/// `nk room run`: this Mac's room, the real terminal.
pub(crate) fn run_room_run(args: &RoomRunArgs) -> i32 {
    run_in(&Room::from_env(), args, &mut |line| stderr_line(line))
}

/// `nk room status`.
pub(crate) fn run_room_status(json: bool) -> i32 {
    match status_in(&Room::from_env(), json, now_ms()) {
        Ok(text) => {
            // A closed pipe (`nk room status | head`) is not an error.
            let _ = writeln!(std::io::stdout(), "{text}");
            EXIT_OK
        }
        Err(fault) => {
            stderr_line(&format!("nk: {}", fault.message));
            exit_for(fault.kind)
        }
    }
}

/// What the status says, as text or as JSON. Refuses, as a job would, when the room's settings are wrong.
fn status_in(room: &Room, json: bool, now: u64) -> Outcome<String> {
    let status = room.status()?;
    if json {
        serde_json::to_string_pretty(&status).map_err(|e| nk_core::Fault::internal(format!("cannot encode the status: {e}")))
    } else {
        Ok(status.text(now))
    }
}

/// Waits for room in `room`, runs the command, and returns the exit code. `say` takes each line for the person.
fn run_in(room: &Room, args: &RoomRunArgs, say: &mut dyn FnMut(&str)) -> i32 {
    let Some(program) = args.command.first() else {
        say("nk: nk room run needs a command after `--`");
        return EXIT_USAGE;
    };
    let room = match args.wait_secs {
        Some(secs) => room.clone().with_wait_limit(Duration::from_secs(secs)),
        None => room.clone(),
    };
    let name = args.name.clone().unwrap_or_else(|| program_name(program));
    let folder = std::env::current_dir().unwrap_or_default();
    let held = match room.acquire_in(&name, &folder, &CancelToken::new(), &mut |waiting| say(&waiting.to_string())) {
        Ok(held) => held,
        Err(fault) => {
            say(&format!("nk: {}", fault.message));
            return exit_for(fault.kind);
        }
    };
    match held.how() {
        How::Off => say("nk: the room is off (NK_ROOM=off): running at once and taking no slot"),
        How::WithoutRoom { held_by } => say(&format!(
            "nk: no room on this Mac after waiting {}: running without it ({held_by})",
            human(held.waited().as_secs())
        )),
        How::Despite { reason, signal: true } => say(&format!("nk: waited {} for room on this Mac, ran despite: {reason}", human(held.waited().as_secs()))),
        How::Despite { reason, signal: false } => {
            say(&format!("nk: no room on this Mac after waiting {}: running with the free slot at the wait limit ({reason})", human(held.waited().as_secs())))
        }
        How::Granted | How::PassedThrough => {}
    }
    // The terminal is passed straight through (the command inherits stdin, stdout and stderr). The child is
    // told it is a holder's child, so an `nk room run` or a check inside it takes nothing. While it runs, Ctrl-C and
    // quit are left to it (this process ignores them, so that the slot is kept until the command has really ended),
    // and terminate and hang-up sent to this process are sent on to it.
    let ran = nk_proc::run_shielded(Command::new(program).args(&args.command[1..]).env(nk_room::HELD_VAR, "1"));
    // The slot is given back once the command has ended, not before.
    drop(held);
    match ran {
        Ok(status) => exit_code(status),
        Err(e) => {
            say(&format!("nk: cannot run `{program}`: {e}"));
            if e.kind() == std::io::ErrorKind::NotFound { EXIT_NOT_FOUND } else { EXIT_CANNOT_RUN }
        }
    }
}

/// The command's own exit code, or 128 plus the signal that ended it.
fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// What a fault from the room means for the exit code: settings it refused are a usage error.
pub(crate) fn exit_for(kind: FaultKind) -> i32 {
    match kind {
        FaultKind::Invalid => EXIT_USAGE,
        FaultKind::Cancelled => crate::commands::EXIT_CANCELLED,
        _ => EXIT_FAILED,
    }
}

/// The name a job gets when none was given: the program's own name, never its arguments (they can hold secrets).
fn program_name(program: &str) -> String {
    std::path::Path::new(program).file_name().map_or_else(|| program.to_string(), |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_room::{Pressure, Signals};
    use std::sync::Arc;

    #[derive(Debug)]
    struct Calm;

    impl Signals for Calm {
        fn memory_pressure(&self) -> Option<Pressure> {
            Some(Pressure::Normal)
        }
        fn swap_used_bytes(&self) -> Option<u64> {
            Some(0)
        }
        fn free_disk_bytes(&self) -> Option<u64> {
            Some(500 * nk_room::GIB)
        }
    }

    fn room(dir: &std::path::Path) -> Room {
        Room::at(dir).with_signals(Arc::new(Calm)).with_poll(Duration::from_millis(10))
    }

    fn args(command: &[&str]) -> RoomRunArgs {
        RoomRunArgs { name: Some("test-job".into()), wait_secs: None, command: command.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn room_cli_the_exit_code_of_the_command_is_the_exit_code_of_nk_room_run_and_room_at_once_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut said = Vec::new();
        assert_eq!(run_in(&room(dir.path()), &args(&["sh", "-c", "exit 7"]), &mut |l| said.push(l.to_string())), 7);
        assert!(said.is_empty(), "nothing is written when room is free at once: {said:?}");
        assert_eq!(run_in(&room(dir.path()), &args(&["true"]), &mut |_| {}), 0);
    }

    #[test]
    fn room_cli_a_command_ended_by_a_signal_gives_128_plus_the_signal() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(run_in(&room(dir.path()), &args(&["sh", "-c", "kill -TERM $$"]), &mut |_| {}), 128 + 15);
        assert_eq!(run_in(&room(dir.path()), &args(&["sh", "-c", "kill -KILL $$"]), &mut |_| {}), 128 + 9);
    }

    #[test]
    fn room_cli_a_command_that_is_not_there_is_127_and_the_slot_is_given_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut said = Vec::new();
        assert_eq!(run_in(&room(dir.path()), &args(&["/no/such/program-for-nk-room"]), &mut |l| said.push(l.to_string())), 127);
        assert!(said.iter().any(|l| l.contains("cannot run")), "{said:?}");
        assert!(room(dir.path()).status().unwrap().slots[0].free, "the slot was given back");
    }

    #[test]
    fn room_cli_the_command_runs_as_a_holders_child() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("held.txt");
        // The command writes the variable it was given.
        let script = format!("echo \"$NK_ROOM_HELD\" > {}", out.display());
        assert_eq!(run_in(&room(dir.path()), &args(&["sh", "-c", &script]), &mut |_| {}), 0);
        assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "1");
    }

    #[test]
    fn room_cli_a_start_held_back_by_a_signal_runs_after_signal_wait_secs_and_the_line_says_it_ran_despite_it() {
        #[derive(Debug)]
        struct Pressed;
        impl Signals for Pressed {
            fn memory_pressure(&self) -> Option<Pressure> {
                Some(Pressure::Warning)
            }
            fn swap_used_bytes(&self) -> Option<u64> {
                None
            }
            fn free_disk_bytes(&self) -> Option<u64> {
                None
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let pressed = Room::at(dir.path()).with_signals(Arc::new(Pressed)).with_poll(Duration::from_millis(10)).with_signal_wait_limit(Duration::from_millis(300));
        let mut said = Vec::new();
        assert_eq!(run_in(&pressed, &args(&["sh", "-c", "exit 4"]), &mut |l| said.push(l.to_string())), 4, "the command ran and its exit code is the result");
        let said = said.join("\n");
        assert!(said.contains("waiting for room on this Mac: memory pressure is warning"), "{said}");
        assert!(said.contains("nk: waited ") && said.contains("ran despite: memory pressure is warning"), "{said}");
    }

    #[test]
    fn room_cli_settings_the_room_refuses_are_exit_2_and_the_command_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("room.json"), r#"{"heavy_slots": 0}"#).unwrap();
        let ran = dir.path().join("ran");
        let mut said = Vec::new();
        let code = run_in(&room(dir.path()), &args(&["touch", &ran.display().to_string()]), &mut |l| said.push(l.to_string()));
        assert_eq!(code, 2);
        assert!(said.join("\n").contains("`heavy_slots`"), "{said:?}");
        assert!(!ran.exists());
    }

    #[test]
    fn room_cli_a_job_that_waits_past_its_limit_runs_anyway_and_says_who_held_the_room() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        let _holder = room.acquire("the-pipeline", &CancelToken::new()).unwrap();
        let mut said = Vec::new();
        let mut late = args(&["true"]);
        late.wait_secs = Some(1);
        assert_eq!(run_in(&room, &late, &mut |l| said.push(l.to_string())), 0);
        let said = said.join("\n");
        assert!(said.contains("waiting for room on this Mac: the-pipeline has it"), "{said}");
        assert!(said.contains("running without it (held by the-pipeline)"), "{said}");
    }

    #[test]
    fn room_cli_the_status_says_every_field_in_json_and_at_most_twelve_lines_in_text() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        let _holder = room.acquire("lane-a", &CancelToken::new()).unwrap();
        let json: serde_json::Value = serde_json::from_str(&status_in(&room, true, now_ms()).unwrap()).unwrap();
        for key in ["room_dir", "enabled", "heavy_slots", "wait_secs", "min_free_disk_gb", "signal_wait_secs", "slots", "waiters", "memory_pressure", "swap_used_mb", "free_disk_gb"] {
            assert!(json.get(key).is_some(), "{key} is in the JSON: {json}");
        }
        assert_eq!(json["slots"][0]["name"], "lane-a");
        assert_eq!(json["memory_pressure"], "normal");
        let text = status_in(&room, false, now_ms()).unwrap();
        assert!(text.lines().count() <= 12 && text.contains("slot 0: held by lane-a"), "{text}");
    }

    #[test]
    fn a_job_is_called_by_its_program_when_it_is_given_no_name() {
        assert_eq!(program_name("/usr/bin/cargo"), "cargo");
        assert_eq!(program_name("cargo"), "cargo");
    }
}
