//! Phases whose checks only test code the phase itself is to write.
//!
//! The first real task (a listener that reported a false fault) was planned with one proof: a
//! test the phase was to write, and a whole-suite guard. The worker wrote a test that passed, the
//! reported symptom stayed, and every check was green or beside the point. Nothing in the plan
//! could have shown the problem was gone. [`self_satisfied_phases`] finds that shape from the
//! mission alone: the objective says a new test (or script, or file) is to be written and names
//! it, a check runs that name, and every other check is a broad suite run that says nothing about
//! the reported problem.

use crate::concerns::segments_of;
use nk_core::{CheckSpec, PhaseKind, PhaseSpec};

/// Words that say something is to be made.
const MAKERS: [&str; 7] = ["new", "add", "adds", "added", "write", "writes", "create"];
/// What is made, when it is the kind of thing that can stand in as proof.
const MADE: [&str; 7] = ["test", "tests", "script", "file", "fixture", "spec", "case"];
/// File endings that make a bare word a path to something.
const EXTENSIONS: [&str; 8] = [".sh", ".rs", ".py", ".ts", ".js", ".go", ".rb", ".mjs"];

/// What one check of a phase is made of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// It runs something the phase is to create.
    Own,
    /// A whole-suite command (a package's tests, `npm test`): it can guard, not prove.
    Suite,
    /// Anything else: it may well prove the problem.
    Other,
}

/// The ids of the work phases whose every check is satisfied by what the phase writes, or is a
/// broad suite run. At least one check must run something the phase creates.
pub(crate) fn self_satisfied_phases(phases: &[PhaseSpec]) -> Vec<String> {
    phases.iter().filter(|p| is_self_satisfied(p)).map(|p| p.id.to_string()).collect()
}

fn is_self_satisfied(phase: &PhaseSpec) -> bool {
    if phase.kind != PhaseKind::Work || phase.checks.is_empty() {
        return false;
    }
    let made = created_names(&phase.objective);
    if made.is_empty() {
        return false;
    }
    let kinds: Vec<Kind> = phase.checks.iter().map(|c| classify(c, &made)).collect();
    kinds.contains(&Kind::Own) && kinds.iter().all(|k| matches!(k, Kind::Own | Kind::Suite))
}

fn classify(check: &CheckSpec, made: &[String]) -> Kind {
    let text = command_text(check);
    if made.iter().any(|name| mentions(&text, name)) {
        return Kind::Own;
    }
    let (segments, _) = segments_of(&check.argv);
    if segments.iter().any(|(_, words)| is_suite_command(words)) { Kind::Suite } else { Kind::Other }
}

/// The text a check runs: its script when it goes through a shell, else its argv joined.
fn command_text(check: &CheckSpec) -> String {
    match check.argv.as_slice() {
        [program, .., flag, script]
            if flag == "-c" && matches!(program.rsplit('/').next(), Some("sh" | "bash" | "zsh" | "dash")) =>
        {
            script.clone()
        }
        argv => argv.join(" "),
    }
}

/// True when `name` occurs in `text` as a whole identifier or path: not as part of a longer one.
fn mentions(text: &str, name: &str) -> bool {
    let is_part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(at) = text[from..].find(name) {
        let start = from + at;
        let end = start + name.len();
        let before_ok = text[..start].chars().next_back().is_none_or(|c| !is_part(c));
        let after_ok = text[end..].chars().next().is_none_or(|c| !is_part(c));
        if before_ok && after_ok {
            return true;
        }
        from = start + name.len().max(1);
    }
    false
}

/// The names an objective says are to be created: identifiers and paths that sit in a clause
/// where a new test, script, file or the like is made. In order, each once.
pub(crate) fn created_names(objective: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for clause in objective.split([';', '\n']).flat_map(|c| c.split(". ")) {
        let words: Vec<String> = clause.split_whitespace().map(clean).collect();
        let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let makes = lower.iter().any(|w| MAKERS.contains(&w.as_str())) && lower.iter().any(|w| MADE.contains(&w.as_str()));
        if !makes {
            continue;
        }
        for word in words {
            if looks_like_a_name(&word) && !out.contains(&word) {
                out.push(word);
            }
        }
    }
    out
}

