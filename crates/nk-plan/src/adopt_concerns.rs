//! Concerns that only matter for a mission that was written for the old orchestrator and has
//! been given checks: what its objectives ask for that this engine cannot do (outside the
//! workspace, or of git), phases whose only check is that a file exists, success conditions no
//! check looks at, and commands the objective names as its proof that no check runs.

use crate::concerns::concerns;
use crate::git_asks::git_asks;
use crate::proof::uncovered_proof_commands;
use nk_core::{CheckSpec, MissionSpec, PhaseKind, PhaseSpec};

/// Words that, shortly before a keyword, mean the objective is saying NOT to do it.
pub(crate) const NEGATORS: [&str; 10] = ["not", "never", "no", "without", "dont", "don't", "doesn't", "avoid", "nor", "except"];
/// How many words back a negator may be and still count.
pub(crate) const NEGATION_REACH: usize = 6;
/// How many words after "send" or "post" a message noun may come and still count.
const MESSAGE_REACH: usize = 5;

/// Markers after which an old-style objective states what must be true when it is done.
const SUCCESS_MARKERS: [&str; 6] =
    ["success =", "success:", "success criteria", "success condition", "done when", "acceptance:"];

/// File endings that make a bare word look like a path.
const FILE_ENDINGS: [&str; 18] = [
    ".rs", ".go", ".ts", ".tsx", ".js", ".md", ".json", ".yaml", ".yml", ".toml", ".sql", ".py", ".sh", ".html", ".css",
    ".pdf", ".txt", ".docx",
];

/// What a person should look at in a mission that was adopted from the old format, on top of
/// what [`concerns`] says. Pure.
///
/// - a phase whose objective asks for something outside the workspace (a tracker update, a
///   push, a pull request, a deploy, a message to someone), because a worker on this engine can
///   only change files in its workspace;
/// - a phase whose objective asks the worker to commit, to make a number of commits, to write a
///   commit message, to leave the tree clean, to stash, to switch or make a branch, or to tag,
///   because the engine makes the commits and `nk deliver` makes the one a person sees;
/// - a work phase whose only checks test that a file exists;
/// - a work phase whose objective names a command as what must exit 0 or pass ("Check after
///   the last commit: `./scripts/verify.sh` exits 0") that none of its checks runs;
/// - a work phase whose objective states a success condition and none of whose checks mentions
///   anything that condition names.
pub fn adoption_concerns(spec: &MissionSpec) -> Vec<String> {
    let mut out = Vec::new();
    for phase in &spec.phases {
        let asked = outside_world(&phase.objective);
        if !asked.is_empty() {
            out.push(format!(
                "phase `{}`: the objective asks for {}, which a worker on this engine cannot do: it is confined to its \
                 workspace, the engine makes the commits, and delivery is `nk deliver`. Do that part by hand after the run, \
                 or take it out of the objective",
                phase.id,
                asked.join(", ")
            ));
        }
        let git = git_asks(&phase.objective);
        if !git.is_empty() {
            out.push(format!(
                "phase `{}`: the objective asks for {}, which a worker on this engine cannot do: it is told not to touch git \
                 and its sandbox denies it, so the engine makes one commit per attempt and `nk deliver --merge` makes the \
                 commit a person sees, with the number of commits, the message and the branch set there; take it out of the \
                 objective, or do that part by hand when delivering",
                phase.id,
                git.join(", ")
            ));
        }
        if phase.kind != PhaseKind::Work || phase.checks.is_empty() {
            continue;
        }
        let proofs = uncovered_proof_commands(phase);
        if phase.checks.iter().all(only_tests_existence) {
            out.push(format!(
                "phase `{}`: the only check is that a file exists, so nothing else the objective says is checked",
                phase.id
            ));
        } else if let Some(term) = uncovered_success(phase).filter(|term| !proofs.contains(term)) {
            out.push(format!(
                "phase `{}`: the objective states a success condition (it names `{term}`) that no check looks at",
                phase.id
            ));
        }
        if !proofs.is_empty() {
            let (them, verb) = if proofs.len() == 1 { ("it", "runs") } else { ("them", "run") };
            out.push(format!(
                "phase `{}`: the objective names {} as what must pass, and no check of the phase {verb} {them}: add {them} as a \
                 check, word for word, or the run can be accepted without the proof the objective asks for",
                phase.id,
                proofs.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ")
            ));
        }
    }
    out
}

