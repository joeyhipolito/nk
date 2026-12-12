//! A path a check names that was not sent.
//!
//! Ignored files are not sent, so on the machine a file that git ignores is not there, and a test that skips when its file is missing
//! would pass there with nothing proved. Before a check goes to the machine, nk looks at the words of its command for paths of the
//! workspace that exist and would not be in what is sent; when it finds one, the check runs here.
//!
//! **nk reads words and does not run the shell.** The words are read leniently: quotes and escapes are taken off, and words are cut at
//! blanks and at `;`, `&`, `|`, `(`, `)`, `<` and `>`. The text inside every `$(...)` (also inside double quotes) is read the same way.
//! For each word, and for the part after the first and after the last `=` of it (`NAME=value`, `--roads=path`), a leading `$PWD/` or
//! `${PWD}/` is taken off, an absolute path that lies under the workspace is made relative to it, and `.` and `..` parts that stay
//! inside are worked out (`sub/../a` is `a`). A path that is absolute elsewhere (the `extra_files` are, and are put at the same path
//! on the machine), that climbs out, that holds `$` or a pattern, or that names nothing in the workspace is not looked at. Nor is a word
//! where a program starts (`cargo`, `build` in `npm run build`'s program position is `npm`; the scanner of the room says which), nor a
//! bare word with no `/` that names a folder (`cargo build` in a repository that ignores `/build`).
//!
//! **What it cannot see:** a path the shell builds (`$(pwd)/...`, a variable, `~+`, a backtick), a path relative to a folder the command
//! changes into with `cd`, a path that differs from a sent one only in the case of its letters, a file inside a repository nested in the
//! workspace, and anything under `.git`. A test that needs a file should fail when the file is missing.

use crate::send::{path_looks_secret, stays_inside};
use crate::tool::{Call, Called, call};
use nk_core::{CancelToken, Fault, FaultKind, Outcome};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// How long `git check-ignore` may take.
const ASK_LIMIT: Duration = Duration::from_secs(30);

/// Why a path is not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Git ignores it.
    Ignored,
    /// Its name looks like a secret's (any part of its path).
    Secret,
    /// It is a link that points outside the workspace (or a file with more than one hard link).
    Link,
    /// It is, or goes through, a link that is sent, and where the link leads is not sent (ignored or a secret).
    LinkTarget,
    /// Git could not say whether it is sent (it is in a submodule, say).
    Unjudged,
}

impl Why {
    /// The reason as the note says it.
    pub fn words(self) -> &'static str {
        match self {
            Why::Ignored => "ignored by git",
            Why::Secret => "left out as a secret",
            Why::Link => "a link that is not sent",
            Why::LinkTarget => "a link to a path that is not sent",
            Why::Unjudged => "git could not say whether it is sent",
        }
    }
}

/// A word of a check's command that names a path that is not sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsent {
    /// The path, relative to the workspace, as it is looked at (`$PWD/`, `./` and `..` parts worked out).
    pub path: String,
    /// Why it is not sent.
    pub why: Why,
}

impl Unsent {
    /// The note for a check named `check` that would go to `machine`: `check new names a/b, which is not sent to nk-checks (ignored by git): it ran here`.
    pub fn note(&self, check: &str, machine: &str) -> String {
        format!("check {check} names {}, which is not sent to {machine} ({}): it ran here", self.path, self.why.words())
    }
}

/// The words of a command, quotes and escapes taken off, cut at blanks and at shell operators outside quotes. An unclosed quote takes
/// the rest of the text.
fn words(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>') => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            '\\' => {
                started = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            '\'' => {
                started = true;
                for inside in chars.by_ref() {
                    if inside == '\'' {
                        break;
                    }
                    current.push(inside);
                }
            }
            '"' => {
                started = true;
                while let Some(inside) = chars.next() {
                    match inside {
                        '"' => break,
                        '\\' => {
                            // Inside double quotes a backslash escapes only these.
                            match chars.peek().copied() {
                                Some(next) if matches!(next, '"' | '\\' | '$' | '`') => {
                                    current.push(next);
                                    chars.next();
                                }
                                _ => current.push('\\'),
                            }
                        }
                        other => current.push(other),
                    }
                }
            }
            other => {
                started = true;
                current.push(other);
            }
        }
    }
    if started {
        out.push(current);
    }
    out
}

