//! Running git as a child process, never through a shell.
//!
//! Only used inside temporary folders this crate creates. The environment is pinned so the
//! user's own git config (signing, hooks, templates) cannot change what an eval does.

use nk_core::{Fault, Outcome};
use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Stdio};

/// Runs `git` with string arguments in `dir` and returns its standard output.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Outcome<String> {
    let os: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    git_os(Some(dir), &os)
}

/// Runs `git` with arguments that may be paths. `dir` is the working directory, if any.
pub(crate) fn git_os(dir: Option<&Path>, args: &[&OsStr]) -> Outcome<String> {
    let mut command = Command::new("git");
    command
        .args(args)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Nanika Eval")
        .env("GIT_AUTHOR_EMAIL", "eval@nanika.local")
        .env("GIT_COMMITTER_NAME", "Nanika Eval")
        .env("GIT_COMMITTER_EMAIL", "eval@nanika.local");
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let what = args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let output = command.output().map_err(|e| Fault::io(format!("could not start git {what}: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Fault::io(format!("git {what} failed ({}): {}", output.status, stderr.trim())));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
