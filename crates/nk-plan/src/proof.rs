//! Commands an objective names as its proof, and whether a phase's checks run them.
//!
//! An old mission often says "Check after the last commit: `./scripts/verify.sh` exits 0". That
//! command is the person's own definition of done, so on this engine it must be a check, not
//! something a narrower set of checks stands in for. [`uncovered_proof_commands`] finds such
//! commands and names the ones no check of the phase runs.

use nk_core::{CheckSpec, PhaseSpec};

/// Words that open a sentence which says what proves the work: "Check …: `cmd`", "Done = `cmd`".
const LEAD_MARKERS: [&str; 6] = ["check", "success", "done", "proof", "verify", "acceptance"];
/// The most words that may sit between a lead marker and the `:` or `=` that introduces the command.
const LEAD_REACH: usize = 6;
/// Words that may stand between a command and its "exits 0" without changing what it means.
const MODALS: [&str; 9] = ["must", "should", "will", "now", "still", "then", "needs", "to", "also"];
/// Programs that, as the first word of a backticked term, make it a command rather than a name.
const PROGRAMS: [&str; 33] = [
    "cargo", "npm", "npx", "pnpm", "yarn", "bun", "bunx", "go", "make", "just", "pytest", "python", "python3", "uv", "tox",
    "node", "deno", "bash", "sh", "ruby", "bundle", "rake", "gradle", "mvn", "dotnet", "swift", "xcodebuild", "tsc",
    "eslint", "vitest", "jest", "playwright", "cd",
];

/// The commands the objective of `phase` ties to success that none of its checks runs, in the
/// order they appear, each once. Pure.
///
/// A backticked command counts as tied to success when the words right after it say it must
/// exit 0 or pass ("`make verify` exits 0", "`npm test` must pass", "is green"), or when the
/// sentence opens with a marker such as "Check", "Success =", "Done =" or "Proof" and the command
/// follows its `:` or `=`. A command the objective only mentions ("run `cargo fmt` first", "do
/// not use `npm install`", "`npm test` passes today") is not. Commands about git are left to the
/// concern about git, because a worker on this engine is told not to touch it.
///
/// A check runs the command when every word of the command appears in the check's script, in
/// order. Extra words between them (more flags) are allowed; a different command is not.
pub(crate) fn uncovered_proof_commands(phase: &PhaseSpec) -> Vec<String> {
    let scripts: Vec<Vec<String>> = phase.checks.iter().map(script_words).collect();
    let mut found: Vec<String> = Vec::new();
    for command in proof_commands(&phase.objective) {
        let words: Vec<&str> = command.split_whitespace().collect();
        let covered = scripts.iter().any(|script| runs(script, &words));
        if !covered && !found.contains(&command) {
            found.push(command);
        }
    }
    found
}

/// Every backticked command the objective ties to success, in order, whitespace collapsed.
fn proof_commands(objective: &str) -> Vec<String> {
    let (masked, codes) = mask_code(objective);
    let mut out = Vec::new();
    for (at, term) in codes {
        let command = term.split_whitespace().collect::<Vec<_>>().join(" ");
        if !looks_like_command(&command) {
            continue;
        }
        let before = &masked[..at];
        let after = &masked[at + MASK.len_utf8()..];
        if says_it_must_pass(after) || introduced_as_proof(before) {
            out.push(command);
        }
    }
    out
}

/// What stands in for a backticked term once it is taken out of the text.
const MASK: char = '·';

/// The text with every backticked term replaced by [`MASK`], and each term with the byte offset
/// of its mask. An unmatched backtick is left as it is.
fn mask_code(text: &str) -> (String, Vec<(usize, String)>) {
    let mut masked = String::new();
    let mut codes = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let Some(len) = rest[open + 1..].find('`') else { break };
        masked.push_str(&rest[..open]);
        codes.push((masked.len(), rest[open + 1..open + 1 + len].to_string()));
        masked.push(MASK);
        rest = &rest[open + len + 2..];
    }
    masked.push_str(rest);
    (masked, codes)
}

/// True for a term a person would type at a prompt, not a name, a path or a phrase.
fn looks_like_command(term: &str) -> bool {
    let Some(first) = term.split_whitespace().next() else { return false };
    if first == "git" {
        return false;
    }
    first.starts_with("./") || first.starts_with("../") || first.ends_with(".sh") || PROGRAMS.contains(&first)
}