/// A word without the punctuation around it. Underscores, dots and slashes stay.
fn clean(word: &str) -> String {
    word.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '/' || c == '.' || c == '-'))
        .trim_end_matches('.')
        .to_string()
}

/// `from_files_silence`, `scripts/verify.sh`, `check.py`: something a check could run by name.
fn looks_like_a_name(word: &str) -> bool {
    if word.len() < 4 {
        return false;
    }
    let snake = word.contains('_')
        && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !word.starts_with('_');
    let path = EXTENSIONS.iter().any(|e| word.ends_with(e)) && !word.starts_with('.');
    snake || path
}

/// True when the command is a run of a whole test suite: a package's or a project's tests with
/// no filter that picks out one.
fn is_suite_command(words: &[String]) -> bool {
    let mut it = words.iter().map(String::as_str).skip_while(|w| w.contains('=') && !w.starts_with('-'));
    let Some(first) = it.next() else { return false };
    let rest: Vec<&str> = it.collect();
    match (first.rsplit('/').next().unwrap_or(first), rest.as_slice()) {
        ("cargo", ["test" | "nextest", args @ ..]) => only_flags(args, &["-p", "--package", "--manifest-path", "-j", "--jobs", "--features"]),
        ("go", ["test", args @ ..]) => args.iter().all(|a| a.starts_with('-') || a.starts_with("./")),
        ("npm" | "pnpm" | "yarn" | "bun", ["test", args @ ..]) => only_flags(args, &[]),
        ("npm" | "pnpm" | "yarn" | "bun", ["run", "test", args @ ..]) => only_flags(args, &[]),
        ("make" | "just", ["test" | "check"]) => true,
        ("pytest", args) => only_flags(args, &[]),
        _ => false,
    }
}