/// Every concern for an adopted mission: [`concerns`] and [`adoption_concerns`], where a
/// phase-level "only a file exists" replaces the per-check message about the same phase.
pub(crate) fn all_concerns(spec: &MissionSpec) -> Vec<String> {
    let extra = adoption_concerns(spec);
    let mut base = concerns(spec);
    for phase in &spec.phases {
        let phase_level = format!("phase `{}`: the only check is that a file exists", phase.id);
        if extra.iter().any(|c| c.starts_with(&phase_level)) {
            let prefix = format!("phase `{}`: check ", phase.id);
            base.retain(|c| !(c.starts_with(&prefix) && c.contains("only tests that a file exists")));
        }
    }
    base.extend(extra);
    base
}

// ------------------------------------------------------------- the outside world

/// What an objective asks for that lies outside the workspace, in the order it first appears,
/// each kind once. A mention that is itself a refusal ("do not push") does not count.
fn outside_world(objective: &str) -> Vec<&'static str> {
    let words = words_of(objective);
    let mut found: Vec<&'static str> = Vec::new();
    for at in 0..words.len() {
        let Some(kind) = kind_at(&words, at) else { continue };
        let from = at.saturating_sub(NEGATION_REACH);
        if words[from..at].iter().any(|w| NEGATORS.contains(&w.as_str())) {
            continue;
        }
        if !found.contains(&kind) {
            found.push(kind);
        }
    }
    found
}

/// Lower-case words: runs of letters, digits, `-` and `'`.
fn words_of(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '\''))
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// The kind of outside action that starts at word `at`, if any.
fn kind_at(words: &[String], at: usize) -> Option<&'static str> {
    let word = words[at].as_str();
    let next = words.get(at + 1).map(String::as_str);
    let two_on = words.get(at + 2).map(String::as_str);
    match word {
        "tracker" if matches!(next, Some("update" | "create" | "comment" | "issue" | "issues" | "status")) => {
            Some("a tracker change")
        }
        "linear" if matches!(next, Some("issue" | "issues")) => Some("a tracker change"),
        "close" | "closing" | "closes" if next == Some("tracker") || (next == Some("the") && two_on == Some("tracker")) => {
            Some("a tracker change")
        }
        w if w.starts_with("trk-") && closes_nearby(words, at) => Some("a tracker change"),
        "push" | "pushes" | "pushing" | "pushed" if !matches!(next, Some("notification" | "notifications")) => Some("a push"),
        "pr" | "prs" | "pull-request" | "pull-requests" => Some("a pull request"),
        "pull" if matches!(next, Some("request" | "requests")) => Some("a pull request"),
        "deploy" | "deploys" | "deploying" | "deployed" | "deployment" | "deployments" => Some("a deploy"),
        "publish" | "publishes" | "publishing" => Some("a publication"),
        "notify" | "notifies" => Some("a message to someone"),
        "send" | "sends" | "sending" | "post" | "posts" | "posting" => {
            let end = words.len().min(at + 1 + MESSAGE_REACH);
            let has_noun = words[at + 1..end].iter().any(|w| {
                matches!(
                    w.as_str(),
                    "email" | "emails" | "message" | "messages" | "telegram" | "slack" | "discord" | "dm" | "notification" | "notifications" | "tweet"
                )
            });
            has_noun.then_some("a message to someone")
        }
        _ => None,
    }
}

/// True when a word that closes or updates something comes in the three words before `at`.
fn closes_nearby(words: &[String], at: usize) -> bool {
    words[at.saturating_sub(3)..at]
        .iter()
        .any(|p| matches!(p.as_str(), "close" | "closing" | "closes" | "closed" | "update" | "comment"))
}

// ----------------------------------------------------------------- weak checks

