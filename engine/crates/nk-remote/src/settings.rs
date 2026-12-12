//! The settings of remote checks: `remote.json` in `~/.alluka/engine/` (`NK_REMOTE_CONFIG` names another file).
//!
//! Remote checks are off unless this file says so: a missing file is "off", and with it off nothing here makes a call to
//! any tool. A file that says something this crate does not know, or a value out of range, is refused with the key
//! named, and nothing is guessed in its place: a person who wrote a setting meant it. The file lives outside every
//! repository on purpose: a worker can write inside a repository, and a worker must never be able to choose what leaves
//! this Mac.

use nk_core::{Fault, Outcome};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The name of the settings file.
pub const FILE: &str = "remote.json";
/// The variable that names another settings file (for tests, and for a second machine setup).
pub const CONFIG_VAR: &str = "NK_REMOTE_CONFIG";
/// The words of a command that keep a check on this Mac, whatever a repository's own list says. The first five are the
/// brief's; the last two name the variables the engine gives a check about the commit it started from, which are not sent
/// to the machine (it has no `.git`), so a command that reads them can only be run here.
pub const BUILT_IN_NEVER: [&str; 7] = ["xcodebuild", "xcodegen", "xcrun", "git ", "nk ", "NK_BASE", "NK_PHASE_BASE"];

/// One repository whose checks may go to the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoRule {
    /// The repository as the run was started for it (an absolute path).
    pub repo: PathBuf,
    /// A check is sent only when its command holds at least one of these texts.
    pub send_when: Vec<String>,
    /// A check is never sent when its command holds one of these (or one of [`BUILT_IN_NEVER`]).
    pub never_when: Vec<String>,
    /// Files outside the repository (absolute paths) that a check needs, sent once and again when they change.
    pub extra_files: Vec<PathBuf>,
    /// Shell commands run once on a machine before its first check, and again on a new machine or when they change.
    pub setup: Vec<String>,
    /// Variables the command sees on the machine, besides the machine's own and `NK_CHECK=1`.
    pub env: Vec<(String, String)>,
    /// Whether a check that fails on the machine is run here too, and the result here is the one that counts.
    pub confirm_fail_here: bool,
    /// Exact paths of the repository (relative, no patterns) that are sent although their name looks like a secret's. Each is tracked by
    /// git in the repository when the settings are read.
    pub send_also: Vec<String>,
    /// Why this repository's rule is refused: a `send_also` path that git does not track, or that is secret by
    /// its shape. A refused rule sends nothing (its checks run here) and the rest of `remote.json` stands; `nk remote status` and
    /// `nk serve check` say why. `send_also` is empty then.
    pub refused: Option<String>,
}

impl RepoRule {
    /// Whether a check with this command goes to the machine: the rule is not refused, it holds a `send_when` text and no `never_when` text.
    pub fn chooses(&self, command: &str) -> bool {
        self.refused.is_none()
            && self.send_when.iter().any(|text| command.contains(text.as_str()))
            && !BUILT_IN_NEVER.iter().any(|text| holds_built_in(command, text))
            && !self.never_when.iter().any(|text| command.contains(text.as_str()))
    }
}

/// Whether `command` holds the built-in text `text`. The names of programs (`git `, `nk `, `xcodebuild`, `xcodegen`, `xcrun`) count only where a
/// word starts: at the start of the command or after a space or one of `;|&(`.
/// The two variables (`NK_BASE`, `NK_PHASE_BASE`) count anywhere.
fn holds_built_in(command: &str, text: &str) -> bool {
    if text.starts_with("NK_") {
        return command.contains(text);
    }
    command.match_indices(text).any(|(at, _)| command[..at].chars().next_back().is_none_or(|before| before.is_whitespace() || matches!(before, ';' | '|' | '&' | '(')))
}

/// What `remote.json` says.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteSettings {
    /// The `colab` tool (an absolute path).
    pub program: PathBuf,
    /// The session's name on the other side.
    pub machine: String,
    /// Whether the machine is made with the larger memory.
    pub high_mem: bool,
    /// The folder on the machine that holds everything nk puts there.
    pub remote_root: String,
    /// How long the machine may sit unused before the loop stops it, in minutes (5 to 240).
    pub idle_stop_minutes: u64,
    /// A machine is made only when the balance is at least this many compute units.
    pub min_balance_units: f64,
    /// How many checks may be on the machine at the same moment, each in a slot of its own: 1 to 4, and 1 (the old way, one
    /// check at a time) when the file does not say.
    pub checks_at_once: u32,
    /// The largest part of an upload, in MiB: a larger file is split and each part goes as a call of its own, so that the other slot gets a
    /// turn at the tool between parts (1 to 48, 16 when the file does not say).
    pub part_mb: u64,
    /// The repositories whose checks may go.
    pub repositories: Vec<RepoRule>,
    /// The file these settings were read from.
    pub source: PathBuf,
}

