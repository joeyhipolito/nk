//! The read wall for a check.
//!
//! A check is a command the planner or a worker wrote, run as the person. It once ran with the person's whole file system
//! readable, so a test or a `build.rs` the work added could read `~/.ssh` and `~/.config/gh` and send them out, whatever wall the
//! worker's own tools had. A checker given a [`ReadWall`] starts each command under `sandbox-exec` with a profile that **denies
//! reading** the paths the wall lists (the worker's hidden list, made again for the check's workspace), and allows everything else.
//!
//! What this does not do, and the README says so: it limits **reading** of the listed paths, and (fix round 1, review W4) **writing**
//! of a short list of places that run code later outside every wall ([`write_denials`]: shell start-up files, `~/Library/LaunchAgents`,
//! `~/.alluka/bin`, the Claude settings and hooks, git's own config, `~/.ssh`). Everywhere else a check may still write as the person
//! can, and the network is open. It is a denylist, as the worker's wall is: a sign-in that is on no list stays readable.
//! It is for macOS (`sandbox-exec`); where that program is not there the check runs without the wall and says so in a note. A program
//! that is already inside a sandbox cannot start a second one: [`probe`] finds that out once, when the run is wired, and
//! [`require_applicable`] turns it into one plain sentence at the start of the run (fix round 1, review W5).

use nk_core::{Fault, Outcome};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The program that applies a profile to a command. Its place is fixed: a program found on `PATH` is not trusted for a wall.
pub(crate) const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// What a check may not read: for the folder a check runs in, the paths its command must not be able to read. Made by the caller
/// (it is the worker's hidden list, which `nk-worker` knows how to make); this crate only applies it. An `Err` stops the check, so
/// a list that could not be made is never a wall that is quietly missing.
#[derive(Clone)]
pub struct ReadWall {
    paths: Arc<PathsFor>,
    /// The paths a check may not write (fix round 1, review W4): places that run code later, outside every wall.
    no_write: Vec<PathBuf>,
}

/// What makes a wall's list for a folder.
type PathsFor = dyn Fn(&Path) -> Outcome<Vec<PathBuf>> + Send + Sync;

impl ReadWall {
    /// A wall whose paths are given by `paths` for each check's folder. It forbids no writing until [`ReadWall::deny_writes`].
    pub fn new(paths: impl Fn(&Path) -> Outcome<Vec<PathBuf>> + Send + Sync + 'static) -> Self {
        Self { paths: Arc::new(paths), no_write: Vec::new() }
    }

    /// The same wall that also forbids a check to write each of `paths` (a file, or a folder and all under it), whether it is there yet
    /// or not. See [`write_denials`] for the list nk uses.
    #[must_use]
    pub fn deny_writes(mut self, paths: Vec<PathBuf>) -> Self {
        self.no_write = paths;
        self
    }

    /// The paths the check run in `workdir` may not read.
    pub(crate) fn paths(&self, workdir: &Path) -> Outcome<Vec<PathBuf>> {
        (self.paths)(workdir)
    }

    /// The paths no check may write.
    pub(crate) fn no_write(&self) -> &[PathBuf] {
        &self.no_write
    }
}

/// What a check may not WRITE under the home folder `home` (fix round 1, review W4): each is a place whose contents run later as the
/// person, outside every wall, so a check that could write it could plant a command that steals a sign-in at the next login, the next
/// shell or the next Claude session: the shell's start-up files, `~/Library/LaunchAgents`, `~/.alluka/bin` (nk's own and the
/// person's programs), the Claude settings and hooks, git's own configuration and `~/.ssh`. The paths are listed whether they exist
/// or not: a file that is not there yet cannot be created either.
pub fn write_denials(home: &Path) -> Vec<PathBuf> {
    [
        ".zshrc",
        ".zprofile",
        ".zshenv",
        ".bashrc",
        ".bash_profile",
        ".profile",
        "Library/LaunchAgents",
        ".alluka/bin",
        ".claude/settings.json",
        ".claude/settings.local.json",
        ".claude/hooks",
        ".config/git",
        ".gitconfig",
        ".ssh",
    ]
    .iter()
    .map(|rel| home.join(rel))
    .collect()
}

/// The words nk fails a run with when a profile cannot be applied (fix round 1, review W5).
pub const INSIDE_A_SANDBOX: &str = "nk is running inside a sandbox; checks cannot be walled. Run it from a plain shell, or with `--sandbox off`";

/// What trying to apply a profile came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    /// `sandbox-exec` started a command under a profile.
    Applies,
    /// `sandbox-exec` is there and could not apply a profile (this program is already inside a sandbox, or something else forbids it);
    /// what it said.
    Refused(String),
    /// `sandbox-exec` is not here: a check runs without the wall and says so in a note, as before.
    Absent,
}

/// Tries once to start `/usr/bin/true` under the plainest profile there is. Nothing is written and nothing but `true` runs.
pub fn probe() -> Probe {
    if !Path::new(SANDBOX_EXEC).is_file() {
        return Probe::Absent;
    }
    match std::process::Command::new(SANDBOX_EXEC)
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => Probe::Applies,
        Ok(out) => Probe::Refused(String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect()),
        Err(error) => Probe::Refused(error.to_string()),
    }
}

