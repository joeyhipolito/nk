//! The hold on managed work as the `nika` program gives it. `nika run control
//! --json` carries `hold` (absent from an older server or `nika`), `nika hold seen`, `nika run
//! pause` and `nika run resume` say what the runner has, and a failed call is sorted by the way
//! `nika` ended: 6 a conflict, 5 a refusal, 4 (or an older program's words) not available.
//!
//! The fake `nika` records its arguments and ends the way a flag file in its folder says
//! (`exit` holds the status, `say` the words printed on standard error).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; } >> "$dir/calls.log"
if [ -f "$dir/say" ]; then cat "$dir/say" >&2; fi
if [ -f "$dir/exit" ]; then exit "$(cat "$dir/exit")"; fi
if [ "$1 $2" = "run control" ]; then cat "$dir/control.json"; fi
if [ "$1 $2" = "run show" ]; then cat "$dir/show.json"; fi
if [ "$1 $2" = "run append" ]; then cat >> "$dir/appended"; fi
exit 0
"#;

struct Fake {
    dir: TempDir,
}

impl Fake {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crew");
        std::fs::write(&path, SCRIPT).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.path().join("control.json"), "{}").unwrap();
        Self { dir }
    }
    fn cli(&self) -> NikaCli {
        NikaCli::new(self.dir.path().join("crew"), None, None, Duration::from_secs(10))
    }
    fn set(&self, file: &str, contents: &str) {
        std::fs::write(self.dir.path().join(file), contents).unwrap();
    }
    fn ends(&self, status: u8, words: &str) {
        self.set("exit", &status.to_string());
        self.set("say", words);
    }
    fn calls(&self) -> Vec<Vec<String>> {
        let text = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        text.split('\u{1e}').filter(|call| !call.is_empty()).map(|call| call.split('\u{1f}').filter(|a| !a.is_empty()).map(str::to_string).collect()).collect()
    }
}

#[test]
fn the_hold_of_the_control_answer_comes_through_whole_with_the_runs_let_carry_on() {
    let fake = Fake::new();
    fake.set(
        "control.json",
        r#"{"stops":[{"run_id":"run_a","at":5}],"hold":{"seq":4,"on":true,"by":"mem_joan","by_username":"@joan","at":1700000000000,"carry_on":["run_b","run_c"]}}"#,
    );
    let control = fake.cli().control().unwrap();
    let hold = control.hold.expect("the answer has a hold");
    assert_eq!((hold.seq, hold.on, hold.at), (4, true, Some(1_700_000_000_000)));
    assert_eq!((hold.by.as_deref(), hold.username()), (Some("mem_joan"), Some("joan")));
    assert_eq!(hold.carry_on, ["run_b", "run_c"]);
    assert_eq!(control.stops.len(), 1, "the stops are still read beside it");
    assert_eq!(fake.calls(), [["run", "control", "--json"]]);
}