/// True when the words straight after a command say it must exit 0 or pass.
fn says_it_must_pass(after: &str) -> bool {
    let words: Vec<String> = after
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .take(8)
        .collect();
    let mut at = 0;
    while words.get(at).is_some_and(|w| MODALS.contains(&w.as_str())) {
        at += 1;
    }
    let word = |i: usize| words.get(at + i).map(String::as_str);
    let ends_the_claim = |i: usize| !matches!(word(i), Some("today" | "already" | "currently" | "before"));
    match word(0) {
        Some("exits" | "exit" | "exited" | "returns" | "return") => {
            let mut i = 1;
            while matches!(word(i), Some("with" | "code" | "status")) {
                i += 1;
            }
            matches!(word(i), Some("0" | "zero")) || matches!(word(1), Some("cleanly"))
        }
        Some("passes" | "pass" | "passing" | "succeeds" | "succeed") => ends_the_claim(1),
        Some("is" | "goes" | "stays" | "be") => matches!(word(1), Some("green")) && ends_the_claim(2),
        Some("runs") => matches!(word(1), Some("clean" | "green")),
        _ => false,
    }
}

/// True when the sentence the command sits in opens with a proof marker and the command follows
/// its `:` or `=`. `before` is the masked text up to the command.
fn introduced_as_proof(before: &str) -> bool {
    let sentence = before.rsplit(['\n', ';']).next().unwrap_or(before);
    let sentence = match sentence.rfind(". ") {
        Some(at) => &sentence[at + 2..],
        None => sentence,
    };
    let mut head = sentence.trim().to_string();
    // "Check: `a` and `b`": the earlier terms and the joining words do not break the lead.
    loop {
        let trimmed = head.trim_end();
        let stripped = [" and", " or", " then", " run", " the command", " also", ",", "&", "\u{b7}"]
            .iter()
            .find_map(|tail| trimmed.strip_suffix(tail));
        match stripped {
            Some(rest) => head = rest.to_string(),
            None => {
                head = trimmed.to_string();
                break;
            }
        }
    }
    if !(head.ends_with(':') || head.ends_with('=')) {
        return false;
    }
    let words: Vec<String> = head
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().rposition(|w| LEAD_MARKERS.contains(&w.as_str())).is_some_and(|i| words.len() - 1 - i <= LEAD_REACH)
}

/// The words of the command a check runs: its script when it goes through a shell, else its argv.
fn script_words(check: &CheckSpec) -> Vec<String> {
    let text = match check.argv.as_slice() {
        [program, .., flag, script] if flag == "-c" && matches!(program.rsplit('/').next(), Some("sh" | "bash" | "zsh" | "dash")) => {
            script.clone()
        }
        argv => argv.join(" "),
    };
    text.split_whitespace().map(|w| w.trim_start_matches("./").to_string()).collect()
}