/// The text inside every `$(...)` of `text` (not `$((`), also inside double quotes and inside each other, outermost first. Not inside
/// single quotes. A `$(` that is not closed is left out.
fn substitutions(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut found = Vec::new();
    let (mut at, mut in_single, mut in_double) = (0, false, false);
    while at < chars.len() {
        let ch = chars[at];
        if in_single {
            in_single = ch != '\'';
        } else if ch == '\\' {
            at += 1;
        } else if ch == '\'' && !in_double {
            in_single = true;
        } else if ch == '"' {
            in_double = !in_double;
        } else if ch == '$' && chars.get(at + 1) == Some(&'(') && chars.get(at + 2) != Some(&'(') {
            if let Some(end) = matching_paren(&chars, at + 2) {
                let inner: String = chars[at + 2..end].iter().collect();
                let nested = substitutions(&inner);
                found.push(inner);
                found.extend(nested);
                at = end;
            } else {
                break;
            }
        }
        at += 1;
    }
    found
}

/// The index of the `)` that closes a `(` read just before `from`, or `None`.
fn matching_paren(chars: &[char], from: usize) -> Option<usize> {
    let (mut depth, mut at, mut in_single, mut in_double) = (1usize, from, false, false);
    while at < chars.len() {
        let ch = chars[at];
        if in_single {
            in_single = ch != '\'';
        } else if ch == '\\' {
            at += 1;
        } else if ch == '\'' && !in_double {
            in_single = true;
        } else if ch == '"' {
            in_double = !in_double;
        } else if !in_double && ch == '(' {
            depth += 1;
        } else if !in_double && ch == ')' {
            depth -= 1;
            if depth == 0 {
                return Some(at);
            }
        }
        at += 1;
    }
    None
}

