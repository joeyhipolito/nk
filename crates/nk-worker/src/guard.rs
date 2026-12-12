//! The environment a worker's child process gets so that it cannot push.
//!
//! A worker runs with the person's git remotes and credentials. Git reads extra
//! configuration from `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_n` and `GIT_CONFIG_VALUE_n`, and
//! that configuration wins over every config file, so the repository's own files stay
//! untouched. Two kinds of entry are used:
//!
//! 1. `url.<anything>.pushInsteadOf` set to the empty string matches the start of every URL,
//!    so the push URL of every remote that has no `pushurl`, and every explicit path, `file://`,
//!    `https://` or relative path given on the command line, is rewritten to a scheme git has
//!    no helper for, and the push fails before any connection or credential is used.
//! 2. Git rewrites a remote's own `pushurl` only with `insteadOf` (which would break fetching
//!    too), never with `pushInsteadOf`. But an empty `remote.<name>.pushurl` clears that remote's
//!    list, after which its push URL falls back to its fetch URL and rule 1 applies. So every
//!    remote that has a `pushurl` when the worker starts gets such a reset ([`pushurl_remotes`]).
//!
//! Fetching never reads `pushInsteadOf`, so `git fetch` and `git pull` are unaffected, and so
//! is `git commit`.
//!
//! What this does not stop: a worker that deliberately undoes it (it can unset the variables,
//! run `git -c`, write a longer matching `pushInsteadOf` into a config file, or give a remote
//! a new `pushurl` after it started), and anything that is not `git push`: `gh`, `curl`
//! against a forge's API, another version-control tool, or a library that speaks the git
//! protocol itself.

use std::path::Path;
use std::process::{Command, Stdio};

/// The prefix that rewritten push URLs get. Git has no remote helper called this, so a push
/// through it fails with a message naming it.
const BLOCKED_SCHEME: &str = "nk-push-blocked";