/// The shortest and the longest `idle_stop_minutes`.
pub const IDLE_RANGE: (u64, u64) = (5, 240);

/// The fewest and the most `checks_at_once`.
pub const AT_ONCE_RANGE: (u64, u64) = (1, 4);

/// The smallest and the largest `part_mb`.
pub const PART_RANGE: (u64, u64) = (1, 48);

impl RemoteSettings {
    /// The rule for the repository whose real path is `repo`, when it is listed. Both sides are compared as real paths.
    pub fn rule_for(&self, repo: &Path) -> Option<&RepoRule> {
        let wanted = real(repo);
        self.repositories.iter().find(|rule| real(&rule.repo) == wanted)
    }

    /// Where nk keeps what it knows about the machine: `remote/` beside the settings file.
    pub fn state_dir(&self) -> PathBuf {
        self.source.parent().map_or_else(|| PathBuf::from("remote"), |dir| dir.join("remote"))
    }

    /// Reads the settings from the file `get` says: `NK_REMOTE_CONFIG`, else `~/.alluka/engine/remote.json`. `Ok(None)`
    /// when there is no such file: remote checks are off. A file that is there and wrong is a fault that names the key.
    pub fn load(get: &dyn Fn(&str) -> Option<String>) -> Outcome<Option<RemoteSettings>> {
        let given = get(CONFIG_VAR).filter(|value| !value.is_empty());
        let path = match (given, get("HOME").filter(|home| !home.is_empty())) {
            (Some(path), _) => PathBuf::from(path),
            (None, Some(home)) => Path::new(&home).join(".alluka").join("engine").join(FILE),
            (None, None) => return Ok(None),
        };
        let shown = path.display().to_string();
        let kind = match std::fs::symlink_metadata(&path) {
            Ok(kind) => kind,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Fault::io(format!("cannot read {shown}: {e}"))),
        };
        if !kind.is_file() {
            return Err(Fault::invalid(format!("{shown} is not an ordinary file (it is a link, a pipe or a folder): remote settings are not read from it")));
        }
        let text = std::fs::read_to_string(&path).map_err(|e| Fault::io(format!("cannot read {shown}: {e}")))?;
        Self::parse(&text, &path).map(Some)
    }

    /// Reads settings from `text`; `source` is the file it came from.
    pub fn parse(text: &str, source: &Path) -> Outcome<RemoteSettings> {
        let shown = source.display().to_string();
        let value: Value = serde_json::from_str(text).map_err(|e| Fault::invalid(format!("{shown} is not valid JSON: {e}")))?;
        let Value::Object(map) = value else {
            return Err(Fault::invalid(format!("{shown} must be a JSON object, like {{\"program\": \"/path/to/colab\"}}")));
        };
        let known = ["program", "machine", "high_mem", "remote_root", "idle_stop_minutes", "min_balance_units", "checks_at_once", "part_mb", "repositories"];
        refuse_unknown(&shown, &map, &known)?;
        let program = match map.get("program") {
            Some(Value::String(path)) if Path::new(path).is_absolute() => PathBuf::from(path),
            Some(other) => return Err(Fault::invalid(format!("{shown}: `program` must be an absolute path to the colab tool, not {other}"))),
            None => return Err(Fault::invalid(format!("{shown}: `program` is required: the absolute path of the colab tool"))),
        };
        let machine = match map.get("machine") {
            None => "nk-checks".to_string(),
            Some(Value::String(name)) if is_name(name) => name.clone(),
            Some(other) => {
                return Err(Fault::invalid(format!("{shown}: `machine` must be a session name of letters, digits, `-` and `_` (up to 40), not {other}")));
            }
        };
        let high_mem = flag(&shown, &map, "high_mem", true)?;
        let remote_root = match map.get("remote_root") {
            None => "/content/nk".to_string(),
            Some(Value::String(path)) if is_remote_path(path) => path.trim_end_matches('/').to_string(),
            Some(other) => {
                return Err(Fault::invalid(format!(
                    "{shown}: `remote_root` must be an absolute folder on the machine made of letters, digits, `.`, `-`, `_` and `/` (not `/` itself, no `..`), not {other}"
                )));
            }
        };
        let idle_stop_minutes = match map.get("idle_stop_minutes") {
            None => 20,
            Some(value) => match value.as_u64() {
                Some(n) if (IDLE_RANGE.0..=IDLE_RANGE.1).contains(&n) => n,
                _ => return Err(Fault::invalid(format!("{shown}: `idle_stop_minutes` must be a whole number from {} to {}, not {value}", IDLE_RANGE.0, IDLE_RANGE.1))),
            },
        };
        let min_balance_units = match map.get("min_balance_units") {
            None => 20.0,
            Some(value) => match value.as_f64() {
                Some(n) if n.is_finite() && (0.0..=100_000.0).contains(&n) => n,
                _ => return Err(Fault::invalid(format!("{shown}: `min_balance_units` must be a number from 0 to 100000, not {value}"))),
            },
        };
        // Written the way `idle_stop_minutes` is. A text (`"2"`) or a fraction (`1.5`) is no whole number and is refused with 0 and 5.
        let checks_at_once = match map.get("checks_at_once") {
            None => 1,
            Some(value) => match value.as_u64() {
                Some(n) if (AT_ONCE_RANGE.0..=AT_ONCE_RANGE.1).contains(&n) => n as u32,
                _ => return Err(Fault::invalid(format!("{shown}: `checks_at_once` must be a whole number from {} to {}, not {value}", AT_ONCE_RANGE.0, AT_ONCE_RANGE.1))),
            },
        };
        let part_mb = match map.get("part_mb") {
            None => 16,
            Some(value) => match value.as_u64() {
                Some(n) if (PART_RANGE.0..=PART_RANGE.1).contains(&n) => n,
                _ => return Err(Fault::invalid(format!("{shown}: `part_mb` must be a whole number from {} to {}, not {value}", PART_RANGE.0, PART_RANGE.1))),
            },
        };
        let mut repositories = Vec::new();
        match map.get("repositories") {
            None => {}
            Some(Value::Array(items)) => {
                for (n, item) in items.iter().enumerate() {
                    let rule = parse_rule(&shown, n, item)?;
                    if repositories.iter().any(|seen: &RepoRule| seen.repo == rule.repo) {
                        return Err(Fault::invalid(format!("{shown}: `repositories` lists {} twice", rule.repo.display())));
                    }
                    repositories.push(rule);
                }
            }
            Some(other) => return Err(Fault::invalid(format!("{shown}: `repositories` must be a list, not {other}"))),
        }
        Ok(RemoteSettings { program, machine, high_mem, remote_root, idle_stop_minutes, min_balance_units, checks_at_once, part_mb, repositories, source: source.to_path_buf() })
    }
}

