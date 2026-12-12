//! The first real task's plan, parsed the way a mission file is read, is flagged: every check of
//! its work phase is satisfied by code the phase itself writes. Adding a check that reproduces the
//! reported problem with something that exists before the work clears the flag.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

const SELF_PROOF: &str = "Every check of phase fix-from-files-silence is satisfied by code fix-from-files-silence writes; nothing proves the reported problem is gone.";

const OBJECTIVE: &str = "With --from-files (recorded input) the player never raises the silent input fault or restarts for silence-while-playing, because the check is gated by a new PlayerConfig field that main.rs turns off for InputMode::Files and leaves on for live capture; a new test named with the words from_files_silence feeds a from-files style session (restart off, send_start off, that field off) an input side that stays silent while output is reported playing for several times the silence limit and asserts the session ends with no Fault events and no Restarting events; all existing player tests still pass.";

fn plan(extra_checks: &[&str]) -> Vec<String> {
    let mut text = format!(
        "---\ntitle: player from-files mode never raises the silent-input fault\nrepo: /work/player\n---\n\
         PHASE: fix-from-files-silence | OBJECTIVE: {OBJECTIVE} | PERSONA: senior-backend-engineer | \
         CHECK: new-test=cargo test -p player from_files_silence > /tmp/ffs.log 2>&1 && grep -Eq \"[1-9][0-9]* passed\" /tmp/ffs.log | \
         CHECK: all-player=cargo test -p player"
    );
    for (i, check) in extra_checks.iter().enumerate() {
        text.push_str(&format!(" | CHECK: extra-{i}={check}"));
    }
    text.push_str("\nPHASE: review-fix | OBJECTIVE: A second reader confirms the silent-input check is still active for live capture by default | PERSONA: staff-code-reviewer | DEPENDS: fix-from-files-silence\n");
    let spec = nk_spec::parse_mission(&text, Path::new("/m/mission.md")).unwrap();
    nk_plan::concerns(&spec)
}

#[test]
fn the_plan_that_failed_the_first_real_task_is_flagged_with_the_exact_sentence() {
    let found = plan(&[]);
    assert!(found.iter().any(|c| c == SELF_PROOF), "{found:?}");
}

#[test]
fn a_check_that_runs_the_real_program_on_a_recording_clears_the_flag() {
    let found = plan(&["cargo run -q -p player -- --from-files tests/fixtures/silent.jsonl 2>&1 | grep -vq Fault"]);
    assert!(!found.iter().any(|c| c.contains("satisfied by code")), "{found:?}");
}
