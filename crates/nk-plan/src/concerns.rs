//! Things a person should look at before approving a planned mission.

use crate::reading::check_reading_concerns;
use crate::self_proof::self_satisfied_phases;
use nk_core::{CheckSpec, MissionSpec, PhaseId, PhaseKind, PhaseSpec};
use std::collections::HashSet;

/// More phases than this is flagged: a plan that long is usually padded or too vague.
const MAX_PHASES: usize = 6;
/// An objective with fewer words than this probably says too little to be checked.
const MIN_OBJECTIVE_WORDS: usize = 8;
/// Longest command shown inside a concern message.
const SHOWN_COMMAND: usize = 80;

/// Flags what a person should look at before approving `spec`. Pure; an empty list means
/// nothing stood out, not that the plan is good.
pub fn concerns(spec: &MissionSpec) -> Vec<String> {
    let mut out = Vec::new();
    if spec.phases.len() > MAX_PHASES {
        out.push(format!("the mission has {} phases; more than {MAX_PHASES} is usually too much for one request", spec.phases.len()));
    }
    if spec.allow_unchecked {
        out.push("the mission says allow_unchecked, so work phases may pass without any check".to_string());
    }
    for phase in &spec.phases {
        let words = phase.objective.split_whitespace().count();
        if words < MIN_OBJECTIVE_WORDS {
            out.push(format!("phase `{}`: the objective is only {words} words; say what must be true when it is done", phase.id));
        }
        match phase.kind {
            PhaseKind::Work => {
                if phase.checks.is_empty() {
                    out.push(format!("phase `{}`: a work phase with no check", phase.id));
                }
                out.extend(phase.checks.iter().filter_map(|check| check_concern(&phase.id, check)));
                out.extend(phase.checks.iter().flat_map(|check| check_reading_concerns(&phase.id, check)));
            }
            PhaseKind::Review => {
                if !reviews_some_work(spec, phase) {
                    out.push(format!("phase `{}`: a review with no work phase before it to review", phase.id));
                }
            }
        }
    }
    for id in self_satisfied_phases(&spec.phases) {
        out.push(format!("Every check of phase {id} is satisfied by code {id} writes; nothing proves the reported problem is gone."));
    }
    let unreviewed = unreviewed_work(spec);
    if !unreviewed.is_empty() {
        out.push(format!("changes to the repo with no review phase after them: {}", unreviewed.join(", ")));
    }
    out
}

/// Names the work phases in a repo mission that no review phase depends on, directly or not.
fn unreviewed_work(spec: &MissionSpec) -> Vec<String> {
    if spec.repo.is_none() {
        return Vec::new();
    }
    let mut reviewed: HashSet<&PhaseId> = HashSet::new();
    for review in spec.phases.iter().filter(|p| p.kind == PhaseKind::Review) {
        reviewed.extend(ancestors(spec, review));
    }
    spec.phases
        .iter()
        .filter(|p| p.kind == PhaseKind::Work && !reviewed.contains(&p.id))
        .map(|p| format!("`{}`", p.id))
        .collect()
}

/// True when some phase before `review` (through any chain of dependencies) is a work phase.
fn reviews_some_work(spec: &MissionSpec, review: &PhaseSpec) -> bool {
    let before = ancestors(spec, review);
    spec.phases.iter().any(|p| p.kind == PhaseKind::Work && before.contains(&p.id))
}

/// Every phase `phase` depends on, directly or through others.
fn ancestors<'a>(spec: &'a MissionSpec, phase: &'a PhaseSpec) -> HashSet<&'a PhaseId> {
    let mut seen: HashSet<&PhaseId> = HashSet::new();
    let mut stack: Vec<&PhaseId> = phase.depends.iter().collect();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        if let Some(found) = spec.phases.iter().find(|p| &p.id == id) {
            stack.extend(found.depends.iter());
        }
    }
    seen
}

/// A concern about one check, if it cannot tell success from failure (or can fail for the
/// wrong reason). The first that applies is reported.
fn check_concern(phase: &PhaseId, check: &CheckSpec) -> Option<String> {
    let (segments, pipefail) = segments_of(&check.argv);
    let shown = shown_command(&check.argv);
    if always_succeeds(&segments, pipefail) {
        return Some(format!(
            "phase `{phase}`: check `{}` always passes (`{shown}`), so it cannot show the work was done",
            check.name
        ));
    }
    let all_weak = segments.iter().all(|(_, words)| is_trivial(words) || is_existence_test(words));
    if all_weak && segments.iter().any(|(_, words)| is_existence_test(words)) {
        return Some(format!(
            "phase `{phase}`: check `{}` only tests that a file exists (`{shown}`), not what is in it or what it does",
            check.name
        ));
    }
    if ends_in_head(&segments) {
        return Some(format!(
            "phase `{phase}`: check `{}` pipes into `head` (`{shown}`); `head` can close the pipe early, the command before it \
             can die of a broken pipe, and under pipefail that fails the check. Write the output to a file, or use `sed -n` or `tail`",
            check.name
        ));
    }
    None
}

