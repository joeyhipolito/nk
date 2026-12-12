//! Tests for reading a mission leniently: a work phase with no `CHECK` is listed, not refused,
//! and every other rule and message stays exactly as it is.

use super::*;

const AT: &str = "/missions/old.md";

fn lenient(text: &str) -> LenientMission {
    parse_mission_lenient(text, Path::new(AT)).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

fn strict_error(text: &str) -> String {
    parse_mission(text, Path::new(AT)).expect_err("the strict read should refuse this").message
}

fn lenient_error(text: &str) -> String {
    parse_mission_lenient(text, Path::new(AT)).expect_err("the lenient read should refuse this").message
}

fn unchecked(mission: &LenientMission) -> Vec<(&str, usize)> {
    mission.unchecked.iter().map(|u| (u.id.as_str(), u.line)).collect()
}

/// A mission in the old style: the success condition is prose in the objective, no `CHECK`.
const OLD_STYLE: &str = "---\n\
title: Fix the importer\n\
repo: /work/app\n\
domain: dev\n\
---\n\
# Mission: Fix the importer\n\
\n\
Some free text about why.\n\
\n\
PHASE: investigate | OBJECTIVE: Find why the importer drops rows. Success = a note in NOTES.md naming the cause | PERSONA: debugger\n\
PHASE: fix | OBJECTIVE: Make the importer keep every row. Success = cargo test -p app import passes | PERSONA: senior-backend-engineer | DEPENDS: investigate | PRIORITY: high\n\
PHASE: review | OBJECTIVE: Review the fix | PERSONA: staff-code-reviewer | DEPENDS: fix\n";

#[test]
fn an_old_style_mission_is_refused_strictly_and_read_leniently_with_its_unchecked_phases_listed() {
    assert!(strict_error(OLD_STYLE).contains("work phase `investigate` has no CHECK"));
    let mission = lenient(OLD_STYLE);
    assert_eq!(unchecked(&mission), [("investigate", 10), ("fix", 11)], "the review is not work, so it is not listed");
    assert_eq!(mission.spec.title, "Fix the importer");
    assert_eq!(mission.spec.phases.len(), 3);
    assert!(mission.spec.phases.iter().all(|p| p.checks.is_empty()));
    assert!(!mission.spec.allow_unchecked, "the front matter did not say so, and the read does not add it");
}

#[test]
fn the_lenient_spec_is_the_strict_spec_of_the_same_mission_with_checks_allowed() {
    let mission = lenient(OLD_STYLE);
    let allowed = OLD_STYLE.replacen("domain: dev\n", "domain: dev\nallow_unchecked: true\n", 1);
    let mut strict = parse_mission(&allowed, Path::new(AT)).unwrap();
    assert!(strict.allow_unchecked);
    strict.allow_unchecked = false;
    assert_eq!(mission.spec, strict);
}

#[test]
fn a_mission_that_has_every_check_reads_the_same_either_way_with_nothing_listed() {
    let text = "PHASE: a | OBJECTIVE: x | CHECK: cargo test\n\
                PHASE: b | OBJECTIVE: y | CHECK: lint=cargo clippy | DEPENDS: a\n\
                PHASE: r | OBJECTIVE: look | PERSONA: code-reviewer | DEPENDS: b\n";
    let mission = lenient(text);
    assert_eq!(mission.spec, parse_mission(text, Path::new(AT)).unwrap());
    assert!(mission.unchecked.is_empty());
}

#[test]
fn only_the_phases_without_a_check_are_listed_in_file_order_not_dependency_order() {
    let text = "PHASE: c | OBJECTIVE: last | DEPENDS: a\n\
                PHASE: b | OBJECTIVE: has one | CHECK: true\n\
                \n\
                PHASE: a | OBJECTIVE: first\n";
    let mission = lenient(text);
    assert_eq!(mission.spec.phases.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["b", "a", "c"]);
    assert_eq!(unchecked(&mission), [("c", 1), ("a", 4)]);
}

#[test]
fn a_mission_that_allows_unchecked_work_still_lists_the_phases_that_have_none() {
    let text = "---\nallow_unchecked: true\n---\nPHASE: a | OBJECTIVE: x\nPHASE: b | OBJECTIVE: y | CHECK: true\n";
    let mission = lenient(text);
    assert!(mission.spec.allow_unchecked, "kept as written");
    assert_eq!(unchecked(&mission), [("a", 4)]);
    assert_eq!(mission.spec, parse_mission(text, Path::new(AT)).unwrap());
}

#[test]
fn an_explicit_review_with_no_check_is_not_listed_but_a_work_phase_with_a_reviewer_persona_is() {
    let text = "PHASE: a | OBJECTIVE: x | CHECK: true\n\
                PHASE: r | OBJECTIVE: look | KIND: review | DEPENDS: a\n\
                PHASE: w | OBJECTIVE: write the audit | PERSONA: code-reviewer | KIND: work | DEPENDS: a\n";
    assert_eq!(unchecked(&lenient(text)), [("w", 3)]);
}

#[test]
fn phase_lines_inside_a_code_fence_are_not_listed() {
    let text = "Example:\n```\nPHASE: example | OBJECTIVE: not real\n```\nPHASE: real | OBJECTIVE: x\n";
    assert_eq!(unchecked(&lenient(text)), [("real", 5)]);
}

#[test]
fn the_strict_message_for_a_missing_check_is_unchanged() {
    assert_eq!(
        strict_error("PHASE: a | OBJECTIVE: x\n"),
        "/missions/old.md: line 1: work phase `a` has no CHECK; add one, or set `allow_unchecked: true` in the front matter"
    );
}

#[test]
fn every_other_rule_gives_the_same_message_strictly_and_leniently() {
    let cases = [
        "PHASE: a | OBJECTIVE: x | CHECK: true\n\nPHASE: A | OBJECTIVE: y | CHECK: true\n",
        "PHASE: a | OBJECTIVE: x | CHECK: true\nPHASE: b | OBJECTIVE: x | CHECK: true | DEPENDS: a, ghost\n",
        "PHASE: a | OBJECTIVE: x | CHECK: true | DEPENDS: a\n",
        "PHASE: start | OBJECTIVE: x | CHECK: true\nPHASE: a | OBJECTIVE: x | CHECK: true | DEPENDS: c\n\
         PHASE: b | OBJECTIVE: x | CHECK: true | DEPENDS: a\nPHASE: c | OBJECTIVE: x | CHECK: true | DEPENDS: b,start\n",
        "# Just notes\nNothing to run.\n",
        "PHASE: a | OBJECTIVE: x | KIND: review\n",
        "# t\nPHASE: a | OBJECTIVE: x | CHECK: true | TIER: huge\n",
        "# t\nPHASE: a | OBJECTIVE: x | CHECK: true | RUNTIME: gemini\n",
        "# t\nPHASE: a | OBJECTIVE: x | CHECK: true | ATTEMPTS: 0\n",
        "# t\nPHASE: a | OBJECTIVE: x | CHECK: true | TIMEOUT: soon\n",
        "# t\nPHASE: a | OBJECTIVE: x | CHECK: \n",
        "PHASE: a | OBJECTIVE: x | OBJECTIVE: y | CHECK: true\n",
        "PHASE: a | CHECK: true\n",
        "PHASE: a | OBJECTIVE: x | CHECK: true | FLAVOUR: spicy\n",
        "PHASE: bad/name | OBJECTIVE: x | CHECK: true\n",
        "PHASE: a | OBJECTIVE: x | CHECK: true | CHECK: check-1=true\n",
        "---\ntitle: x\nPHASE: a | OBJECTIVE: x | CHECK: true\n",
        "---\nrepo: /a\ntarget: repo:/b\n---\nPHASE: a | OBJECTIVE: x | CHECK: true\n",
        "---\nallow_unchecked: maybe\n---\nPHASE: a | OBJECTIVE: x | CHECK: true\n",
    ];
    for text in cases {
        assert_eq!(lenient_error(text), strict_error(text), "{text}");
    }
}

#[test]
fn the_same_faults_are_refused_when_the_mission_also_has_phases_without_checks() {
    let cases = [
        ("PHASE: a | OBJECTIVE: x\nPHASE: a | OBJECTIVE: y\n", "duplicate phase id `a`"),
        ("PHASE: a | OBJECTIVE: x\nPHASE: b | OBJECTIVE: y | DEPENDS: ghost\n", "`ghost`"),
        ("PHASE: a | OBJECTIVE: x | DEPENDS: b\nPHASE: b | OBJECTIVE: y | DEPENDS: a\n", "dependency cycle"),
        ("PHASE: a | OBJECTIVE: x\nPHASE: r | OBJECTIVE: y | KIND: review\n", "no DEPENDS"),
        ("# only prose\n", "no `PHASE:` lines"),
    ];
    for (text, expected) in cases {
        let message = lenient_error(text);
        assert!(message.starts_with("/missions/old.md: "), "{message}");
        assert!(message.contains(expected), "{text}: {message}");
    }
}

#[test]
fn a_fault_after_a_phase_with_no_check_is_reported_where_the_strict_read_stopped_at_the_missing_check() {
    let text = "PHASE: a | OBJECTIVE: x\nPHASE: b | OBJECTIVE: y | CHECK: true | TIER: huge\n";
    assert!(strict_error(text).contains("line 1") && strict_error(text).contains("no CHECK"));
    let message = lenient_error(text);
    assert!(message.contains("line 2") && message.contains("TIER"), "{message}");
}

#[test]
fn line_numbers_count_from_the_top_of_the_file_through_front_matter_and_prose() {
    let text = "\u{feff}---\ntitle: t\n---\nintro\n\n\nPHASE: only | OBJECTIVE: x\n";
    assert_eq!(unchecked(&lenient(text)), [("only", 7)]);
}

#[test]
fn load_mission_lenient_reads_a_file_and_resolves_the_repo_against_its_folder() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.md");
    std::fs::write(&path, "---\nrepo: work\n---\nPHASE: a | OBJECTIVE: x\n").unwrap();
    let mission = load_mission_lenient(&path).unwrap();
    assert_eq!(mission.spec.repo, Some(dir.path().join("work")));
    assert_eq!(mission.spec.title, "old");
    assert_eq!(unchecked(&mission), [("a", 4)]);
}

#[test]
fn load_mission_lenient_reports_a_missing_file_as_io_and_a_bad_one_as_invalid() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(load_mission_lenient(&dir.path().join("nope.md")).unwrap_err().kind, nk_core::FaultKind::Io);
    let path = dir.path().join("bad.md");
    std::fs::write(&path, "no phases here\n").unwrap();
    assert_eq!(load_mission_lenient(&path).unwrap_err().kind, nk_core::FaultKind::Invalid);
}

#[test]
fn a_mission_read_leniently_can_be_rendered_and_read_back_the_same() {
    let mission = lenient(OLD_STYLE);
    let text = render_mission(&mission.spec);
    // Rendering writes no check for a phase that has none, so only a lenient read accepts it.
    assert_eq!(lenient_error_free(&text).spec.phases, mission.spec.phases);
}

fn lenient_error_free(text: &str) -> LenientMission {
    parse_mission_lenient(text, Path::new("/elsewhere/other.md")).unwrap_or_else(|e| panic!("{e}\n{text}"))
}
