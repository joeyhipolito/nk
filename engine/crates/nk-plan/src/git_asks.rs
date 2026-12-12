//! What an old objective asks of git that a worker on this engine cannot do.
//!
//! The engine makes one commit per attempt and `nk deliver --merge` makes the commit a person
//! sees; a worker is told not to touch git and its sandbox denies the writes. An objective that
//! asks for "exactly two new commits", a commit message, a clean `git status`, a stash, another
//! branch or a tag therefore asks for something that cannot come out the way it says.
//! [`git_asks`] finds those requests so the person can see them before the run.

use crate::adopt_concerns::{NEGATION_REACH, NEGATORS};

/// What each kind of request is called in the concern text.
const COMMIT: &str = "a commit";
const COMMITS: &str = "a number of commits";
const MESSAGE: &str = "a commit message";
const CLEAN: &str = "a clean working tree";
const STASH: &str = "a stash";
const BRANCH: &str = "a new or different branch";
const TAG: &str = "a tag";

/// Words before "commit", "stash" or "tag" that make it a verb someone is being told to do.
const ASK_PREV: [&str; 12] = ["then", "and", "to", "must", "should", "will", "please", "you", "can", "may", "also", "finally"];
/// Words that turn "commits" into a number of them.
const COUNT_WORDS: [&str; 17] = [
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "single", "exactly", "separate", "multiple",
    "several", "atomic", "each",
];
/// Words that make "commits" a mention of ones that already exist.
const EXISTING: [&str; 10] = ["previous", "last", "latest", "recent", "earlier", "existing", "prior", "above", "those", "these"];
/// Words shortly before "branch" that make it a branch someone is being told to make or move to.
const BRANCH_PREV: [&str; 9] = ["create", "creating", "make", "making", "new", "switch", "switching", "another", "own"];

/// What the objective asks of git that a worker cannot do, in the order it first appears, each
/// kind once, as a short noun phrase ("a commit message"). A request that is itself a refusal
/// ("do not commit") does not count, and a refusal never reaches into the next sentence. Pure.
pub(crate) fn git_asks(objective: &str) -> Vec<&'static str> {
    let mut found: Vec<&'static str> = Vec::new();
    for sentence in sentences(objective) {
        let words = words_of(&sentence);
        for at in 0..words.len() {
            let negated = words[at.saturating_sub(NEGATION_REACH)..at].iter().any(|w| NEGATORS.contains(&w.as_str()));
            for kind in asks_at(&words, at, negated) {
                if !found.contains(&kind) {
                    found.push(kind);
                }
            }
        }
    }
    found
}

/// The sentences of `text`: split at `. `, `! `, `? `, `;` and line ends, so a file name such as
/// `main.rs` stays whole.
fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let stops = match c {
            ';' | '\n' => true,
            '.' | '!' | '?' => chars.peek().is_none_or(|n| n.is_whitespace()),
            _ => false,
        };
        if stops {
            out.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    out.push(current);
    out
}

/// Lower-case words: runs of letters, digits, `-` and `'`. Backticks only separate.
fn words_of(sentence: &str) -> Vec<String> {
    sentence
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '\''))
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// What the word at `at` asks for. `negated` says a refusal comes shortly before it.
fn asks_at(words: &[String], at: usize, negated: bool) -> Vec<&'static str> {
    let word = words[at].as_str();
    let before = |n: usize| at.checked_sub(n).and_then(|i| words.get(i)).map(String::as_str);
    let after = |n: usize| words.get(at + n).map(String::as_str);
    let prev = before(1);
    let git = prev == Some("git");
    let verb = at == 0 || git || prev.is_some_and(|p| ASK_PREV.contains(&p));
    let nothing_to = prev == Some("to") && matches!(before(2), Some("nothing" | "anything" | "something"));
    let mut out = Vec::new();
    // The one clean-tree request that is written as a negation: "no uncommitted changes".
    if word == "uncommitted" && matches!(prev, Some("no" | "without" | "zero" | "any" | "nothing")) {
        return vec![CLEAN];
    }
    if negated {
        return out;
    }
    match word {
        "commit" | "committing" if verb && !nothing_to => {
            out.push(COMMIT);
            if (1..=4).filter_map(after).any(|w| w == "message") {
                out.push(MESSAGE);
            }
        }
        "commit" | "commits" => {
            let counted = (1..=3).filter_map(before).any(|w| COUNT_WORDS.contains(&w) || w.chars().all(|c| c.is_ascii_digit()));
            let existing = (1..=3).filter_map(before).any(|w| EXISTING.contains(&w));
            if counted && !existing {
                out.push(COMMITS);
            }
            if word == "commit" && after(1) == Some("message") {
                out.push(MESSAGE);
            }
        }
        "stash" | "stashing" if verb => out.push(STASH),
        "tag" | "tagging" if verb => out.push(TAG),
        "branch" | "branches" => {
            if git || (1..=4).filter_map(before).any(|w| BRANCH_PREV.contains(&w)) {
                out.push(BRANCH);
            }
        }
        "checkout" | "switch" if git => out.push(BRANCH),
        "porcelain" | "--porcelain" => out.push(CLEAN),
        "status" if git_status_empty(words, at) => out.push(CLEAN),
        "clean" | "cleanly" => {
            let after_tree = (1..=3).filter_map(before).any(|w| matches!(w, "tree" | "worktree" | "working" | "status" | "directory" | "checkout"));
            let before_tree = matches!(after(1), Some("tree" | "worktree" | "working" | "git" | "status" | "checkout" | "directory"));
            if after_tree || before_tree {
                out.push(CLEAN);
            }
        }
        _ => {}
    }
    out
}