/// The command as a person would read it, cut to a sensible length.
fn shown_command(argv: &[String]) -> String {
    let text = match shell_script(argv) {
        Some((script, _)) => script.to_string(),
        None => argv.join(" "),
    };
    if text.chars().count() <= SHOWN_COMMAND {
        text
    } else {
        let cut: String = text.chars().take(SHOWN_COMMAND).collect();
        format!("{cut}…")
    }
}

/// The script text when `argv` runs one through a shell, and whether that shell fails a pipe
/// when any command in it fails (`pipefail`). Both `["bash", "-o", "pipefail", "-c", script]`
/// (what `nk-spec` writes now) and `["sh", "-c", script]` (older argvs, also bash, zsh, dash)
/// are understood.
pub(crate) fn shell_script(argv: &[String]) -> Option<(&str, bool)> {
    let program = basename(argv.first()?);
    if !matches!(program, "sh" | "bash" | "zsh" | "dash") {
        return None;
    }
    let rest: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    match rest.as_slice() {
        ["-o", "pipefail", "-c", script] if matches!(program, "bash" | "zsh") => Some((*script, true)),
        ["-c", script] => Some((*script, false)),
        _ => None,
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

// ------------------------------------------------------ a very small shell reader

/// How a command is joined to the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Join {
    /// First command, `;` or a newline: the earlier status no longer matters.
    Then,
    And,
    Or,
    Pipe,
}

/// Splits a check's command into simple commands (as words) with how each is joined to the
/// one before, and says whether pipes fail when any part fails. Quotes and backslashes are
/// understood; nothing else about the shell is.
pub(crate) fn segments_of(argv: &[String]) -> (Vec<(Join, Vec<String>)>, bool) {
    match shell_script(argv) {
        Some((script, pipefail)) => (split_script(script), pipefail),
        None => (vec![(Join::Then, argv.to_vec())], false),
    }
}

fn split_script(script: &str) -> Vec<(Join, Vec<String>)> {
    let mut out: Vec<(Join, Vec<String>)> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut pending = Join::Then;
    let mut chars = script.chars().peekable();

    // Finishes the current simple command, then joins the next one with `next`.
    let finish = |words: &mut Vec<String>, pending: &mut Join, next: Join, out: &mut Vec<(Join, Vec<String>)>| {
        if words.is_empty() {
            // An operator waiting for its right-hand side (`a &&` newline `b`) is not cancelled by a newline.
            if next != Join::Then || *pending == Join::Then {
                *pending = next;
            }
        } else {
            out.push((*pending, std::mem::take(words)));
            *pending = next;
        }
    };

    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    word.push(inner);
                }
            }
            '"' => {
                in_word = true;
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => break,
                        '\\' => {
                            if let Some(next) = chars.next() {
                                word.push(next);
                            }
                        }
                        other => word.push(other),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            ' ' | '\t' => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            ';' | '\n' | '&' | '|' => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
                let next = match c {
                    '&' if chars.peek() == Some(&'&') => {
                        chars.next();
                        Join::And
                    }
                    '|' if chars.peek() == Some(&'|') => {
                        chars.next();
                        Join::Or
                    }
                    '|' => Join::Pipe,
                    '&' => Join::Then,
                    _ => Join::Then,
                };
                finish(&mut words, &mut pending, next, &mut out);
            }
            other => {
                in_word = true;
                word.push(other);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    finish(&mut words, &mut pending, Join::Then, &mut out);
    out
}