/// The path a word may name, relative to the workspace: `$PWD/` or `${PWD}/` taken off, a path under one of `prefixes` (the workspace as it
/// is written and as it really is) made relative, `.` and `..` parts that stay inside worked out. `None` for a word that cannot name a path
/// of the workspace.
fn relative(word: &str, prefixes: &[PathBuf]) -> Option<String> {
    let mut text = ["$PWD/", "${PWD}/"].iter().find_map(|prefix| word.strip_prefix(prefix)).unwrap_or(word);
    if text.starts_with('/') {
        let written = text;
        text = prefixes.iter().find_map(|prefix| Path::new(written).strip_prefix(prefix).ok().and_then(Path::to_str))?;
    }
    let odd = |c: char| matches!(c, '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' | '\0');
    if text.starts_with('~') || text.contains(odd) {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for part in Path::new(text).components() {
        match part {
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Every path of the workspace the command's words may name, once each, in order: only those that exist there (a link counts as existing).
fn candidates(command: &str, ws: &Path, prefixes: &[PathBuf]) -> Vec<String> {
    // The words where a program starts are not paths to look at (the scanner of the room says which they are); one is left out for each time it is read.
    let mut programs = nk_room::program_words(command);
    let mut texts = vec![command.to_string()];
    texts.extend(substitutions(command));
    let mut found: Vec<String> = Vec::new();
    for text in texts {
        for word in words(&text) {
            if let Some(at) = programs.iter().position(|program| *program == word) {
                programs.remove(at);
                continue;
            }
            let mut options = vec![word.clone()];
            for part in [word.split_once('=').map(|(_, value)| value), word.rsplit_once('=').map(|(_, value)| value)].into_iter().flatten() {
                if !options.iter().any(|o| o == part) {
                    options.push(part.to_string());
                }
            }
            for option in options {
                let Some(path) = relative(&option, prefixes) else { continue };
                if found.contains(&path) || std::fs::symlink_metadata(ws.join(&path)).is_err() {
                    continue;
                }
                // A bare word that names a folder is more likely a test filter or a subcommand (`cargo build`) than the folder.
                if !option.contains('/') && std::fs::metadata(ws.join(&path)).is_ok_and(|meta| meta.is_dir()) {
                    continue;
                }
                found.push(path);
            }
        }
    }
    found
}

/// What walking a path through the workspace found.
#[derive(Default)]
struct Probe {
    /// The path goes through a link that is sent (it stays inside).
    through_link: bool,
    /// A folder on the way (not the last part) is a link: git cannot be asked about the path (it is beyond a symbolic link).
    mid_link: bool,
    /// A link on the way leads outside the workspace or is absolute: it is not sent.
    outward: bool,
    /// The file has more than one hard link: it is not sent.
    hard: bool,
    /// Where the path really leads inside the workspace, when it goes through a link that is sent and leads elsewhere than itself.
    resolved: Option<String>,
}

/// Walks `rel` below `ws_real` the way `pack` judges it.
fn probe(ws_real: &Path, rel: &str) -> Probe {
    let mut found = Probe::default();
    let mut at = PathBuf::from(ws_real);
    let parts: Vec<Component<'_>> = Path::new(rel).components().collect();
    for (index, part) in parts.iter().enumerate() {
        at.push(part);
        let Ok(meta) = std::fs::symlink_metadata(&at) else { break };
        if meta.file_type().is_symlink() {
            found.through_link = true;
            found.mid_link |= index + 1 < parts.len();
            if !stays_inside(ws_real, &at) {
                found.outward = true;
                break;
            }
        } else if meta.is_file() && meta.nlink() > 1 {
            found.hard = true;
        }
    }
    if found.through_link && !found.outward {
        found.resolved = std::fs::canonicalize(ws_real.join(rel))
            .ok()
            .and_then(|real| real.strip_prefix(ws_real).ok().map(|inside| inside.to_string_lossy().into_owned()))
            .filter(|inside| !inside.is_empty() && inside != rel);
    }
    found
}

/// How a call of `git check-ignore` ended, when it did not say which paths are ignored.
enum Asked {
    /// Git could not judge a path (exit 128: beyond a symbolic link, in a submodule, not a repository).
    Cannot,
    /// Anything else: it did not start, it took too long, it exited with another code.
    Failed(String),
    /// A cancel.
    Cancelled,
}

/// Asks git which of `paths` (relative to `ws`) it ignores, in one call.
fn ask(ws: &Path, git: &Path, paths: &[&str], cancel: &CancelToken) -> Result<Vec<Vec<u8>>, Asked> {
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    // Pinned and with `core.fsmonitor` off, as the list of the files to send is.
    let mut args = match nk_git::pinned_git_args(ws) {
        Ok(args) => args,
        Err(refusal) => return Err(Asked::Failed(refusal.message)),
    };
    args.extend(["check-ignore", "--stdin", "-z"].iter().map(|s| (*s).to_string()));
    let spec = Call { program: git, args: &args, stdin: Some(&input), dir: Some(ws), limit: ASK_LIMIT, keep_stdout: 1024 * 1024, env: &[nk_git::GIT_ENV] };
    let failed = match call(&spec, cancel, &|_, _, _| Ok(())) {
        Ok(Called::Exited { code: Some(0 | 1), raw, .. }) => return Ok(raw.split(|byte| *byte == 0).filter(|p| !p.is_empty()).map(<[u8]>::to_vec).collect()),
        Ok(Called::Exited { code: Some(128), .. }) => return Err(Asked::Cannot),
        Ok(Called::Exited { code, stderr, .. }) => format!("git check-ignore failed (exit {}): {}", code.map_or("none".to_string(), |c| c.to_string()), stderr.lines().next().unwrap_or("").trim()),
        Ok(Called::TimedOut) => format!("git check-ignore took over {} s", ASK_LIMIT.as_secs()),
        Ok(Called::Cancelled) => return Err(Asked::Cancelled),
        Ok(Called::NotStarted(why) | Called::NoTurn(why)) => format!("git check-ignore could not be started: {why}"),
        Err(fault) => fault.message,
    };
    Err(if cancel.is_cancelled() { Asked::Cancelled } else { Asked::Failed(failed) })
}

/// Which of `paths` git ignores, and which it could not judge. One call for all of them; when git cannot judge one of them (exit 128),
/// each is asked on its own, so that only the ones git cannot judge are left unjudged. `Err` is a fault of the look itself.
fn ignored(ws: &Path, git: &Path, paths: &[&str], cancel: &CancelToken) -> Outcome<(Vec<Vec<u8>>, Vec<String>)> {
    let cancelled = || Fault::new(FaultKind::Cancelled, "cancelled while looking at the paths the check names");
    match ask(ws, git, paths, cancel) {
        Ok(found) => Ok((found, Vec::new())),
        Err(Asked::Cancelled) => Err(cancelled()),
        Err(Asked::Failed(why)) => Err(Fault::io(why)),
        Err(Asked::Cannot) => {
            let (mut found, mut unjudged) = (Vec::new(), Vec::new());
            for path in paths {
                match ask(ws, git, &[*path], cancel) {
                    Ok(mut some) => found.append(&mut some),
                    Err(Asked::Cannot) => unjudged.push((*path).to_string()),
                    Err(Asked::Cancelled) => return Err(cancelled()),
                    Err(Asked::Failed(why)) => return Err(Fault::io(why)),
                }
            }
            Ok((found, unjudged))
        }
    }
}

/// Looks at the words of `command` for a path of the workspace `ws` that is not sent. `Ok(None)` when every path it names is sent, or it
/// names none that exists. `Err` with `FaultKind::Io` when git could not be asked at all (the caller runs the check here and says so), and
/// with `FaultKind::Cancelled` on a cancel. Git is asked once, for all the paths together, with the cleared environment of every call this
/// crate makes; a path git cannot judge is a reason of its own for that path (`Why::Unjudged`), not a fault of the whole look.
pub fn look(command: &str, ws: &Path, git: &Path, cancel: &CancelToken) -> Outcome<Option<Unsent>> {
    look_with(command, ws, git, cancel, &[])
}

/// [`look`], where the exact paths in `also` (the repository's `send_also`) are not unsent for their name's sake: they are sent.
pub fn look_with(command: &str, ws: &Path, git: &Path, cancel: &CancelToken, also: &[String]) -> Outcome<Option<Unsent>> {
    let secret = |path: &str| {
        path_looks_secret(Path::new(path)) && (crate::send::path_secret_by_shape(Path::new(path)) || !also.iter().any(|allowed| Path::new(allowed).components().eq(Path::new(path).components())))
    };
    let ws_real = std::fs::canonicalize(ws).map_err(|e| Fault::io(format!("the workspace {} cannot be read: {e}", ws.display())))?;
    let prefixes = [ws.to_path_buf(), ws_real.clone()];
    let paths = candidates(command, ws, &prefixes);
    if paths.is_empty() {
        return Ok(None);
    }
    let probes: Vec<Probe> = paths.iter().map(|path| probe(&ws_real, path)).collect();
    // What git is asked about: the path itself unless a folder on its way is a link (git cannot see beyond one), and where a link leads.
    let mut to_ask: Vec<&str> = Vec::new();
    for (path, probe) in paths.iter().zip(&probes) {
        let own = (!probe.mid_link && !probe.outward).then_some(path.as_str());
        for asked in own.into_iter().chain(probe.resolved.as_deref()) {
            if !to_ask.contains(&asked) {
                to_ask.push(asked);
            }
        }
    }
    let (by_git, unjudged) = if to_ask.is_empty() { (Vec::new(), Vec::new()) } else { ignored(&ws_real, git, &to_ask, cancel)? };
    let is_ignored = |path: &str| by_git.iter().any(|found| Path::new(OsStr::from_bytes(found)).components().eq(Path::new(path).components()));
    for (path, probe) in paths.iter().zip(&probes) {
        let target = probe.resolved.as_deref();
        let why = if !probe.mid_link && !probe.outward && is_ignored(path) {
            Some(Why::Ignored)
        } else if secret(path) {
            Some(Why::Secret)
        } else if probe.outward || probe.hard {
            Some(Why::Link)
        } else if target.is_some_and(|target| is_ignored(target) || secret(target)) {
            Some(Why::LinkTarget)
        } else if unjudged.iter().any(|u| u == path) || target.is_some_and(|target| unjudged.iter().any(|u| u == target)) {
            Some(Why::Unjudged)
        } else {
            None
        };
        if let Some(why) = why {
            return Ok(Some(Unsent { path: path.clone(), why }));
        }
    }
    Ok(None)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).current_dir(dir).output().map(|o| o.status.success()).unwrap_or(false);
        assert!(ok, "git {args:?}");
    }

    /// A repository with `tracked.txt` tracked, `out/` ignored with a file in it, and a folder `src/`.
    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("crates/a/out")).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join(".gitignore"), "/crates/a/out\n.env.local\n").unwrap();
        std::fs::write(ws.join("tracked.txt"), "t\n").unwrap();
        std::fs::write(ws.join("src/lib.rs"), "fn a() {}\n").unwrap();
        std::fs::write(ws.join("crates/a/out/data.bin"), "d").unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "one"]);
        (dir, ws)
    }

    fn find(ws: &Path, command: &str) -> Option<Unsent> {
        look(command, ws, Path::new("git"), &CancelToken::new()).unwrap()
    }

    #[test]
    fn the_words_of_a_command_lose_their_quotes_and_split_at_operators() {
        assert_eq!(words("cargo test -p a 'b c' \"d e\" f\\ g"), ["cargo", "test", "-p", "a", "b c", "d e", "f g"]);
        assert_eq!(words("a;b&&c|d (e) >f 2>&1"), ["a", "b", "c", "d", "e", "f", "2", "1"]);
        assert_eq!(words("X=\"$PWD/a b\" run"), ["X=$PWD/a b", "run"]);
        assert_eq!(words("echo ''"), ["echo", ""], "an empty quoted word is a word");
        assert_eq!(words("echo 'unclosed more"), ["echo", "unclosed more"]);
        let none: [PathBuf; 0] = [];
        assert_eq!(relative("$PWD/a/b", &none).as_deref(), Some("a/b"));
        assert_eq!(relative("${PWD}/a/b/", &none).as_deref(), Some("a/b"));
        assert_eq!(relative("./a", &none).as_deref(), Some("a"));
        // W3: `.` and `..` parts that stay inside are worked out.
        assert_eq!(relative("sub/../crates/a/out/x", &none).as_deref(), Some("crates/a/out/x"));
        assert_eq!(relative("././crates/a/out/x", &none).as_deref(), Some("crates/a/out/x"));
        assert_eq!(relative("a/./b//c/../d", &none).as_deref(), Some("a/b/d"));
        for odd in ["/abs/path", "../up", "a/../../b", "$HOME/x", "a/*.rs", "~/x", ".", "./", "", "a{b}", "..", "a/.."] {
            assert_eq!(relative(odd, &none), None, "{odd}");
        }
        // W3: an absolute path under the workspace is the relative path it is.
        let prefixes = [PathBuf::from("/ws"), PathBuf::from("/private/ws")];
        assert_eq!(relative("/ws/crates/a/out/x", &prefixes).as_deref(), Some("crates/a/out/x"));
        assert_eq!(relative("/private/ws/a", &prefixes).as_deref(), Some("a"));
        assert_eq!(relative("/wsx/a", &prefixes), None, "a folder that only starts with the same letters");
        assert_eq!(relative("/ws", &prefixes), None);
        assert_eq!(relative("/elsewhere/a", &prefixes), None);
    }

    #[test]
    fn the_text_inside_a_substitution_is_found_also_inside_double_quotes_and_each_other() {
        assert_eq!(substitutions("echo $(a b)"), ["a b"]);
        assert_eq!(substitutions("test \"$(wc -c < crates/a/out/x)\" -gt 0"), ["wc -c < crates/a/out/x"]);
        assert_eq!(substitutions("x $(a $(b c) d) y"), ["a $(b c) d", "b c"]);
        assert_eq!(substitutions("x '$(not this)' y"), Vec::<String>::new(), "not inside single quotes");
        assert_eq!(substitutions("x $((1 + 2)) y"), Vec::<String>::new(), "arithmetic is not a command");
        assert_eq!(substitutions("x $(a \")\" b) y"), ["a \")\" b"], "a quoted ) does not close it");
        assert_eq!(substitutions("x $(unclosed"), Vec::<String>::new());
        assert_eq!(substitutions("x \\$(escaped) y"), Vec::<String>::new());
    }

    #[test]
    fn a_path_that_git_ignores_is_found_in_every_form_a_command_names_it() {
        let (_dir, ws) = repo();
        for command in [
            "cargo test $PWD/crates/a/out/data.bin",
            "cargo test ${PWD}/crates/a/out/data.bin",
            "cargo test ./crates/a/out/data.bin",
            "cargo test crates/a/out/data.bin",
            "cargo test \"$PWD/crates/a/out/data.bin\"",
            "cargo test '$PWD/crates/a/out/data.bin'",
            "cargo test \"crates/a/out/data.bin\"",
            "ROADS=$PWD/crates/a/out/data.bin cargo test",
            "ROADS=\"./crates/a/out/data.bin\" cargo test",
            "cargo test -- --x crates/a/out",
            "cargo test crates/a/out/",
            "grep x crates/a/out/data.bin | wc -l",
            // W3
            "cargo test -- --roads=crates/a/out/data.bin",
            "cargo test -- --roads=$PWD/crates/a/out/data.bin",
            "test \"$(wc -c < crates/a/out/data.bin)\" -gt 0",
            "echo $(cat crates/a/out/data.bin)",
            "cargo test sub/../crates/a/out/data.bin",
            "cargo test ././crates/a/out/data.bin",
            &format!("cargo test {}/crates/a/out/data.bin", ws.display()),
            &format!("cargo test {}/crates/a/out/data.bin", std::fs::canonicalize(&ws).unwrap().display()),
        ] {
            let found = find(&ws, command).unwrap_or_else(|| panic!("nothing found in: {command}"));
            assert_eq!(found.why, Why::Ignored, "{command}");
            assert!(found.path.starts_with("crates/a/out"), "{command}: {}", found.path);
        }
        let found = find(&ws, "cargo test $PWD/crates/a/out/data.bin").unwrap();
        assert_eq!(found.note("new", "nk-checks"), "check new names crates/a/out/data.bin, which is not sent to nk-checks (ignored by git): it ran here");
    }

    #[test]
    fn a_path_that_is_sent_or_that_names_nothing_or_that_is_absolute_elsewhere_is_let_through() {
        let (dir, ws) = repo();
        std::fs::write(ws.join("untracked.txt"), "u").unwrap();
        for command in [
            "cargo test tracked.txt",
            "cargo test $PWD/src/lib.rs",
            "cargo test src",
            "cargo test untracked.txt",
            "cargo test nothing/here.bin",
            "cargo test $PWD/crates/a/out/not-there.bin",
            "cargo test /abs/crates/a/out/data.bin",
            &format!("cargo test {}/crates/a/out/data.bin", dir.path().display()),
            "cargo test $PWD",
            "cargo test .",
            "cargo test -p demo-core b43_",
            "cargo test ../outside",
            "cargo test a/../../outside",
        ] {
            assert_eq!(find(&ws, command), None, "{command}");
        }
    }

    /// W4 of the review: a word where a program starts, and a bare word that names a folder, are not looked at; a bare word that names a file is.
    #[test]
    fn a_program_word_and_a_bare_word_that_names_a_folder_are_not_looked_at() {
        let (_dir, ws) = repo();
        std::fs::write(ws.join(".gitignore"), "/crates/a/out\n/build\n/out\n/gen.sh\n/notes.out\n").unwrap();
        std::fs::create_dir_all(ws.join("build")).unwrap();
        std::fs::create_dir_all(ws.join("out")).unwrap();
        std::fs::write(ws.join("build/x"), "x").unwrap();
        std::fs::write(ws.join("gen.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(ws.join("notes.out"), "n").unwrap();
        for command in ["cargo build", "npm run build", "xcodebuild -scheme A build", "cargo test -p x out", "cargo build --release && cargo test"] {
            assert_eq!(find(&ws, command), None, "a folder name as a bare word: {command}");
        }
        // A program word is not looked at, whatever it names; the same word as an argument is.
        assert_eq!(find(&ws, "gen.sh"), None, "the program word");
        assert_eq!(find(&ws, "A=1 timeout 5 gen.sh && echo done"), None);
        assert_eq!(find(&ws, "cat gen.sh").map(|u| (u.path, u.why)), Some(("gen.sh".into(), Why::Ignored)));
        // A bare word that names a file is still looked at, and a path with a `/` that names a folder too.
        assert_eq!(find(&ws, "cargo test notes.out").map(|u| u.why), Some(Why::Ignored));
        assert_eq!(find(&ws, "cargo test build/x").map(|u| u.why), Some(Why::Ignored));
        assert_eq!(find(&ws, "ls build/").map(|u| u.why), Some(Why::Ignored), "with a slash it names the folder as a path");
    }

    #[test]
    fn a_path_left_out_as_a_secret_or_as_a_link_is_named_with_its_own_reason() {
        let (_dir, ws) = repo();
        std::fs::write(ws.join("key.pem"), "k").unwrap();
        std::fs::create_dir_all(ws.join("secrets")).unwrap();
        std::fs::write(ws.join("secrets/notes.txt"), "n").unwrap();
        let outside = ws.parent().unwrap().join("outside.txt");
        std::fs::write(&outside, "o").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("out-link")).unwrap();
        std::os::unix::fs::symlink("src/lib.rs", ws.join("in-link")).unwrap();
        std::os::unix::fs::symlink("../ws/src/lib.rs", ws.join("up-and-back")).unwrap();
        std::fs::hard_link(ws.join("tracked.txt"), ws.join("hard.txt")).unwrap();
        assert_eq!(find(&ws, "cat key.pem").map(|u| (u.path, u.why)), Some(("key.pem".into(), Why::Secret)));
        assert_eq!(find(&ws, "cat $PWD/secrets/notes.txt").map(|u| u.why), Some(Why::Secret), "a folder named like a secret counts");
        assert_eq!(find(&ws, "cat ./out-link").map(|u| (u.path, u.why)), Some(("out-link".into(), Why::Link)));
        assert_eq!(find(&ws, "cat up-and-back").map(|u| u.why), Some(Why::Link), "one that climbs out and back in is not sent either");
        assert_eq!(find(&ws, "cat hard.txt").map(|u| u.why), Some(Why::Link), "a file with two hard links is not sent");
        assert_eq!(find(&ws, "cat in-link"), None, "a link that stays inside and leads to a path that is sent is sent");
        // The words of the reasons in the note.
        let note = find(&ws, "cat key.pem").unwrap().note("c", "m");
        assert!(note.ends_with("(left out as a secret): it ran here"), "{note}");
        let note = find(&ws, "cat out-link").unwrap().note("c", "m");
        assert!(note.ends_with("(a link that is not sent): it ran here"), "{note}");
    }

    /// W3 and W4 of the review: a link inside the workspace is judged by where it leads, and a path through a link is asked about git where it leads.
    #[test]
    fn a_link_that_is_sent_is_judged_by_where_it_leads_and_a_path_through_a_link_is_asked_about_there() {
        let (dir, ws) = repo();
        std::fs::create_dir_all(ws.join("site/docs")).unwrap();
        std::fs::write(ws.join("site/docs/a.md"), "a").unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "two"]);
        // `roads.bin` is sent as a link, and leads to an ignored file: the file is not there on the machine.
        std::os::unix::fs::symlink("crates/a/out/data.bin", ws.join("roads.bin")).unwrap();
        // `docs` is a link to a folder that is sent.
        std::os::unix::fs::symlink("site/docs", ws.join("docs")).unwrap();
        // `into-out` is a link to the folder that is ignored.
        std::os::unix::fs::symlink("crates/a/out", ws.join("into-out")).unwrap();
        let found = find(&ws, "cargo test roads.bin").unwrap();
        assert_eq!((found.path.as_str(), found.why), ("roads.bin", Why::LinkTarget));
        assert_eq!(found.note("c", "m"), "check c names roads.bin, which is not sent to m (a link to a path that is not sent): it ran here");
        assert_eq!(find(&ws, "cat docs/a.md"), None, "git is asked about site/docs/a.md, not about a path beyond a link, and it is sent");
        assert_eq!(find(&ws, "cat into-out/data.bin").map(|u| u.why), Some(Why::LinkTarget));
        // A path git cannot judge is a reason of its own for that path; the others are still looked at (a repository that is not one).
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("a.txt"), "a").unwrap();
        let said = look("cat a.txt", &plain, Path::new("git"), &CancelToken::new()).unwrap().unwrap();
        assert_eq!((said.path.as_str(), said.why), ("a.txt", Why::Unjudged));
        assert_eq!(said.note("c", "m"), "check c names a.txt, which is not sent to m (git could not say whether it is sent): it ran here");
    }

    #[test]
    fn git_is_asked_once_for_every_candidate_and_a_git_that_cannot_start_is_a_fault_of_the_look() {
        let (dir, ws) = repo();
        // No candidates: git is never started (a git that cannot start is not noticed).
        assert!(look("cargo test -p x", &ws, Path::new("/nonexistent/git"), &CancelToken::new()).unwrap().is_none());
        // A git that cannot be started is a fault of the look, as is one that exits with another code than 0, 1 or 128.
        let fault = look("cat tracked.txt", &ws, Path::new("/nonexistent/git"), &CancelToken::new()).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Io);
        assert!(fault.message.contains("git check-ignore"), "{}", fault.message);
        // One call for all of them: a stand-in git that counts its calls.
        let counter = dir.path().join("count.log");
        let fake = dir.path().join("git");
        std::fs::write(&fake, format!("#!/bin/sh\necho call >> {}\ncat > /dev/null\nexit 1\n", counter.display())).unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert!(look("cat tracked.txt src/lib.rs src .gitignore", &ws, &fake, &CancelToken::new()).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&counter).unwrap().lines().count(), 1, "one call for three paths");
        std::fs::write(&fake, "#!/bin/sh\ncat > /dev/null\necho 'fatal: odd' >&2\nexit 2\n").unwrap();
        let fault = look("cat tracked.txt", &ws, &fake, &CancelToken::new()).unwrap_err();
        assert!(fault.message.contains("git check-ignore failed (exit 2): fatal: odd"), "{}", fault.message);
    }
}