/// The text a check runs: the script when it goes through a shell, else its words.
fn script_of(check: &CheckSpec) -> String {
    match check.argv.as_slice() {
        [program, .., flag, script] if flag == "-c" && matches!(program.rsplit('/').next(), Some("sh" | "bash" | "zsh" | "dash")) => {
            script.clone()
        }
        argv => argv.join(" "),
    }
}

/// True when the check does nothing but ask whether a path exists. Asks [`concerns`] about a
/// one-check probe mission, so the two cannot disagree about what that means.
fn only_tests_existence(check: &CheckSpec) -> bool {
    let probe = MissionSpec {
        title: "probe".to_string(),
        repo: None,
        base: None,
        allow_unchecked: false,
        phases: vec![PhaseSpec {
            id: "probe".into(),
            kind: PhaseKind::Work,
            objective: "one two three four five six seven eight nine".to_string(),
            persona: None,
            skills: Vec::new(),
            depends: Vec::new(),
            runtime: None,
            tier: None,
            checks: vec![check.clone()],
            max_attempts: None,
            timeout_secs: None,
        }],
    };
    concerns(&probe).iter().any(|c| c.contains("only tests that a file exists"))
}

// ------------------------------------------------------------ uncovered success

/// When the objective states a success condition and names things in it (a quoted term, a
/// path), and no check's text mentions any of them, the first such term.
fn uncovered_success(phase: &PhaseSpec) -> Option<String> {
    let lower = phase.objective.to_lowercase();
    let at = SUCCESS_MARKERS.iter().filter_map(|m| lower.find(m)).min()?;
    // `lower` and the objective differ in length only for rare characters; fall back to all of it.
    let clause = phase.objective.get(at..).unwrap_or(&phase.objective);
    let terms = named_terms(clause);
    if terms.is_empty() {
        return None;
    }
    let scripts: Vec<String> = phase.checks.iter().map(script_of).collect();
    let covered = terms.iter().any(|term| scripts.iter().any(|script| mentions(script, term)));
    (!covered).then(|| terms.into_iter().next().unwrap_or_default())
}

/// True when `script` contains `term`, its file name, or (for a command) its first two words.
fn mentions(script: &str, term: &str) -> bool {
    if script.contains(term) {
        return true;
    }
    if term.contains('/') {
        let name = term.rsplit('/').next().unwrap_or(term);
        return !name.is_empty() && script.contains(name);
    }
    let mut words = term.split_whitespace();
    match (words.next(), words.next()) {
        (Some(a), Some(b)) => script.contains(&format!("{a} {b}")),
        _ => false,
    }
}