/// True when the word at `at` is the `status` of "git status" and the next words ask for it to be
/// empty or clean.
fn git_status_empty(words: &[String], at: usize) -> bool {
    at > 0
        && words[at - 1] == "git"
        && words[at + 1..words.len().min(at + 7)]
            .iter()
            .any(|w| matches!(w.as_str(), "empty" | "clean" | "nothing" | "porcelain" | "--porcelain"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_objective_that_asked_for_two_commits_is_named_in_full() {
        let objective = "Fix the two findings in the FINDINGS list above and nothing else, in order. For each: make the smallest \
            change that resolves it, run the proof named for it, and commit with the message given and a body naming the \
            proof; a new or changed test goes in the same commit. Check after the last commit: `./scripts/verify.sh` exits 0 \
            and `git status --porcelain` is empty. Done = exactly two new commits in order, tree clean, gate green. Must NOT \
            change any other file; must NOT push.";
        assert_eq!(git_asks(objective), vec![COMMIT, MESSAGE, CLEAN, COMMITS]);
    }

    #[test]
    fn each_kind_of_request_is_named() {
        let cases: [(&str, &str); 24] = [
            ("Commit locally only and make the tests pass in the parser crate", COMMIT),
            ("Make the change, then commit it with a short summary of what changed", COMMIT),
            ("Make the change and commit the result when the tests pass", COMMIT),
            ("Run `git commit -am done` once the tests pass", COMMIT),
            ("Land exactly two new commits, one per finding", COMMITS),
            ("Make one commit per finding in the order listed", COMMITS),
            ("The result is a single commit on the branch", COMMITS),
            ("Make 3 commits, one for each step of the migration", COMMITS),
            ("Write a commit message that names the finding it fixes", MESSAGE),
            ("Commit with the message `fix(web): scroll padding` and a body", MESSAGE),
            ("Leave the tree clean when you are done with the fix", CLEAN),
            ("Done when the working tree is clean and the tests pass", CLEAN),
            ("`git status --porcelain` is empty at the end of the work", CLEAN),
            ("Leave no uncommitted changes behind when you finish the migration", CLEAN),
            ("Done = the tests pass, tree clean", CLEAN),
            ("Stash any local edits before you begin the migration of the table", STASH),
            ("Run `git stash` before the build and pop it after", STASH),
            ("Create a new branch for the change and work on it there", BRANCH),
            ("Switch to the release branch before you edit the changelog", BRANCH),
            ("Work on its own branch so the main branch stays untouched by the experiment", BRANCH),
            ("Run `git checkout -b fix-zoom` before editing the composer", BRANCH),
            ("Tag the release v1.2.0 when the changelog is written and the tests pass", TAG),
            ("Then tag it with the version number from Cargo.toml", TAG),
            ("Run `git tag v2` after the last test passes", TAG),
        ];
        for (objective, kind) in cases {
            let found = git_asks(objective);
            assert!(found.contains(&kind), "{objective:?} -> {found:?}, wanted {kind:?}");
        }
    }

    #[test]
    fn a_refusal_is_not_a_request_and_does_not_reach_the_next_sentence() {
        for objective in [
            "Do not commit, branch, stash or tag anything; the tests in the parser crate must pass",
            "Never commit. Make the parser reject an unterminated string with an error that names the line",
            "Without creating a branch or a stash, make the export function pass its tests",
            "Must NOT push and must NOT make a new branch; the fix lives in the existing file only",
        ] {
            assert_eq!(git_asks(objective), Vec::<&str>::new(), "{objective:?}");
        }
        assert_eq!(git_asks("Do not push. Commit the work when the tests pass"), vec![COMMIT]);
    }

    #[test]
    fn words_that_only_look_like_git_are_left_alone() {
        for objective in [
            "Read the latest commits first so the change builds on the scroll padding work already there",
            "Compare against the previous two commits and explain what the second one broke in the parser",
            "The pre-commit hook in the repo runs the formatter, so keep the formatting rules as they are",
            "Add a `tag` field to the record and show it in the list view of the table",
            "Remove the stale branch of the match arm in the parser and keep the others",
            "Clean up the helper functions in the module and keep their names",
            "The commit history page lists each author with the number of changes they made",
            "Run `git status` to see what changed and `git log` to see the history for the report",
            "A branch in the decision tree stops when the node has no children left to visit",
        ] {
            assert_eq!(git_asks(objective), Vec::<&str>::new(), "{objective:?}");
        }
    }

    #[test]
    fn a_file_name_does_not_end_a_sentence() {
        // `main.rs` must not split the sentence, or "Do not" would no longer reach "commit".
        assert_eq!(git_asks("Do not edit main.rs or commit anything while you work on the exporter"), Vec::<&str>::new());
    }

    #[test]
    fn each_kind_is_listed_once_in_the_order_it_first_appears() {
        let found = git_asks("Tag the release. Commit the work, then commit again. Leave the tree clean. Tag it twice.");
        assert_eq!(found, vec![TAG, COMMIT, CLEAN]);
    }

    #[test]
    fn nothing_to_commit_is_a_state_not_an_order() {
        assert_eq!(git_asks("The output says there is nothing to commit when the tool has run twice in a row"), Vec::<&str>::new());
    }
}