fn parse_rule(shown: &str, n: usize, item: &Value) -> Outcome<RepoRule> {
    let at = format!("{shown}: `repositories`[{n}]");
    let Value::Object(map) = item else {
        return Err(Fault::invalid(format!("{at} must be an object with `repo` and `send_when`, not {item}")));
    };
    refuse_unknown(&at, map, &["repo", "send_when", "never_when", "extra_files", "setup", "env", "confirm_fail_here", "send_also"])?;
    let repo = match map.get("repo") {
        Some(Value::String(path)) if Path::new(path).is_absolute() => PathBuf::from(path),
        Some(other) => return Err(Fault::invalid(format!("{at}: `repo` must be an absolute path, not {other}"))),
        None => return Err(Fault::invalid(format!("{at}: `repo` is required: the absolute path of the repository"))),
    };
    let send_when = texts(&at, map, "send_when")?;
    if send_when.is_empty() {
        return Err(Fault::invalid(format!("{at}: `send_when` is required and must not be empty: the texts a command holds when it may go to the machine")));
    }
    let never_when = texts(&at, map, "never_when")?;
    let extra_files = texts(&at, map, "extra_files")?
        .into_iter()
        .map(|path| {
            if Path::new(&path).components().any(|part| matches!(part, std::path::Component::ParentDir)) {
                // The machine's copy lives under `remote_root` at the same path: a `..` would leave it.
                Err(Fault::invalid(format!("{at}: `extra_files` must not hold `..`, as in `{path}`")))
            } else if Path::new(&path).is_absolute() {
                Ok(PathBuf::from(path))
            } else {
                Err(Fault::invalid(format!("{at}: `extra_files` must hold absolute paths, not `{path}`")))
            }
        })
        .collect::<Outcome<Vec<_>>>()?;
    let setup = texts(&at, map, "setup")?;
    let env = match map.get("env") {
        None => Vec::new(),
        Some(Value::Object(vars)) => {
            let mut out = Vec::new();
            for (name, value) in vars {
                let valid = !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                match value {
                    Value::String(text) if valid => out.push((name.clone(), text.clone())),
                    _ => return Err(Fault::invalid(format!("{at}: `env` must map variable names (letters, digits, `_`) to text, not `{name}`: {value}"))),
                }
            }
            out
        }
        Some(other) => return Err(Fault::invalid(format!("{at}: `env` must be an object of names and values, not {other}"))),
    };
    let confirm_fail_here = flag(&at, map, "confirm_fail_here", true)?;
    let mut send_also = texts(&at, map, "send_also")?;
    check_send_also_shape(&at, &send_also)?;
    // A path that git does not track, or that is secret by its shape, refuses this repository's rule only: its checks run here and
    // every other repository still goes to the machine.
    let refused = check_send_also(&at, &repo, &send_also).err().map(|fault| fault.message);
    if refused.is_some() {
        send_also.clear();
    }
    Ok(RepoRule { repo, send_when, never_when, extra_files, setup, env, confirm_fail_here, send_also, refused })
}