/// Backticked terms and path-like words of `clause`, in order, each once.
fn named_terms(clause: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut outside = String::new();
    let mut parts = clause.split('`');
    if let Some(first) = parts.next() {
        outside.push_str(first);
    }
    for (i, part) in parts.enumerate() {
        // The first part was outside the backticks, so parts alternate inside, outside, inside…
        if i % 2 == 0 {
            let term = part.trim();
            if !term.is_empty() && !terms.iter().any(|t| t == term) {
                terms.push(term.to_string());
            }
        } else {
            outside.push(' ');
            outside.push_str(part);
        }
    }
    for word in outside.split_whitespace() {
        let word = word.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | ',' | ';' | ':' | '.'));
        let looks_like_path = word.contains('/') || FILE_ENDINGS.iter().any(|e| word.ends_with(e));
        if word.len() >= 3 && word.chars().any(char::is_alphabetic) && looks_like_path && !terms.iter().any(|t| t == word) {
            terms.push(word.to_string());
        }
    }
    terms
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn check(script: &str) -> CheckSpec {
        CheckSpec {
            name: "c".to_string(),
            argv: ["bash", "-o", "pipefail", "-c", script].iter().map(|s| s.to_string()).collect(),
            timeout_secs: 600,
        }
    }

    fn phase(id: &str, kind: PhaseKind, objective: &str, checks: Vec<CheckSpec>) -> PhaseSpec {
        PhaseSpec {
            id: id.into(),
            kind,
            objective: objective.to_string(),
            persona: None,
            skills: Vec::new(),
            depends: if kind == PhaseKind::Review { vec!["build".into()] } else { Vec::new() },
            runtime: None,
            tier: None,
            checks,
            max_attempts: None,
            timeout_secs: None,
        }
    }

    fn mission(phases: Vec<PhaseSpec>) -> MissionSpec {
        MissionSpec { title: "t".into(), repo: Some(PathBuf::from("/repo")), base: None, allow_unchecked: false, phases }
    }

    fn one_work(objective: &str, checks: Vec<CheckSpec>) -> MissionSpec {
        mission(vec![phase("build", PhaseKind::Work, objective, checks)])
    }

    fn mentions_any(found: &[String], needle: &str) -> bool {
        found.iter().any(|c| c.contains(needle))
    }

    #[test]
    fn a_clean_adopted_phase_raises_nothing() {
        let spec = one_work(
            "The parser rejects an unterminated string with an error that names the line of the string",
            vec![check("cargo test -p parser")],
        );
        assert_eq!(adoption_concerns(&spec), Vec::<String>::new());
    }

    #[test]
    fn each_kind_of_outside_world_request_is_named() {
        let cases = [
            ("Close TRK-123 in the tracker once the tests pass", "a tracker change"),
            ("Update the tracker issue with the result", "a tracker change"),
            ("Run `tracker update TRK-9 --status done` when finished", "a tracker change"),
            ("Push the branch to origin when it is green", "a push"),
            ("Open a pull request with the change", "a pull request"),
            ("Create a PR titled after the mission", "a pull request"),
            ("Deploy the build to staging and confirm it answers", "a deploy"),
            ("Send a message to the team channel with the summary", "a message to someone"),
            ("Send an email to the owner when it is done", "a message to someone"),
            ("Post the result to Slack", "a message to someone"),
            ("Publish the article to the blog", "a publication"),
        ];
        for (objective, kind) in cases {
            let found = adoption_concerns(&one_work(objective, vec![check("cargo test")]));
            assert!(mentions_any(&found, kind), "{objective:?} -> {found:?}");
            assert!(mentions_any(&found, "nk deliver"), "the concern should say why: {found:?}");
        }
    }

    #[test]
    fn a_refusal_to_do_it_is_not_a_request_to_do_it() {
        for objective in [
            "Do not push, open PRs, deploy, or touch production. Keep the diff small and make the tests pass",
            "Never deploy; the parser rejects a bad string with an error that names its line",
            "Without sending any message, make the export function pass its tests in the billing crate",
        ] {
            let found = adoption_concerns(&one_work(objective, vec![check("cargo test")]));
            assert_eq!(found, Vec::<String>::new(), "{objective:?}");
        }
    }

    #[test]
    fn a_refusal_to_push_next_to_an_order_to_commit_names_only_the_commit() {
        // Round 4 let this sentence through; round 5 asks about commits, so it is named, once.
        let found = adoption_concerns(&one_work(
            "Do not push, open PRs, deploy, or touch production. Commit locally only and make the tests pass",
            vec![check("cargo test")],
        ));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(mentions_any(&found, "asks for a commit,"), "{found:?}");
        assert!(!mentions_any(&found, "a push"), "{found:?}");
    }

    #[test]
    fn words_that_only_look_like_outside_actions_are_left_alone() {
        for objective in [
            "The push notification text for a shipped order names the order and its delivery date clearly",
            "The inbound email parser reads the sender and the subject of a forwarded invoice message",
            "The component posts its own state to the store in the test harness and the test reads it",
        ] {
            let found = adoption_concerns(&one_work(objective, vec![check("cargo test")]));
            assert_eq!(found, Vec::<String>::new(), "{objective:?}");
        }
    }

    #[test]
    fn a_review_phase_asking_for_the_outside_world_is_flagged_too() {
        let spec = mission(vec![
            phase("build", PhaseKind::Work, "The parser rejects a bad string with an error that names its line", vec![check("cargo test")]),
            phase("verify", PhaseKind::Review, "Verify the work, then close the tracker issue and push the branch to origin", vec![]),
        ]);
        let found = adoption_concerns(&spec);
        assert!(mentions_any(&found, "phase `verify`: the objective asks for a tracker change, a push"), "{found:?}");
    }

    #[test]
    fn a_phase_left_with_only_a_file_exists_check_is_named_once() {
        let spec = one_work(
            "Write NOTES.md with the findings, a section per option and a recommendation at the end of it",
            vec![check("test -s NOTES.md")],
        );
        let found = adoption_concerns(&spec);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("phase `build`: the only check is that a file exists"), "{found:?}");
        // Combined with the general concerns, the per-check message is not repeated.
        let all = all_concerns(&spec);
        assert_eq!(all.iter().filter(|c| c.contains("file exists")).count(), 1, "{all:?}");
    }

    #[test]
    fn a_file_exists_check_next_to_a_real_one_is_not_flagged_at_phase_level() {
        let spec = one_work(
            "Write NOTES.md with the findings, a section per option and a recommendation at the end of it",
            vec![check("test -s NOTES.md"), check("grep -q '## Recommendation' NOTES.md")],
        );
        assert_eq!(adoption_concerns(&spec), Vec::<String>::new());
    }

    #[test]
    fn a_success_condition_that_no_check_mentions_is_flagged() {
        let spec = one_work(
            "Add the exporter. Success = `export_invoices` returns the rows sorted by date and src/billing/export.rs has a unit test",
            vec![check("cargo test -p parser")],
        );
        let found = adoption_concerns(&spec);
        assert!(mentions_any(&found, "success condition (it names `export_invoices`)"), "{found:?}");
    }

    #[test]
    fn a_success_condition_a_check_mentions_is_not_flagged() {
        for script in ["cargo test -p billing export_invoices", "grep -q export_invoices src/lib.rs", "cargo test export.rs"] {
            let spec = one_work(
                "Add the exporter. Success = `export_invoices` returns the rows sorted by date and src/billing/export.rs has a test",
                vec![check(script)],
            );
            assert_eq!(adoption_concerns(&spec), Vec::<String>::new(), "{script}");
        }
    }

    #[test]
    fn a_command_term_counts_as_mentioned_by_its_first_two_words() {
        let spec = one_work(
            "Fix the lint errors in the crate. Success = `cargo clippy -p billing -- -D warnings` exits 0 with nothing printed",
            vec![check("cargo clippy -p billing --all-targets -- -D warnings")],
        );
        assert_eq!(adoption_concerns(&spec), Vec::<String>::new());
    }

    #[test]
    fn a_success_clause_that_names_nothing_specific_is_left_to_a_person() {
        let spec = one_work(
            "Tidy the module. Success = the module reads better and nobody is confused by its names any more",
            vec![check("cargo test")],
        );
        assert_eq!(adoption_concerns(&spec), Vec::<String>::new());
    }

    #[test]
    fn a_review_phase_has_no_checks_to_compare_with_so_only_the_outside_world_applies() {
        let spec = mission(vec![
            phase("build", PhaseKind::Work, "The parser rejects a bad string with an error that names its line", vec![check("cargo test")]),
            phase("review", PhaseKind::Review, "Review the diff. Success = `parser.rs` has no unwrap outside tests and every branch is tested", vec![]),
        ]);
        assert_eq!(adoption_concerns(&spec), Vec::<String>::new());
    }

    // ---------------------------------------------------- round 5: the real adoption

    /// An objective in the shape of the one the first real adoption got wrong, written afresh.
    const COMMITTING: &str = "Fix the two findings in the list above and nothing else, in order. For each: make the smallest change \
        that resolves it, run the proof named for it, and commit with the message given; a test goes in the same commit. \
        Check after the last commit: `./scripts/verify.sh` exits 0 and `git status --porcelain` is empty. Done = exactly two \
        new commits in order, tree clean, gate green. Must NOT change any other file; must NOT push.";

    #[test]
    fn before_and_after_the_real_case_the_gate_script_and_the_commits_are_both_named() {
        // The six checks the first real adoption produced, none of which runs the gate script.
        let checks = vec![
            check("cd web && npx vitest run"),
            check("cd web && npx tsc --noEmit"),
            check("cd web && npx eslint ."),
            check("cd web && npx playwright test"),
        ];
        let found = adoption_concerns(&one_work(COMMITTING, checks.clone()));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(mentions_any(&found, "asks for a commit, a commit message, a clean working tree, a number of commits"), "{found:?}");
        assert!(mentions_any(&found, "names `./scripts/verify.sh` as what must pass, and no check of the phase runs it"), "{found:?}");
        assert!(mentions_any(&found, "`nk deliver --merge`"), "{found:?}");
        // With the gate script added, only the commits remain.
        let mut with_gate = checks;
        with_gate.push(check("./scripts/verify.sh"));
        let found = adoption_concerns(&one_work(COMMITTING, with_gate));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(mentions_any(&found, "a number of commits"), "{found:?}");
    }

    #[test]
    fn a_proof_command_is_named_once_not_also_as_an_uncovered_success_term() {
        let found = adoption_concerns(&one_work(
            "Add the exporter. Success = `./scripts/verify.sh` exits 0 for the billing crate with the new test in it",
            vec![check("cargo test -p billing")],
        ));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(mentions_any(&found, "names `./scripts/verify.sh` as what must pass"), "{found:?}");
    }

    #[test]
    fn a_success_term_that_is_not_a_proof_command_still_gets_the_old_concern_beside_the_new_one() {
        let found = adoption_concerns(&one_work(
            "Add the exporter. Success = `export_invoices` returns sorted rows and `make verify` exits 0 at the end",
            vec![check("cargo test -p parser")],
        ));
        assert!(mentions_any(&found, "success condition (it names `export_invoices`)"), "{found:?}");
        assert!(mentions_any(&found, "names `make verify` as what must pass"), "{found:?}");
    }

    #[test]
    fn two_proof_commands_make_one_line_in_the_plural() {
        let found = adoption_concerns(&one_work(
            "Fix the build. Done: `make lint` exits 0 and `make verify` exits 0 when the change is finished",
            vec![check("cargo test")],
        ));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(mentions_any(&found, "names `make lint`, `make verify` as what must pass, and no check of the phase run them"), "{found:?}");
    }

    #[test]
    fn a_command_the_objective_only_mentions_raises_nothing_and_neither_does_a_review() {
        let spec = mission(vec![
            phase(
                "build",
                PhaseKind::Work,
                "Fix the parser so it rejects a bad string; run `cargo fmt` first and never use `npm install` here",
                vec![check("cargo test -p parser")],
            ),
            phase("review", PhaseKind::Review, "Review the change. Check: `make verify` exits 0 on the final tree", vec![]),
        ]);
        assert_eq!(adoption_concerns(&spec), Vec::<String>::new());
    }

    #[test]
    fn each_git_request_in_a_review_phase_is_named_too() {
        let spec = mission(vec![
            phase("build", PhaseKind::Work, "The parser rejects a bad string with an error that names its line", vec![check("cargo test")]),
            phase("verify", PhaseKind::Review, "Review the diff, then tag the release and create a new branch for the follow-up", vec![]),
        ]);
        let found = adoption_concerns(&spec);
        assert!(mentions_any(&found, "phase `verify`: the objective asks for a tag, a new or different branch"), "{found:?}");
    }

    #[test]
    fn a_refusal_to_touch_git_raises_nothing() {
        let found = adoption_concerns(&one_work(
            "Make the parser reject a bad string. Do not commit, stash, tag or switch branches; the engine records the work",
            vec![check("cargo test -p parser")],
        ));
        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn the_git_concern_says_in_one_sentence_what_the_engine_does_instead() {
        let found = adoption_concerns(&one_work(
            "Make the change and leave the tree clean when you are done with it",
            vec![check("cargo test")],
        ));
        assert_eq!(found.len(), 1, "{found:?}");
        for needle in ["told not to touch git", "sandbox denies it", "one commit per attempt", "`nk deliver --merge`"] {
            assert!(found[0].contains(needle), "{needle}: {found:?}");
        }
        assert!(!found[0].contains(". "), "one sentence, plus the advice after the last comma: {found:?}");
    }
}