/// True when every argument is a flag, or the value of one of the flags that takes a value.
fn only_flags(args: &[&str], takes_value: &[&str]) -> bool {
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if takes_value.contains(arg) {
            skip = true;
        } else if *arg == "--" || arg.starts_with('-') || *arg == ">" || arg.starts_with("2>") || arg.starts_with('>') {
            // flags, the `--` that ends them, and redirections
        } else {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(name: &str, script: &str) -> CheckSpec {
        CheckSpec {
            name: name.into(),
            argv: ["bash", "-o", "pipefail", "-c", script].iter().map(|s| s.to_string()).collect(),
            timeout_secs: 600,
        }
    }

    fn work(id: &str, objective: &str, checks: Vec<CheckSpec>) -> PhaseSpec {
        PhaseSpec {
            id: id.into(),
            kind: PhaseKind::Work,
            objective: objective.to_string(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks,
            max_attempts: None,
            timeout_secs: None,
        }
    }

    /// The objective and the checks of the first real task, as they were planned.
    fn the_real_plan() -> PhaseSpec {
        work(
            "fix-from-files-silence",
            "With --from-files (recorded input) the player never raises the silent input fault or \
             restarts for silence-while-playing, because the check is gated by a new PlayerConfig field that \
             main.rs turns off for InputMode::Files and leaves on for live capture; a new test named with the \
             words from_files_silence feeds a from-files style session (restart off, send_start off, that field \
             off) an input side that stays silent while output is reported playing for several times the silence \
             limit and asserts the session ends with no Fault events and no Restarting events; all existing \
             player tests still pass.",
            vec![
                sh(
                    "new-test",
                    "cargo test -p player from_files_silence > /tmp/player-ffs.log 2>&1 && grep -Eq \"[1-9][0-9]* passed\" /tmp/player-ffs.log",
                ),
                sh("all-player", "cargo test -p player"),
            ],
        )
    }

    #[test]
    fn the_first_real_plan_is_flagged() {
        assert_eq!(self_satisfied_phases(&[the_real_plan()]), ["fix-from-files-silence"]);
    }

    #[test]
    fn a_reproducing_check_beside_the_new_test_clears_it() {
        let mut p = the_real_plan();
        p.checks.push(sh("repro", "cargo run -q -p player -- --from-files tests/fixtures/silent.json 2>&1 | grep -vq Fault"));
        assert!(self_satisfied_phases(&[p]).is_empty());
    }

    #[test]
    fn an_existing_test_picked_out_by_name_is_a_reproducing_check_and_clears_it() {
        let mut p = the_real_plan();
        p.checks.push(sh("existing", "cargo test -p player the_silence_limit_is_respected"));
        assert!(self_satisfied_phases(&[p]).is_empty());
    }

    #[test]
    fn the_names_the_objective_says_are_created_are_found() {
        let names = created_names(&the_real_plan().objective);
        assert!(names.contains(&"from_files_silence".to_string()), "{names:?}");
        assert!(!names.contains(&"main.rs".to_string()), "main.rs is changed, not made: {names:?}");
    }

    #[test]
    fn a_phase_with_only_a_suite_check_and_nothing_created_is_not_flagged() {
        let p = work("refactor", "Split the parser module in two without changing what it accepts or rejects anywhere", vec![sh("t", "cargo test -p parser")]);
        assert!(self_satisfied_phases(&[p]).is_empty());
    }

    #[test]
    fn a_new_script_the_check_runs_is_flagged_alone() {
        let p = work(
            "verify",
            "Add a new script scripts/verify_invoices.sh that exits 1 when an invoice total is wrong, and the exporter passes it",
            vec![sh("v", "bash scripts/verify_invoices.sh")],
        );
        assert_eq!(self_satisfied_phases(&[p]), ["verify"]);
    }

    #[test]
    fn a_check_that_only_mentions_a_longer_name_does_not_count_as_running_it() {
        let p = work(
            "p",
            "Add a new test named parse_empty_input that feeds an empty string and asserts the error says so",
            vec![sh("t", "cargo test -p parser parse_empty_input_with_spaces")],
        );
        assert!(self_satisfied_phases(&[p]).is_empty());
    }

    #[test]
    fn a_check_that_is_neither_own_nor_a_suite_run_means_the_phase_is_not_flagged() {
        let mut p = the_real_plan();
        p.checks = vec![sh("own", "cargo test -p player from_files_silence"), sh("other", "grep -q gated crates/player/src/main.rs")];
        assert!(self_satisfied_phases(&[p]).is_empty());
    }

    #[test]
    fn a_suite_alone_is_not_flagged_even_when_something_is_created() {
        let mut p = the_real_plan();
        p.checks = vec![sh("all", "cargo test -p player")];
        assert!(self_satisfied_phases(&[p]).is_empty(), "no check runs what the phase creates");
    }

    #[test]
    fn reviews_are_never_flagged() {
        let mut p = the_real_plan();
        p.kind = PhaseKind::Review;
        assert!(self_satisfied_phases(&[p]).is_empty());
    }

    #[test]
    fn each_kind_of_whole_suite_command_is_recognised() {
        let suites = [
            "cargo test",
            "cargo test -p player",
            "cargo test --workspace -- --nocapture",
            "go test ./...",
            "npm test",
            "npm run test -- --ci",
            "pnpm test",
            "make test",
            "pytest -q",
        ];
        for script in suites {
            let (segments, _) = segments_of(&sh("c", script).argv);
            assert!(segments.iter().any(|(_, w)| is_suite_command(w)), "{script}");
        }
        let narrow = ["cargo test -p player from_files_silence", "go test ./pkg -run TestX", "pytest -k silence", "npm test -- x", "cargo build"];
        for script in narrow {
            let (segments, _) = segments_of(&sh("c", script).argv);
            assert!(!segments.iter().any(|(_, w)| is_suite_command(w)), "{script} picks something out");
        }
    }

    #[test]
    fn two_phases_are_judged_separately() {
        let good = work("ok", "Split the parser module in two without changing what it accepts or rejects anywhere", vec![sh("t", "cargo test -p parser")]);
        assert_eq!(self_satisfied_phases(&[good, the_real_plan()]), ["fix-from-files-silence"]);
    }
}