/// `send_also` holds exact relative paths: a path with a pattern, a `..`, an absolute path or `.git` is a mistake in the file, refused
/// with its name (the whole file, like any other key that is wrong).
fn check_send_also_shape(at: &str, paths: &[String]) -> Outcome<()> {
    for path in paths {
        let plain = !path.starts_with('/') && !path.ends_with('/') && !path.contains(['*', '?', '[', '\\', '\0', '\n']) && path.split('/').all(|part| !part.is_empty() && part != "." && part != ".." && part != ".git");
        if !plain {
            return Err(Fault::invalid(format!("{at}: `send_also` must hold exact relative paths of files (no patterns, no `..`, no `.git`), not `{path}`")));
        }
    }
    Ok(())
}

/// Each `send_also` path is tracked by git in the repository (asked with the pinned git, the paths taken literally) and none is secret
/// by its shape (`.env.production`, `deploy.pem`, `id_rsa`: only the words `secret` and `credential` in a name may be lifted). The fault
/// names the path; the caller refuses the repository's rule with it.
fn check_send_also(at: &str, repo: &Path, paths: &[String]) -> Outcome<()> {
    if paths.is_empty() {
        return Ok(());
    }
    if let Some(path) = paths.iter().find(|path| crate::send::path_secret_by_shape(Path::new(path.as_str()))) {
        return Err(Fault::invalid(format!(
            "{at}: `send_also` names `{path}`, whose name is a secret's by its shape (`.env*`, `.netrc`, `.npmrc`, `.pypirc`, `id_*` keys, `.pem` `.p8` `.p12` `.key` `.mobileprovision`): send_also may only lift names that hold the word `secret` or `credential`; this repository's checks run here"
        )));
    }
    let tracked = crate::send::tracked_of(repo, Path::new("git"), paths, &nk_core::CancelToken::new())
        .map_err(|fault| Fault::invalid(format!("{at}: `send_also` could not be checked against git in {}: {}; this repository's checks run here", repo.display(), fault.message)))?;
    match paths.iter().find(|path| !tracked.contains(path.as_bytes())) {
        Some(path) => Err(Fault::invalid(format!("{at}: `send_also` names `{path}`, which git does not track in {}: only a file git tracks can be allowed; this repository's checks run here", repo.display()))),
        None => Ok(()),
    }
}

/// A list of non-empty texts under `key`; a missing key is an empty list.
fn texts(at: &str, map: &Map<String, Value>, key: &str) -> Outcome<Vec<String>> {
    match map.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) if !text.is_empty() => Ok(text.clone()),
                other => Err(Fault::invalid(format!("{at}: `{key}` must be a list of non-empty texts, not {other}"))),
            })
            .collect(),
        Some(other) => Err(Fault::invalid(format!("{at}: `{key}` must be a list of texts, not {other}"))),
    }
}

fn flag(at: &str, map: &Map<String, Value>, key: &str, default: bool) -> Outcome<bool> {
    match map.get(key) {
        None => Ok(default),
        Some(Value::Bool(on)) => Ok(*on),
        Some(other) => Err(Fault::invalid(format!("{at}: `{key}` must be true or false, not {other}"))),
    }
}

