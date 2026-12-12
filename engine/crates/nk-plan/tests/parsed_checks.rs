//! `concerns` on checks the way `nk-spec` really produces them: every check text is run
//! as `bash -o pipefail -c TEXT`, so the script has to be read out of that form.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

/// Concerns for a one-phase mission whose only check is `check` (no repo, so nothing about reviews).
fn concerns_for(check: &str) -> Vec<String> {
    let text = format!(
        "PHASE: build | OBJECTIVE: The whole thing works and every listed example behaves as described | CHECK: {check}\n"
    );
    let spec = nk_spec::parse_mission(&text, Path::new("/m/mission.md")).unwrap();
    // The parser's own output, so this test fails if the form changes under us.
    assert_eq!(spec.phases[0].checks[0].argv[..4], ["bash", "-o", "pipefail", "-c"], "{check}");
    nk_plan::concerns(&spec)
}

fn flagged(check: &str, needle: &str) {
    let found = concerns_for(check);
    assert!(found.iter().any(|c| c.contains(needle)), "{check:?} should raise {needle:?}, got {found:?}");
}

fn clean(check: &str) {
    let found = concerns_for(check);
    assert!(found.is_empty(), "{check:?} should raise nothing, got {found:?}");
}

#[test]
fn checks_that_always_pass_are_flagged_when_they_come_from_the_parser() {
    for check in ["true", ":", "echo done", "exit 0", "cargo test || true", "cargo test; true", "CI=1 true", "echo a | echo b"] {
        flagged(check, "always passes");
    }
}

#[test]
fn checks_that_only_test_a_path_exists_are_flagged_when_they_come_from_the_parser() {
    for check in ["test -f out.txt", "test -d $HOME/x", "[ -d build ]", "ls dist/*.js", "test -e a && test -e b"] {
        flagged(check, "only tests that a file exists");
    }
}

#[test]
fn a_pipe_into_head_is_flagged_when_it_comes_from_the_parser() {
    flagged("cargo test | head -20", "pipes into `head`");
    flagged("cargo test 2>&1 | grep ok | head -3", "pipes into `head`");
}

#[test]
fn real_checks_the_way_people_write_them_raise_nothing() {
    for check in [
        "cargo test -p parser",
        "CI=1 npm test",
        "test -d $HOME/x && npm test",
        "cargo test | tail -5",
        "cargo test | echo done",
        "grep -q 'unterminated string' src/lexer.rs",
        "server --port 80 &",
        "cargo test -p parser && cargo clippy -p parser -- -D warnings",
    ] {
        clean(check);
    }
}