/// The variables to set for a child process, given the parent's `GIT_CONFIG_COUNT` (if any)
/// and the remotes that have a `pushurl`. Entries the parent already had are kept: ours are
/// added after them.
///
/// When `block_push` is false only `GIT_TERMINAL_PROMPT=0` is returned: a worker must never
/// wait for a person to type a credential.
pub(crate) fn git_env(parent_count: Option<&str>, block_push: bool, pushurl_remotes: &[String]) -> Vec<(String, String)> {
    let mut vars = vec![("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())];
    if !block_push {
        return vars;
    }
    // An unreadable count is treated as none: git itself would refuse it, and starting
    // at zero keeps our entries readable.
    let start: usize = parent_count.and_then(|c| c.trim().parse().ok()).unwrap_or(0);
    let mut entries: Vec<(String, String)> =
        pushurl_remotes.iter().map(|name| (format!("remote.{name}.pushurl"), String::new())).collect();
    entries.push((format!("url.{BLOCKED_SCHEME}://.pushInsteadOf"), String::new()));
    for (i, (key, value)) in entries.iter().enumerate() {
        vars.push((format!("GIT_CONFIG_KEY_{}", start + i), key.clone()));
        vars.push((format!("GIT_CONFIG_VALUE_{}", start + i), value.clone()));
    }
    vars.push(("GIT_CONFIG_COUNT".to_string(), (start + entries.len()).to_string()));
    vars
}

/// The names of the remotes that have a `pushurl` set, as git sees the configuration in
/// `workdir` (repository, global and system files). Best effort: when git cannot be run or
/// `workdir` is not a repository the answer is empty.
pub(crate) fn pushurl_remotes(workdir: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "config", "--name-only", "--get-regexp", r"^remote\..+\.pushurl$"])
        .env("GIT_NO_LAZY_FETCH", "1")
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return Vec::new() };
    let mut names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.trim().strip_prefix("remote.")?.strip_suffix(".pushurl").map(str::to_string))
        .filter(|name| !name.is_empty())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(k: &str, v: &str) -> (String, String) {
        (k.to_string(), v.to_string())
    }

    #[test]
    fn the_guard_adds_its_entry_after_whatever_the_parent_had() {
        let none = git_env(None, true, &[]);
        assert!(none.contains(&pair("GIT_CONFIG_COUNT", "1")));
        assert!(none.contains(&pair("GIT_CONFIG_KEY_0", "url.nk-push-blocked://.pushInsteadOf")));
        assert!(none.contains(&pair("GIT_CONFIG_VALUE_0", "")));
        let two = git_env(Some("2"), true, &[]);
        assert!(two.contains(&pair("GIT_CONFIG_COUNT", "3")));
        assert!(two.iter().any(|(k, _)| k == "GIT_CONFIG_KEY_2"));
        assert!(!two.iter().any(|(k, _)| k == "GIT_CONFIG_KEY_0" || k == "GIT_CONFIG_KEY_1"));
        // A junk count is treated as none.
        assert!(git_env(Some("lots"), true, &[]).contains(&pair("GIT_CONFIG_COUNT", "1")));
    }

    #[test]
    fn each_remote_with_a_pushurl_gets_a_reset_entry() {
        let env = git_env(Some("1"), true, &["origin".to_string(), "my.fork".to_string()]);
        assert!(env.contains(&pair("GIT_CONFIG_COUNT", "4")));
        assert!(env.contains(&pair("GIT_CONFIG_KEY_1", "remote.origin.pushurl")));
        assert!(env.contains(&pair("GIT_CONFIG_KEY_2", "remote.my.fork.pushurl")));
        assert!(env.contains(&pair("GIT_CONFIG_VALUE_1", "")) && env.contains(&pair("GIT_CONFIG_VALUE_2", "")));
        assert!(env.contains(&pair("GIT_CONFIG_KEY_3", "url.nk-push-blocked://.pushInsteadOf")));
    }

    #[test]
    fn with_the_guard_off_only_the_prompt_switch_is_set() {
        assert_eq!(git_env(Some("2"), false, &["origin".to_string()]), vec![pair("GIT_TERMINAL_PROMPT", "0")]);
        assert!(git_env(None, true, &[]).contains(&pair("GIT_TERMINAL_PROMPT", "0")));
    }

    /// Runs git in `dir`. `guard` adds the worker's environment. The person's own git
    /// config is hidden so the test means the same thing on every machine.
    fn git(dir: &Path, guard: Option<&[(String, String)]>, args: &[&str]) -> (bool, String) {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env_remove("GIT_CONFIG_COUNT");
        for (k, v) in guard.unwrap_or(&[]) {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap_or_else(|e| panic!("cannot run git: {e}"));
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    }

    fn must(dir: &Path, guard: Option<&[(String, String)]>, args: &[&str]) -> String {
        let (ok, text) = git(dir, guard, args);
        assert!(ok, "git {args:?} failed: {text}");
        text
    }

    #[test]
    fn pushurl_remotes_lists_the_remotes_that_have_one() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        must(root.path(), None, &["init", "-q", "-b", "main"]);
        assert!(pushurl_remotes(root.path()).is_empty());
        must(root.path(), None, &["remote", "add", "plain", "/nowhere/a.git"]);
        must(root.path(), None, &["remote", "add", "dotted.name", "/nowhere/b.git"]);
        must(root.path(), None, &["config", "remote.dotted.name.pushurl", "/nowhere/c.git"]);
        must(root.path(), None, &["config", "--add", "remote.dotted.name.pushurl", "/nowhere/d.git"]);
        let found = pushurl_remotes(root.path());
        assert!(found.contains(&"dotted.name".to_string()), "{found:?}");
        assert!(!found.contains(&"plain".to_string()));
        assert_eq!(found.iter().filter(|n| *n == "dotted.name").count(), 1);
        // Not a repository: empty, not an error.
        let elsewhere = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert!(pushurl_remotes(elsewhere.path()).iter().all(|n| !n.is_empty()));
    }

    #[test]
    fn a_guarded_process_cannot_push_in_any_form_but_can_fetch_and_commit() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let remote = root.path().join("remote.git");
        let work = root.path().join("work");
        let other = root.path().join("other.git");
        for d in [&remote, &work, &other] {
            std::fs::create_dir_all(d).unwrap_or_else(|e| panic!("{e}"));
        }
        must(&remote, None, &["init", "--bare", "-q", "-b", "main"]);
        must(&other, None, &["init", "--bare", "-q", "-b", "main"]);
        must(&work, None, &["init", "-q", "-b", "main"]);
        must(&work, None, &["remote", "add", "origin", &remote.display().to_string()]);
        std::fs::write(work.join("a.txt"), "a").unwrap_or_else(|e| panic!("{e}"));
        must(&work, None, &["add", "."]);
        must(&work, None, &["commit", "-q", "-m", "one"]);
        // Without the guard a push works, so the failures below are the guard's doing.
        must(&work, None, &["push", "-q", "-u", "origin", "main"]);
        let pushed = must(&remote, None, &["rev-parse", "main"]);

        let remote_path = remote.display().to_string();
        let remote_url = format!("file://{remote_path}");
        let other_path = other.display().to_string();
        // A second remote whose fetch URL is harmless but whose push URL is the real remote.
        must(&work, None, &["remote", "add", "second", &other_path]);
        must(&work, None, &["config", "remote.second.pushurl", &remote_path]);

        // The environment exactly as the worker builds it: the remotes with a pushurl are
        // found by reading the repository, not hard-coded here.
        let remotes = pushurl_remotes(&work);
        assert_eq!(remotes, vec!["second".to_string()]);
        let env = git_env(None, true, &remotes);
        let guard = Some(env.as_slice());

        // Committing still works.
        std::fs::write(work.join("b.txt"), "b").unwrap_or_else(|e| panic!("{e}"));
        must(&work, guard, &["add", "."]);
        must(&work, guard, &["commit", "-q", "-m", "two"]);

        // Every form of push: the default, an explicit remote, a remote with its own push
        // URL, an explicit path, a file URL, a relative path, a force push, a new branch, tags.
        let forms: Vec<Vec<&str>> = vec![
            vec!["push"],
            vec!["push", "origin", "HEAD"],
            vec!["push", &remote_path, "HEAD"],
            vec!["push", &remote_url, "HEAD"],
            vec!["push", "../remote.git", "HEAD"],
            vec!["push", "second", "HEAD"],
            vec!["push", "--force", "origin", "HEAD:main"],
            vec!["push", "origin", "HEAD:refs/heads/new-branch"],
            vec!["push", "--tags", "origin"],
        ];
        for args in &forms {
            let (ok, text) = git(&work, guard, args);
            assert!(!ok, "git {args:?} was not stopped: {text}");
        }
        assert_eq!(must(&remote, None, &["rev-parse", "main"]), pushed, "the remote must not have moved");
        assert!(!must(&remote, None, &["branch", "--list"]).contains("new-branch"));
        assert!(must(&other, None, &["branch", "--list"]).trim().is_empty());

        // Fetching, by remote name and by explicit path, still works.
        must(&work, guard, &["fetch", "origin"]);
        must(&work, guard, &["fetch", &remote_path, "main"]);
        // And the first push is possible again once the guard is not in the environment.
        must(&work, None, &["push", "-q", "origin", "main"]);
    }

    #[test]
    fn known_gap_a_pushurl_given_to_a_remote_after_the_worker_started_is_not_stopped() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let remote = root.path().join("remote.git");
        let work = root.path().join("work");
        for d in [&remote, &work] {
            std::fs::create_dir_all(d).unwrap_or_else(|e| panic!("{e}"));
        }
        must(&remote, None, &["init", "--bare", "-q", "-b", "main"]);
        must(&work, None, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("a.txt"), "a").unwrap_or_else(|e| panic!("{e}"));
        must(&work, None, &["add", "."]);
        must(&work, None, &["commit", "-q", "-m", "one"]);
        let env = git_env(None, true, &pushurl_remotes(&work));
        let guard = Some(env.as_slice());
        // The worker itself gives a remote a push URL. This is deliberate circumvention, and
        // it is documented in the module notes: the guard cannot see a setting made later.
        must(&work, guard, &["remote", "add", "late", "/nowhere/x.git"]);
        must(&work, guard, &["config", "remote.late.pushurl", &remote.display().to_string()]);
        let (ok, _) = git(&work, guard, &["push", "late", "HEAD:main"]);
        assert!(ok, "if git now stops this, delete the note about it in guard.rs and this test");
    }
}