/// Fails with [`INSIDE_A_SANDBOX`] (and what `sandbox-exec` said) when the probe found that a profile cannot be applied. Called when a
/// run is wired, so that every check is not one failure with no word of why.
pub fn require_applicable(probe: &Probe) -> Outcome<()> {
    match probe {
        Probe::Refused(said) if said.is_empty() => Err(Fault::invalid(INSIDE_A_SANDBOX)),
        Probe::Refused(said) => Err(Fault::invalid(format!("{INSIDE_A_SANDBOX} (sandbox-exec said: {said})"))),
        Probe::Applies | Probe::Absent => Ok(()),
    }
}

impl fmt::Debug for ReadWall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReadWall(..)")
    }
}

/// A profile that allows everything and denies reading each of `paths` and writing each of `no_write` (a file, or a folder and all
/// under it), under the name it is given and under the name it resolves to through links: the sandbox matches the real path, and
/// `/var` is `/private/var`.
pub(crate) fn profile(paths: &[PathBuf], no_write: &[PathBuf]) -> String {
    let mut text = String::from("(version 1)\n(allow default)\n");
    for path in forms(paths) {
        text.push_str(&format!("(deny file-read* (subpath \"{}\"))\n", quoted(&path)));
    }
    for path in forms(no_write) {
        text.push_str(&format!("(deny file-write* (subpath \"{}\"))\n", quoted(&path)));
    }
    text
}

/// Each absolute path as given and as it resolves, once.
fn forms(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for path in paths {
        for form in [Some(path.clone()), path.canonicalize().ok()].into_iter().flatten() {
            if form.is_absolute() && !seen.contains(&form) {
                seen.push(form);
            }
        }
    }
    seen
}

/// A path as the text between the quotes of a profile string: a backslash or a quote is escaped, so a name can never end the string
/// and add a rule of its own.
fn quoted(path: &Path) -> String {
    let mut out = String::new();
    for c in path.to_string_lossy().chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_allows_everything_and_denies_reading_each_path_once_with_its_quotes_escaped() {
        let text = profile(&[PathBuf::from("/home/example/.ssh"), PathBuf::from("/home/example/.ssh"), PathBuf::from("/home/example/a\"b) (allow file-read* (subpath \"/\")) \\")], &[]);
        assert!(text.starts_with("(version 1)\n(allow default)\n"), "{text}");
        assert_eq!(text.matches("/home/example/.ssh").count(), 1, "a path given twice is denied once: {text}");
        assert!(text.contains("(deny file-read* (subpath \"/home/example/a\\\"b) (allow file-read* (subpath \\\"/\\\")) \\\\\"))"), "a name cannot end the string: {text}");
        assert_eq!(text.lines().filter(|l| l.starts_with("(allow")).count(), 1, "no second allow rule can be written by a name: {text}");
    }

    #[test]
    fn a_relative_path_is_not_in_a_profile() {
        assert_eq!(profile(&[PathBuf::from("relative/x")], &[PathBuf::from("relative/y")]), "(version 1)\n(allow default)\n");
    }

    #[test]
    fn a_profile_denies_writing_each_path_to_write_and_the_list_is_the_one_the_review_named() {
        let home = Path::new("/home/example");
        let text = profile(&[], &write_denials(home));
        for rel in [
            ".zshrc",
            ".zprofile",
            ".zshenv",
            ".bashrc",
            ".bash_profile",
            ".profile",
            "Library/LaunchAgents",
            ".alluka/bin",
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks",
            ".config/git",
            ".gitconfig",
            ".ssh",
        ] {
            assert!(text.contains(&format!("(deny file-write* (subpath \"/home/example/{rel}\"))")), "{rel} is write-denied: {text}");
        }
        assert!(!text.contains("file-read*"), "writing is denied, reading is not: {text}");
        assert!(!text.contains("(subpath \"/home/example\")") && !text.contains("(subpath \"/home/example/\")"), "the home folder as a whole stays writable: {text}");
    }

    #[test]
    fn a_probe_that_was_refused_is_one_plain_sentence_and_a_probe_that_applied_or_is_absent_is_nothing() {
        let Err(said) = require_applicable(&Probe::Refused("sandbox_apply: Operation not permitted".into())) else { panic!("a refused probe must fail") };
        assert!(said.message.starts_with(INSIDE_A_SANDBOX) && said.message.contains("Operation not permitted"), "{said}");
        let Err(bare) = require_applicable(&Probe::Refused(String::new())) else { panic!("a refused probe must fail") };
        assert_eq!(bare.message, INSIDE_A_SANDBOX);
        assert!(require_applicable(&Probe::Applies).is_ok() && require_applicable(&Probe::Absent).is_ok());
        assert_eq!(INSIDE_A_SANDBOX, "nk is running inside a sandbox; checks cannot be walled. Run it from a plain shell, or with `--sandbox off`");
    }
}