fn refuse_unknown(at: &str, map: &Map<String, Value>, known: &[&str]) -> Outcome<()> {
    match map.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(Fault::invalid(format!("{at}: unknown key `{key}` (known: {})", known.join(", ")))),
        None => Ok(()),
    }
}

fn is_name(text: &str) -> bool {
    !text.is_empty() && text.len() <= 40 && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A folder on the machine: absolute, made of safe characters, and not the root. It goes on the tool's command line.
fn is_remote_path(text: &str) -> bool {
    let trimmed = text.trim_end_matches('/');
    text.starts_with('/')
        && !trimmed.is_empty()
        && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/'))
        && !trimmed.split('/').any(|part| part == "..")
}

/// A path as its real path when that can be had, else as it is.
pub fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The command of a check that is `bash -o pipefail -c <command>` (the only shape that is sent), else `None`.
pub fn command_of(argv: &[String]) -> Option<&str> {
    match argv {
        [bash, o, pipefail, c, command] if bash == "bash" && o == "-o" && pipefail == "pipefail" && c == "-c" => Some(command.as_str()),
        _ => None,
    }
}

/// A short, stable name for a repository's folder on the machine: its folder name and eight hex digits of its path.
pub fn repo_key(repo: &Path) -> String {
    let name: String = repo
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into())
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect();
    format!("{}-{:08x}", name.trim_start_matches('.'), fnv(repo.to_string_lossy().as_bytes()) as u32)
}