/// True when every word of `command` appears in `script`, in order.
fn runs(script: &[String], command: &[&str]) -> bool {
    let mut from = 0;
    for word in command {
        let word = word.trim_start_matches("./");
        match script[from..].iter().position(|s| s == word) {
            Some(i) => from += i + 1,
            None => return false,
        }
    }
    !command.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::PhaseKind;

    fn check(script: &str) -> CheckSpec {
        CheckSpec {
            name: "c".to_string(),
            argv: ["bash", "-o", "pipefail", "-c", script].iter().map(|s| s.to_string()).collect(),
            timeout_secs: 600,
        }
    }

    fn phase(objective: &str, checks: &[&str]) -> PhaseSpec {
        PhaseSpec {
            id: "build".into(),
            kind: PhaseKind::Work,
            objective: objective.to_string(),
            persona: None,
            skills: Vec::new(),
            depends: Vec::new(),
            runtime: None,
            tier: None,
            checks: checks.iter().map(|s| check(s)).collect(),
            max_attempts: None,
            timeout_secs: None,
        }
    }

    fn missing(objective: &str, checks: &[&str]) -> Vec<String> {
        uncovered_proof_commands(&phase(objective, checks))
    }

    #[test]
    fn a_command_checked_after_the_work_and_expected_to_exit_zero_is_named_when_no_check_runs_it() {
        let found = missing(
            "Fix the two findings and nothing else. Check after the last commit: `./scripts/verify.sh` exits 0 and the tests are green.",
            &["cd web && npx vitest run", "cd web && npx tsc --noEmit", "cd web && npx playwright test"],
        );
        assert_eq!(found, vec!["./scripts/verify.sh".to_string()]);
    }

    #[test]
    fn a_check_that_runs_the_command_covers_it_however_it_is_written() {
        for script in ["./scripts/verify.sh", "scripts/verify.sh", "bash scripts/verify.sh", "bash ./scripts/verify.sh && echo ok"] {
            let found = missing("Check after the last commit: `./scripts/verify.sh` exits 0", &["cargo test", script]);
            assert_eq!(found, Vec::<String>::new(), "{script}");
        }
    }

    #[test]
    fn extra_flags_in_the_check_still_cover_the_command_but_a_different_command_does_not() {
        let objective = "Success = `cargo clippy -p billing -- -D warnings` exits 0 with nothing printed";
        assert!(missing(objective, &["cargo clippy -p billing --all-targets -- -D warnings"]).is_empty());
        assert_eq!(missing(objective, &["cargo test -p billing"]).len(), 1);
        let objective = "Done: `cd web && npx playwright test` passes";
        assert_eq!(missing(objective, &["cd web && npx vitest run"]).len(), 1);
        assert!(missing(objective, &["cd web && npx playwright test --reporter=line"]).is_empty());
    }

    #[test]
    fn each_way_of_tying_a_command_to_success_is_recognised() {
        let cases = [
            "Make it work. `make verify` exits 0.",
            "Make it work. `make verify` must exit with code 0.",
            "Make it work; `npm test` passes when you are done.",
            "Make it work. `npm run lint` is green at the end.",
            "Make it work. `./ci.sh` should now pass.",
            "Make it work. Success = `just gate`",
            "Make it work. Done = `just gate`.",
            "Make it work. Proof: `just gate`.",
            "Make it work. Check the result with: `just gate`.",
            "Make it work. Check: `cargo build` and `just gate`.",
        ];
        for objective in cases {
            let found = missing(objective, &["echo ok"]);
            assert!(!found.is_empty(), "{objective:?} should name a command");
        }
    }

    #[test]
    fn a_command_the_objective_only_mentions_is_not_named() {
        let cases = [
            "Run `cargo fmt` before you finish and keep the diff small enough to read in one sitting.",
            "Do not use `npm install`; the lockfile is already right and must not change.",
            "The command `npm test` passes today, so only the new case needs work in the parser.",
            "The script `./scripts/seed.sh` creates the sample data that the exporter reads from disk.",
            "Check the layout in `web/src/app/globals.css` and keep the existing class names.",
            "Update `docs/NOTES.md` and mention `make verify` as the way to run the gate.",
        ];
        for objective in cases {
            assert_eq!(missing(objective, &["echo ok"]), Vec::<String>::new(), "{objective:?}");
        }
    }

    #[test]
    fn names_and_paths_are_not_commands_even_after_a_success_marker() {
        let found = missing("Add the exporter. Success = `export_invoices` returns sorted rows and `src/billing/export.rs` has a test", &["echo ok"]);
        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn git_commands_are_left_to_the_git_concern() {
        let found = missing("Done = `git status --porcelain` is empty and `git log` shows two commits", &["echo ok"]);
        assert_eq!(found, Vec::<String>::new());
        let found = missing("Check: `git status --porcelain` exits 0", &["echo ok"]);
        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn a_marker_far_from_the_command_does_not_introduce_it() {
        let found = missing(
            "Check that the page, the list, the header and the footer all keep their old spacing: then fix `make verify` problems",
            &["echo ok"],
        );
        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn a_marker_in_an_earlier_sentence_does_not_reach_the_next() {
        let found = missing("Check the notes. Run `make verify` when you want to look around.", &["echo ok"]);
        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn two_missing_commands_are_both_named_once_in_order() {
        let found = missing("Done: `make verify` exits 0, and later `make verify` exits 0 again; `npm test` passes.", &["echo ok"]);
        assert_eq!(found, vec!["make verify".to_string(), "npm test".to_string()]);
    }

    #[test]
    fn a_phase_with_no_checks_names_every_proof_command() {
        let found = missing("Done = `make verify` exits 0", &[]);
        assert_eq!(found, vec!["make verify".to_string()]);
    }

    #[test]
    fn an_unmatched_backtick_is_text_not_a_command() {
        assert_eq!(missing("Check: `make verify exits 0 and the rest is prose", &["echo ok"]), Vec::<String>::new());
    }
}