/// True when the whole command's exit status is certainly 0 whatever the repo holds.
/// `a || true` and `a; true` always succeed; `a && true` and `true && a` do not.
///
/// A pipeline's status is its last command's, unless `pipefail` is on: then every command in
/// it must succeed, so `cargo test | echo done` can still fail.
fn always_succeeds(segments: &[(Join, Vec<String>)], pipefail: bool) -> bool {
    let mut so_far = false; // the and/or list before the current pipeline always succeeds
    let mut join = Join::Then;
    let mut pipeline = false; // the current pipeline always succeeds
    let mut started = false;
    for (how, words) in segments {
        if *how == Join::Pipe && started {
            pipeline = if pipefail { pipeline && is_trivial(words) } else { is_trivial(words) };
            continue;
        }
        if started {
            so_far = fold(so_far, join, pipeline);
        }
        join = *how;
        pipeline = is_trivial(words);
        started = true;
    }
    started && fold(so_far, join, pipeline)
}

fn fold(so_far: bool, join: Join, pipeline: bool) -> bool {
    match join {
        Join::And => so_far && pipeline,
        Join::Or => so_far || pipeline,
        Join::Then | Join::Pipe => pipeline,
    }
}

/// True when some pipeline's last command is `head` (`cargo test | head -20`).
fn ends_in_head(segments: &[(Join, Vec<String>)]) -> bool {
    segments.iter().enumerate().any(|(i, (join, words))| {
        *join == Join::Pipe && is_head(words) && segments.get(i + 1).is_none_or(|(next, _)| *next != Join::Pipe)
    })
}

fn is_head(words: &[String]) -> bool {
    without_assignments(words).first().is_some_and(|first| basename(first) == "head")
}

/// The command's words without leading `NAME=value` assignments.
fn without_assignments(words: &[String]) -> &[String] {
    let skip = words.iter().take_while(|w| is_assignment(w)).count();
    &words[skip..]
}

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// A command that exits 0 no matter what: `true`, `:`, `echo …`, `printf …`, `exit 0`.
fn is_trivial(words: &[String]) -> bool {
    let words = without_assignments(words);
    let Some(first) = words.first() else {
        return true;
    };
    match basename(first) {
        "true" | ":" | "echo" | "printf" => true,
        "exit" => words.get(1).map(String::as_str) == Some("0"),
        _ => false,
    }
}