/// FNV-1a over bytes: a small stable hash for names and records (not for anything secret).
pub fn fnv(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Outcome<RemoteSettings> {
        RemoteSettings::parse(text, Path::new("/x/remote.json"))
    }

    fn message(text: &str) -> String {
        parse(text).err().map(|f| f.message).unwrap_or_default()
    }

    const MIN: &str = r#"{"program": "/bin/colab", "repositories": [{"repo": "/r/demo", "send_when": ["cargo test"]}]}"#;

    #[test]
    fn a_file_with_only_a_program_has_the_defaults_and_a_rule_with_only_what_is_required_keeps_the_rest() {
        let settings = parse(MIN).unwrap();
        assert_eq!(settings.machine, "nk-checks");
        assert!(settings.high_mem);
        assert_eq!(settings.remote_root, "/content/nk");
        assert_eq!((settings.idle_stop_minutes, settings.min_balance_units), (20, 20.0));
        let rule = &settings.repositories[0];
        assert!(rule.confirm_fail_here && rule.never_when.is_empty() && rule.extra_files.is_empty() && rule.setup.is_empty() && rule.env.is_empty());
        assert_eq!(settings.state_dir(), PathBuf::from("/x/remote"), "the state is kept beside the file");
    }

    #[test]
    fn each_bad_setting_is_refused_by_name() {
        for (text, name) in [
            (r#"{"program": "/bin/colab", "idle": 1}"#, "idle"),
            (r#"{"program": "colab"}"#, "program"),
            (r#"{}"#, "program"),
            (r#"{"program": "/bin/colab", "idle_stop_minutes": 4}"#, "idle_stop_minutes"),
            (r#"{"program": "/bin/colab", "idle_stop_minutes": 241}"#, "idle_stop_minutes"),
            (r#"{"program": "/bin/colab", "machine": "a b"}"#, "machine"),
            (r#"{"program": "/bin/colab", "remote_root": "content/nk"}"#, "remote_root"),
            (r#"{"program": "/bin/colab", "remote_root": "/content/../x"}"#, "remote_root"),
            (r#"{"program": "/bin/colab", "remote_root": "/"}"#, "remote_root"),
            (r#"{"program": "/bin/colab", "high_mem": "yes"}"#, "high_mem"),
            (r#"{"program": "/bin/colab", "min_balance_units": -1}"#, "min_balance_units"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "demo", "send_when": ["x"]}]}"#, "repo"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "/a", "send_when": []}]}"#, "send_when"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "/a"}]}"#, "send_when"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "/a", "send_when": ["x"], "sent_when": []}]}"#, "sent_when"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "/a", "send_when": ["x"], "extra_files": ["rel"]}]}"#, "extra_files"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "/a", "send_when": ["x"], "extra_files": ["/data/../../etc/passwd"]}]}"#, "extra_files"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "/a", "send_when": ["x"], "env": {"1A": "b"}}]}"#, "env"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "/a", "send_when": ["x"], "confirm_fail_here": 1}]}"#, "confirm_fail_here"),
            (r#"{"program": "/bin/colab", "repositories": [{"repo": "/a", "send_when": ["x"]}, {"repo": "/a", "send_when": ["y"]}]}"#, "repositories"),
        ] {
            let said = message(text);
            assert!(said.contains(&format!("`{name}`")), "{text}: {said}");
        }
        assert_eq!(parse(r#"{"program": "/bin/colab", "idle_stop_minutes": 5}"#).unwrap().idle_stop_minutes, 5);
        assert_eq!(parse(r#"{"program": "/bin/colab", "idle_stop_minutes": 240}"#).unwrap().idle_stop_minutes, 240);
        assert!(message("[1]").contains("JSON object") && message("nope").contains("not valid JSON"));
    }

    #[test]
    fn a_check_goes_only_when_it_holds_a_send_text_and_no_never_text_and_the_built_in_never_texts_always_count() {
        let rule = parse(r#"{"program": "/bin/colab", "repositories": [{"repo": "/r", "send_when": ["cargo test", "cargo clippy"], "never_when": ["--ignored"]}]}"#).unwrap().repositories[0].clone();
        assert!(rule.chooses("cargo test -p demo-core b36d_"));
        assert!(rule.chooses("cd x && cargo clippy -p a"));
        assert!(!rule.chooses("make"), "no send text");
        assert!(!rule.chooses("cargo test -- --ignored"), "a never text of the repository");
        for never in ["cargo test && xcodebuild test", "cargo test; xcodegen", "xcrun simctl; cargo test", "cargo test && git diff --stat", "cargo test && nk check x", "cargo test $NK_BASE", "cargo test $NK_PHASE_BASE"] {
            assert!(!rule.chooses(never), "{never}");
        }
        assert!(rule.chooses("cargo test --digit"), "`git ` needs its space: `--digit` holds no `git `");
    }

    #[test]
    fn only_the_bash_pipefail_shape_of_a_command_is_sent_and_a_key_is_the_folder_name_and_a_hash_of_its_path() {
        let argv: Vec<String> = ["bash", "-o", "pipefail", "-c", "cargo test"].iter().map(|s| s.to_string()).collect();
        assert_eq!(command_of(&argv), Some("cargo test"));
        let other: Vec<String> = ["sh", "-c", "cargo test"].iter().map(|s| s.to_string()).collect();
        assert_eq!(command_of(&other), None);
        let key = repo_key(Path::new("/Users/example/dev/demo"));
        assert!(key.starts_with("demo-") && key.len() == "demo-".len() + 8, "{key}");
        assert_ne!(key, repo_key(Path::new("/Users/example/other/demo")), "the same folder name in another place is another key");
        assert_eq!(key, repo_key(Path::new("/Users/example/dev/demo")));
    }

    #[test]
    fn no_file_is_off_and_a_file_that_is_not_ordinary_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("remote.json");
        let get = |name: &str| (name == CONFIG_VAR).then(|| missing.display().to_string());
        assert_eq!(RemoteSettings::load(&get).unwrap(), None, "no file: off");
        assert_eq!(RemoteSettings::load(&|_| None).unwrap(), None, "no HOME and no variable: off");
        let target = dir.path().join("elsewhere.json");
        std::fs::write(&target, MIN).unwrap();
        std::os::unix::fs::symlink(&target, &missing).unwrap();
        let said = RemoteSettings::load(&get).err().map(|f| f.message).unwrap_or_default();
        assert!(said.contains("not an ordinary file"), "{said}");
        std::fs::remove_file(&missing).unwrap();
        std::fs::write(&missing, MIN).unwrap();
        assert!(RemoteSettings::load(&get).unwrap().is_some());
    }

    #[test]
    fn a_listed_repository_is_found_by_its_real_path() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("demo");
        std::fs::create_dir(&repo).unwrap();
        let link = dir.path().join("demo-link");
        std::os::unix::fs::symlink(&repo, &link).unwrap();
        let text = format!(r#"{{"program": "/bin/colab", "repositories": [{{"repo": "{}", "send_when": ["x"]}}]}}"#, link.display());
        let settings = parse(&text).unwrap();
        assert!(settings.rule_for(&repo).is_some(), "the listed path is a link to the folder the run was started for: they are the same folder");
        assert!(settings.rule_for(dir.path()).is_none());
    }
}