#[test]
fn a_hold_that_was_never_used_is_number_0_and_off_and_an_answer_with_no_hold_is_an_older_nika() {
    let fake = Fake::new();
    fake.set("control.json", r#"{"hold":{"seq":0,"on":false}}"#);
    let hold = fake.cli().control().unwrap().hold.expect("a hold of number 0 is still a hold");
    assert_eq!((hold.seq, hold.on, hold.by, hold.at, hold.carry_on.len()), (0, false, None, None, 0));

    fake.set("control.json", r#"{"stops":[]}"#);
    assert_eq!(fake.cli().control().unwrap().hold, None, "no hold in the answer: the server or the nika program is older");
    fake.set("control.json", "{}");
    assert_eq!(fake.cli().control().unwrap().hold, None);
}

#[test]
fn hold_seen_says_the_number_the_runner_its_computer_and_how_many_steps_are_in_progress() {
    let fake = Fake::new();
    fake.cli().hold_seen(7, "runner-1f3a", Some("Joan's Mac"), 2).unwrap();
    fake.cli().hold_seen(8, "runner-1f3a", None, 0).unwrap();
    fake.cli().hold_seen(9, "runner-1f3a", Some("  "), 1).unwrap();
    assert_eq!(
        fake.calls(),
        [
            vec!["hold", "seen", "7", "--runner", "runner-1f3a", "--machine", "Joan's Mac", "--active", "2"],
            vec!["hold", "seen", "8", "--runner", "runner-1f3a", "--active", "0"],
            vec!["hold", "seen", "9", "--runner", "runner-1f3a", "--active", "1"],
        ],
        "an empty computer is none, and nothing goes through a shell"
    );
}

#[test]
fn pausing_and_resuming_a_run_say_the_hold_number_and_the_runners_own_count() {
    let fake = Fake::new();
    fake.cli().run_pause("run_a", 3, 1).unwrap();
    fake.cli().run_resume("run_a", 3, 2).unwrap();
    assert_eq!(
        fake.calls(),
        [vec!["run", "pause", "run_a", "--seq", "3", "--change", "1"], vec!["run", "resume", "run_a", "--seq", "3", "--change", "2"]]
    );
}

#[test]
fn a_failed_hold_call_is_sorted_by_the_way_nika_ended() {
    let fake = Fake::new();
    let cli = fake.cli();
    fake.ends(6, "crew: conflict: the hold is at change 9");
    assert!(matches!(cli.hold_seen(7, "r", None, 0), Err(HoldError::Conflict(why)) if why.contains("change 9")));
    assert!(matches!(cli.run_pause("run_a", 3, 1), Err(HoldError::Conflict(_))), "a run that is not running is a conflict too");
    fake.ends(5, "crew: forbidden");
    assert!(matches!(cli.run_resume("run_a", 3, 1), Err(HoldError::Refused(_))));
    fake.ends(4, "crew: this server does not know \"hold seen\": it is older than this nika, so it cannot do that yet");
    assert!(matches!(cli.hold_seen(7, "r", None, 0), Err(HoldError::NotAvailable(_))));
    fake.ends(1, "crew: unknown command \"hold\"; run `nika help`");
    assert!(matches!(cli.hold_seen(7, "r", None, 0), Err(HoldError::NotAvailable(_))), "an older nika's usage error");
    fake.ends(1, "crew: unknown run command \"pause\"; use create, append, show");
    assert!(matches!(cli.run_pause("run_a", 3, 1), Err(HoldError::NotAvailable(_))));
    fake.ends(1, "crew: cannot reach the server");
    assert!(matches!(cli.hold_seen(7, "r", None, 0), Err(HoldError::Failed(_))), "no answer is not a conflict and not an older server");
    fake.ends(2, "crew: wait timed out");
    assert!(matches!(cli.run_pause("run_a", 3, 1), Err(HoldError::Failed(_))));
}

#[test]
fn a_hold_call_that_does_not_answer_in_five_seconds_is_failed_never_a_conflict() {
    let fake = Fake::new();
    let path = fake.dir.path().join("crew");
    std::fs::write(&path, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let started = std::time::Instant::now();
    let answer = fake.cli().hold_seen(1, "r", None, 0);
    assert!(matches!(answer, Err(HoldError::Failed(_))), "{answer:?}");
    assert!(started.elapsed() < Duration::from_secs(15), "the short limit of the control questions applies");
}

// ------------------------------------------------------------------------- round 2, item 1

#[test]
fn empty_output_from_run_control_is_a_failed_read_never_an_older_nika() {
    let fake = Fake::new();
    fake.set("control.json", "");
    assert!(matches!(fake.cli().control(), Err(ControlError::Failed(_))));
    fake.set("control.json", "  \n");
    assert!(matches!(fake.cli().control(), Err(ControlError::Failed(_))), "blank is empty");
}

#[test]
fn a_hold_with_no_number_or_no_on_is_a_failed_read_and_only_an_absent_hold_is_an_older_nika() {
    let fake = Fake::new();
    for broken in [r#"{"hold":null}"#, r#"{"stops":[],"hold":null}"#, r#"{"hold":{}}"#, r#"{"hold":{"seq":2}}"#, r#"{"hold":{"on":true}}"#, r#"{"hold":{"seq":"x","on":true}}"#, r#"{"hold":{"seq":1,"on":"yes"}}"#] {
        fake.set("control.json", broken);
        assert!(matches!(fake.cli().control(), Err(ControlError::Failed(_))), "{broken}");
    }
    fake.set("control.json", r#"{"stops":[]}"#);
    assert_eq!(fake.cli().control().unwrap().hold, None);
    fake.set("control.json", r#"{"hold":{"seq":0,"on":false}}"#);
    assert!(fake.cli().control().unwrap().hold.is_some());
}

// ------------------------------------------------------------------------- round 3, item B

#[test]
fn a_run_the_loop_gives_up_is_ended_in_nika_as_failed_with_the_reason_after_the_events_nika_holds() {
    let fake = Fake::new();
    fake.set("show.json", r#"{"event_count":7,"state":"running"}"#);
    let ended = fake.cli().end_run(&RunId::from("run_a"), "another process is still writing its log").unwrap();
    assert_eq!(ended, RunEnd::Ended);
    let appended: serde_json::Value = serde_json::from_str(std::fs::read_to_string(fake.dir.path().join("appended")).unwrap().trim()).unwrap();
    assert_eq!(appended["seq"], 8, "right after what Nanika holds");
    assert_eq!((appended["type"].as_str(), appended["run"].as_str()), (Some("run_finished"), Some("run_a")));
    assert_eq!(appended["outcome"]["outcome"], "failed");
    assert_eq!(appended["outcome"]["why"]["detail"], "another process is still writing its log");
}

#[test]
fn a_run_that_is_not_running_in_nika_any_more_is_left_alone() {
    let fake = Fake::new();
    fake.set("show.json", r#"{"event_count":9,"state":"finished"}"#);
    assert_eq!(fake.cli().end_run(&RunId::from("run_a"), "x").unwrap(), RunEnd::AlreadyOver);
    assert!(!fake.dir.path().join("appended").exists(), "nothing was appended");
}

// -------------------------------------------------------------------------------- round 4, W3

fn phase_event(seq: u64, phase: &str, kind: EventKind) -> Event {
    Event { seq, at_ms: seq, run: RunId::from("run_w3"), phase: Some(phase.into()), attempt: None, kind }
}

#[test]
fn a_progress_line_that_could_not_be_posted_while_nika_was_away_is_posted_when_it_is_back_in_order() {
    use nk_core::{PhaseOutcome, PhaseKind, Reporter};
    let fake = Fake::new();
    let config = NikaConfig::new(fake.dir.path().join("crew"), "chan_1").in_thread("msg_root").without_upload();
    let link = NikaLink::new(config).unwrap();
    let passed = |seq: u64, phase: &str| phase_event(seq, phase, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
    let started = Event { seq: 1, at_ms: 1, run: RunId::from("run_w3"), phase: None, attempt: None, kind: EventKind::RunStarted { title: "t".into(), repo: None, phases: vec!["alpha".into(), "beta".into()], spec: nk_core::MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] }, effort_recorded: false } };
    link.on_event(&started);
    link.on_event(&phase_event(2, "alpha", EventKind::PhaseStarted { kind: PhaseKind::Work }));
    link.flush();
    // Nanika goes away: the line about `alpha` cannot be posted.
    fake.ends(1, "crew: cannot reach the server");
    link.on_event(&passed(3, "alpha"));
    link.flush();
    // Nanika is back: `beta`'s line comes after it, and `alpha`'s is not lost.
    std::fs::remove_file(fake.dir.path().join("exit")).unwrap();
    std::fs::remove_file(fake.dir.path().join("say")).unwrap();
    link.on_event(&phase_event(4, "beta", EventKind::PhaseStarted { kind: PhaseKind::Work }));
    link.on_event(&passed(5, "beta"));
    link.flush();
    drop(link);
    let sent: Vec<String> = fake.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some("send")).filter_map(|c| c.get(2).cloned()).collect();
    // (The fake records a call even when it fails: the first try of alpha's line failed, so it is sent again.)
    let at = |word: &str| sent.iter().rposition(|text| text.contains(word) && text.contains("passed"));
    let tries = sent.iter().filter(|text| text.contains("alpha") && text.contains("passed")).count();
    assert!(tries >= 2, "the line about alpha was tried once and then lost: {sent:?}");
    assert!(at("alpha") < at("beta"), "in order: {sent:?}");
}
