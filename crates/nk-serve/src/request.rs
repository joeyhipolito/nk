//! Reading what a person wrote after `@agent`: the goal, and which repo it is about.

use std::path::{Path, PathBuf};

/// A request with its `repo:<path>` word taken out.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Request {
    /// What the person wants, without the `repo:` word. Lines are kept; spaces are tidied.
    pub goal: String,
    /// The text after `repo:`, as written. `Some("")` when the word had no path.
    pub repo: Option<String>,
}

/// Splits a request into its goal and the first `repo:<path>` word, if any.
pub(crate) fn parse_request(text: &str) -> Request {
    let mut repo: Option<String> = None;
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut kept: Vec<&str> = Vec::new();
        for word in line.split_whitespace() {
            match word.strip_prefix("repo:") {
                Some(path) if repo.is_none() => repo = Some(path.trim_end_matches([',', ';']).to_string()),
                _ => kept.push(word),
            }
        }
        lines.push(kept.join(" "));
    }
    let goal = lines.join("\n").trim().to_string();
    Request { goal, repo }
}

/// Expands a leading `~` or `~/` with the home folder from `HOME`. Anything else is
/// returned as written.
pub(crate) fn expand_home(path: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match (path, home) {
        ("~", Some(home)) => home,
        (rest, Some(home)) if rest.starts_with("~/") => home.join(&rest[2..]),
        (other, _) => PathBuf::from(other),
    }
}

/// Whether `path` is the top of a git repository or linked worktree (it has a `.git`).
pub(crate) fn is_git_repo(path: &Path) -> bool {
    path.is_absolute() && path.join(".git").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repo_word_is_taken_out_of_the_goal() {
        let parsed = parse_request("Add a parser repo:/work/lib to the library");
        assert_eq!(parsed, Request { goal: "Add a parser to the library".into(), repo: Some("/work/lib".into()) });
    }

    #[test]
    fn a_request_without_a_repo_word_keeps_its_lines() {
        let parsed = parse_request("Fix the bug\n\nIt crashes on empty input");
        assert_eq!(parsed.repo, None);
        assert_eq!(parsed.goal, "Fix the bug\n\nIt crashes on empty input");
    }

    #[test]
    fn only_the_first_repo_word_counts_and_a_trailing_comma_is_dropped() {
        let parsed = parse_request("do it repo:/a, repo:/b");
        assert_eq!(parsed.repo.as_deref(), Some("/a"));
        assert_eq!(parsed.goal, "do it repo:/b");
    }

    #[test]
    fn a_repo_word_with_no_path_is_an_empty_path() {
        assert_eq!(parse_request("do it repo:").repo.as_deref(), Some(""));
    }

    #[test]
    fn a_request_that_is_only_a_repo_word_has_an_empty_goal() {
        assert_eq!(parse_request("repo:/a").goal, "");
    }

    #[test]
    fn home_is_expanded_only_at_the_start() {
        let home = std::env::var("HOME").unwrap_or_default();
        assert_eq!(expand_home("~/code/x"), PathBuf::from(format!("{home}/code/x")));
        assert_eq!(expand_home("/a/~/b"), PathBuf::from("/a/~/b"));
    }

    #[test]
    fn a_folder_counts_as_a_repo_only_with_a_dot_git_and_an_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_git_repo(dir.path()));
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(is_git_repo(dir.path()));
        assert!(!is_git_repo(Path::new("relative/path")));
    }
}