/// A command that only asks whether a path exists: `test -f x`, `[ -d x ]`, `ls x`, `stat x`.
fn is_existence_test(words: &[String]) -> bool {
    let words = without_assignments(words);
    let Some(first) = words.first() else {
        return false;
    };
    match basename(first) {
        "test" | "[" | "[[" => {
            matches!(words.get(1).map(String::as_str), Some("-e" | "-f" | "-d" | "-s" | "-r" | "-w" | "-x" | "-L" | "-h"))
        }
        "ls" | "stat" => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::PhaseKind;
    use std::path::PathBuf;

    fn check(name: &str, argv: &[&str]) -> CheckSpec {
        CheckSpec { name: name.to_string(), argv: argv.iter().map(|s| s.to_string()).collect(), timeout_secs: 600 }
    }

    /// A shell check the way `nk-spec` writes it now.
    fn sh(script: &str) -> CheckSpec {
        check("c", &["bash", "-o", "pipefail", "-c", script])
    }

    /// The same script as an older `sh -c` argv.
    fn old_sh(script: &str) -> CheckSpec {
        check("c", &["sh", "-c", script])
    }

    /// The script in both forms, for behaviour that must not depend on the form.
    fn both_forms(script: &str) -> [CheckSpec; 2] {
        [sh(script), old_sh(script)]
    }

    fn phase(id: &str, kind: PhaseKind, depends: &[&str], checks: Vec<CheckSpec>) -> PhaseSpec {
        PhaseSpec {
            id: id.into(),
            kind,
            objective: "The whole thing works and every listed example behaves as described".to_string(),
            persona: None,
            skills: vec![],
            depends: depends.iter().map(|d| (*d).into()).collect(),
            runtime: None,
            tier: None,
            checks,
            max_attempts: None,
            timeout_secs: None,
        }
    }

    fn mission(repo: bool, phases: Vec<PhaseSpec>) -> MissionSpec {
        MissionSpec {
            title: "t".into(),
            repo: repo.then(|| PathBuf::from("/repo")),
            base: None,
            allow_unchecked: false,
            phases,
        }
    }

    fn real() -> Vec<CheckSpec> {
        vec![check("tests", &["cargo", "test"])]
    }

    fn good() -> MissionSpec {
        mission(
            true,
            vec![phase("build", PhaseKind::Work, &[], real()), phase("review", PhaseKind::Review, &["build"], vec![])],
        )
    }

    /// `good()` with its one work check replaced.
    fn with_check(check: CheckSpec) -> MissionSpec {
        let mut spec = good();
        spec.phases[0].checks = vec![check];
        spec
    }

    fn has(found: &[String], needle: &str) -> bool {
        found.iter().any(|c| c.contains(needle))
    }

    #[test]
    fn a_sound_mission_raises_nothing() {
        assert_eq!(concerns(&good()), Vec::<String>::new());
    }

    #[test]
    fn checks_that_always_pass_are_flagged_in_both_shell_forms() {
        for script in [
            "true",
            ":",
            "echo done",
            "exit 0",
            "cargo test || true",
            "cargo test; true",
            "cargo test || echo failed",
            "echo a && echo b",
            "FOO=1 true",
            "echo a | echo b",
        ] {
            for check in both_forms(script) {
                let found = concerns(&with_check(check.clone()));
                assert!(has(&found, "always passes"), "{:?} -> {found:?}", check.argv);
            }
        }
    }

    #[test]
    fn plain_argv_checks_that_always_pass_are_flagged() {
        for argv in [vec!["true"], vec![":"], vec!["echo", "ok"], vec!["exit", "0"], vec!["/usr/bin/true"]] {
            let found = concerns(&with_check(check("only", &argv)));
            assert!(has(&found, "always passes"), "{argv:?} -> {found:?}");
        }
    }

    #[test]
    fn a_pipe_into_a_trivial_command_always_passes_without_pipefail_but_not_with_it() {
        // Old `sh -c`: the pipe's status is the last command's, so `| echo done` hides a failure.
        let old = concerns(&with_check(old_sh("cargo test | echo done")));
        assert!(has(&old, "always passes"), "{old:?}");
        // With pipefail the failing `cargo test` fails the check, so it is a real check.
        let new = concerns(&with_check(sh("cargo test | echo done")));
        assert!(!has(&new, "always passes"), "{new:?}");
    }

    #[test]
    fn checks_that_can_fail_are_not_flagged_as_always_passing() {
        for script in [
            "cargo test",
            "echo start && cargo test",
            "cargo test && true",
            "true && cargo test",
            "cargo test | tail -5",
            "cargo test\ncargo clippy",
            "grep -q \"a;b\" file",
            "echo 'a && b' | grep -q c",
            "exit 1",
            "! true",
        ] {
            for check in both_forms(script) {
                assert!(!has(&concerns(&with_check(check.clone())), "always passes"), "{:?}", check.argv);
            }
        }
    }

    #[test]
    fn checks_that_only_test_a_file_exists_are_flagged() {
        for argv in [
            vec!["test", "-f", "out.txt"],
            vec!["sh", "-c", "[ -d build ]"],
            vec!["bash", "-o", "pipefail", "-c", "[ -d build ]"],
            vec!["bash", "-o", "pipefail", "-c", "test -e a && test -e b"],
            vec!["sh", "-c", "ls docs/guide.md"],
            vec!["bash", "-o", "pipefail", "-c", "[ -f a ] && echo present"],
        ] {
            let found = concerns(&with_check(check("only", &argv)));
            assert!(has(&found, "only tests that a file exists"), "{argv:?} -> {found:?}");
            assert!(!has(&found, "always passes"), "{argv:?}");
        }
    }

    #[test]
    fn an_existence_test_beside_a_real_command_is_fine() {
        for check in both_forms("test -f Cargo.toml && cargo test") {
            assert_eq!(concerns(&with_check(check)), Vec::<String>::new());
        }
    }

    #[test]
    fn a_check_that_pipes_into_head_is_flagged_in_both_forms() {
        for script in ["cargo test | head -20", "cargo test 2>&1 | grep ok | head -3", "cargo test | head -5 && echo ok"] {
            for check in both_forms(script) {
                let found = concerns(&with_check(check.clone()));
                assert!(has(&found, "pipes into `head`") && has(&found, "broken pipe"), "{:?} -> {found:?}", check.argv);
            }
        }
    }

    #[test]
    fn head_that_is_not_the_end_of_a_pipeline_is_not_flagged() {
        for script in ["head -5 notes.md | grep -q x", "cargo test | head -5 | tail -1", "cargo test && head -1 out.txt", "cargo test | tail -5"] {
            for check in both_forms(script) {
                let found = concerns(&with_check(check.clone()));
                assert!(!has(&found, "head"), "{:?} -> {found:?}", check.argv);
            }
        }
    }

    #[test]
    fn both_shell_forms_are_read_the_same_way() {
        let (new, new_pipefail) = segments_of(&sh("a | b && c").argv);
        let (old, old_pipefail) = segments_of(&old_sh("a | b && c").argv);
        assert_eq!(new, old);
        assert!(new_pipefail && !old_pipefail);
        // A plain argv is one command, and a bash without pipefail is not the pipefail form.
        assert!(!segments_of(&check("x", &["cargo", "test"]).argv).1);
        assert_eq!(shell_script(&check("x", &["bash", "-c", "a | b"]).argv), Some(("a | b", false)));
        assert_eq!(shell_script(&check("x", &["bash", "-o", "pipefail", "-c", "a | b"]).argv), Some(("a | b", true)));
        assert_eq!(shell_script(&check("x", &["python3", "-c", "print(1)"]).argv), None);
    }

    #[test]
    fn a_short_objective_is_flagged() {
        let mut spec = good();
        spec.phases[0].objective = "Add the parser".to_string();
        let found = concerns(&spec);
        assert!(has(&found, "phase `build`: the objective is only 3 words"), "{found:?}");
    }

    #[test]
    fn more_than_six_phases_is_flagged() {
        let mut phases: Vec<PhaseSpec> = (0..7).map(|i| phase(&format!("p{i}"), PhaseKind::Work, &[], real())).collect();
        phases.push(phase("review", PhaseKind::Review, &["p0", "p1", "p2", "p3", "p4", "p5", "p6"], vec![]));
        let found = concerns(&mission(true, phases));
        assert!(has(&found, "8 phases"), "{found:?}");
        let six: Vec<PhaseSpec> = (0..6).map(|i| phase(&format!("p{i}"), PhaseKind::Work, &[], real())).collect();
        assert!(!has(&concerns(&mission(false, six)), "phases;"));
    }

    #[test]
    fn a_code_change_with_no_review_is_flagged() {
        let spec = mission(true, vec![phase("build", PhaseKind::Work, &[], real())]);
        let found = concerns(&spec);
        assert!(has(&found, "no review phase after them: `build`"), "{found:?}");
    }

    #[test]
    fn a_review_further_down_the_chain_covers_the_earlier_work() {
        let spec = mission(
            true,
            vec![
                phase("plan", PhaseKind::Work, &[], real()),
                phase("build", PhaseKind::Work, &["plan"], real()),
                phase("review", PhaseKind::Review, &["build"], vec![]),
            ],
        );
        assert_eq!(concerns(&spec), Vec::<String>::new());
    }

    #[test]
    fn a_mission_with_no_repo_needs_no_review() {
        let spec = mission(false, vec![phase("notes", PhaseKind::Work, &[], real())]);
        assert_eq!(concerns(&spec), Vec::<String>::new());
    }

    #[test]
    fn a_review_with_nothing_to_review_is_flagged() {
        let none = mission(false, vec![phase("review", PhaseKind::Review, &[], vec![])]);
        assert!(has(&concerns(&none), "no work phase before it to review"));
        let only_reviews = mission(
            false,
            vec![
                phase("r1", PhaseKind::Review, &[], vec![]),
                phase("r2", PhaseKind::Review, &["r1"], vec![]),
            ],
        );
        let found = concerns(&only_reviews);
        assert!(has(&found, "`r1`: a review with no work phase") && has(&found, "`r2`: a review with no work phase"), "{found:?}");
    }

    #[test]
    fn a_work_phase_with_no_check_and_the_unchecked_switch_are_flagged() {
        let mut spec = good();
        spec.phases[0].checks.clear();
        spec.allow_unchecked = true;
        let found = concerns(&spec);
        assert!(has(&found, "`build`: a work phase with no check"), "{found:?}");
        assert!(has(&found, "allow_unchecked"), "{found:?}");
    }

    #[test]
    fn long_commands_are_cut_in_the_message() {
        let script = format!("echo {}", "x".repeat(200));
        let found = concerns(&with_check(sh(&script)));
        assert!(found[0].contains('…') && found[0].len() < 250, "{found:?}");
    }

    #[test]
    fn the_reader_splits_on_operators_but_not_inside_quotes() {
        let parts = split_script("a 'b && c' && d \"e;f\" || g | h; i");
        let joins: Vec<Join> = parts.iter().map(|(j, _)| *j).collect();
        assert_eq!(joins, vec![Join::Then, Join::And, Join::Or, Join::Pipe, Join::Then]);
        assert_eq!(parts[0].1, vec!["a", "b && c"]);
        assert_eq!(parts[1].1, vec!["d", "e;f"]);
    }
}
