//! `nk brief`: what a session is told when it starts, without the Go program.
//!
//! A start hook runs it. It reads what Claude Code or Codex gives a hook on standard input
//! (one JSON object, the folder is `cwd`), asks five sections at the same time, and prints
//! what answered before one deadline as `## Operational Pre-flight` with one `### <title>` part
//! per section. It reads every store and writes nothing to one, and it writes one thing of its
//! own: its audit line. It must never make a session's start fail or wait, so every error ends
//! in the audit line and the exit status is 0, even for a flag it does not know, and what it
//! writes to (standard output, the audit file) cannot hold it for long either.
//!
//! The sections, in the order they print: [`runs`] (the engine's own runs), the failed scheduled
//! jobs of both schedulers ([`sched`], over Go's table in [`stores`]) and the tracker's open
//! issues ([`stores`]), today's note ([`notes`]) and one
//! line about `kb` ([`kb`]). [`gather`] asks them at the same time under the deadline and
//! puts the answers together. [`text`] makes what a store says safe to print as data.

mod gather;
mod kb;
mod notes;
mod runs;
mod sched;
#[cfg(test)]
mod sched_tests;
mod stores;
mod text;

use crate::places::expand_tilde;
use gather::{Done, Job, State, gather, render, wait_for_programs};
pub(crate) use gather::{TIMED_OUT, run_program, run_program_status};
use nk_core::now_ms;
use serde_json::{Value, json};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use text::clean;

/// Looks up an environment variable; an empty value counts as unset.
pub(crate) type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The longest the brief may be, in bytes, unless `--max-bytes` says otherwise.
const DEFAULT_MAX_BYTES: usize = 6144;
/// How long the whole brief may take, unless `--deadline-ms` says otherwise.
const DEFAULT_DEADLINE_MS: u64 = 800;
/// The longest deadline `--deadline-ms` may ask for.
const MAX_DEADLINE_MS: u64 = 5000;
/// The most of the hook's standard input that is read.
const STDIN_CAP: u64 = 64 * 1024;
/// How long to wait, after the brief is printed, for standard input that has not arrived yet.
const STDIN_GRACE: Duration = Duration::from_millis(50);
/// The most the program waits for its standard output to take the brief.
const STDOUT_WAIT: Duration = Duration::from_millis(300);
/// The most the program waits for the audit line to be written.
const AUDIT_WAIT: Duration = Duration::from_millis(100);
/// The most the program waits, after printing, for the programs it started to be ended.
const CLEANUP_WAIT: Duration = Duration::from_millis(500);
/// The one name the audit file may have, in whatever folder.
const AUDIT_NAME: &str = "nk-brief.jsonl";
/// The audit file is renamed to `<name>.1` when it is over this size.
const AUDIT_LIMIT_BYTES: u64 = 5 * 1024 * 1024;
/// How much of a flag's value is recorded when it could not be read.
const VALUE_IN_AUDIT: usize = 40;
/// The flags that name a place for the other `nk` commands. `nk brief` takes `--runs-dir` and
/// ignores the rest.
const PLACE_FLAGS: [&str; 5] = ["--runs-dir", "--worktrees-dir", "--personas-dir", "--skills-dir", "--prices"];

/// What every section is given.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub env: Env,
    /// The time the brief started, in milliseconds since the epoch.
    pub now_ms: u64,
    /// When the whole brief is due. A section that waits on a program stops waiting then.
    pub deadline: Instant,
    /// The engine's runs folder, when it could be settled.
    pub runs_dir: Option<PathBuf>,
    /// The `sqlite3` program (`NK_SQLITE_BIN`).
    pub sqlite: PathBuf,
    /// What sections know and the brief does not print (a program's own error, a path), as
    /// (section, one line). It goes to the audit record only. Every copy of the context shares it.
    pub details: Arc<Mutex<Vec<(String, String)>>>,
}

impl Ctx {
    /// Writes down `text` for the audit record of `section`, made one line of 200 characters at most
    /// by the same rule as every other text from a store or a program ([`clean`]).
    pub(crate) fn detail(&self, section: &str, text: &str) {
        if let Ok(mut details) = self.details.lock() {
            details.push((section.to_string(), clean(text, 200)));
        }
    }
    pub(crate) fn var(&self, name: &str) -> Option<String> {
        (self.env)(name)
    }
    /// The person's home folder, when `HOME` is set.
    pub(crate) fn home(&self) -> Option<PathBuf> {
        self.var("HOME").map(PathBuf::from)
    }
    /// The folder the other Nanika stores live in: `ALLUKA_HOME`, else `~/.alluka`.
    pub(crate) fn alluka_home(&self) -> Option<PathBuf> {
        self.var("ALLUKA_HOME").map(PathBuf::from).or_else(|| self.home().map(|h| h.join(".alluka")))
    }
}

/// One part of the brief: its name (what `--sections` takes), its title and how to read it.
/// A section answers with its text (empty when there is nothing to say) or with what went wrong.
struct Section {
    name: &'static str,
    title: &'static str,
    read: fn(&Ctx) -> Result<String, String>,
}

/// Every section, in the order they print.
const SECTIONS: [Section; 5] = [
    Section { name: "runs", title: "Runs", read: runs::section },
    Section { name: "scheduler", title: "Scheduled jobs that failed", read: sched::scheduler },
    Section { name: "tracker", title: "Open P0/P1 issues", read: stores::tracker },
    Section { name: "notes", title: "Today's note", read: notes::section },
    Section { name: "kb", title: "Knowledge search", read: kb::section },
];

/// What `nk brief` was asked for. Parsing never fails: what cannot be understood is kept in
/// `problems` (a value cut to its first 40 characters), and the audit line carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BriefArgs {
    /// The sections asked for; `None` means all of them.
    pub sections: Option<Vec<String>>,
    /// The most bytes to print. 0 means no limit.
    pub max_bytes: usize,
    pub deadline_ms: u64,
    pub runs_dir: Option<PathBuf>,
    pub problems: Vec<String>,
}

/// The arguments after the word `brief`, when `args` is `nk brief ...`. The place flags may come
/// before the command, as for every `nk` command. `None` for any other command.
pub(crate) fn after_command_word(args: &[String]) -> Option<&[String]> {
    let mut i = 0;
    while let Some(raw) = args.get(i) {
        i += 1;
        if let Some(flag) = raw.strip_prefix("--") {
            if PLACE_FLAGS.contains(&raw.as_str()) && !flag.contains('=') {
                i += 1;
            }
        } else if !raw.starts_with('-') {
            return (raw == "brief").then(|| &args[i..]);
        }
    }
    None
}

/// A value from the command line as the audit line records it: one line, 40 characters at most.
fn short(value: &str) -> String {
    clean(value, VALUE_IN_AUDIT)
}

/// Reads the whole command line of `nk brief`: the word `brief` itself, the place flags that may
/// come before it, and its own flags. A flag it does not know, a stray word, a value that is not
/// a number: each is noted and the default is used. A deadline over 5000 ms is taken as 5000.
pub(crate) fn parse(args: &[String]) -> BriefArgs {
    let mut parsed = BriefArgs { sections: None, max_bytes: DEFAULT_MAX_BYTES, deadline_ms: DEFAULT_DEADLINE_MS, runs_dir: None, problems: Vec::new() };
    let mut seen_command = false;
    let mut i = 0;
    while let Some(raw) = args.get(i) {
        i += 1;
        if !raw.starts_with("--") {
            if !seen_command && raw == "brief" {
                seen_command = true;
            } else {
                parsed.problems.push(format!("ignored `{}`", short(raw)));
            }
            continue;
        }
        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (raw.as_str(), None),
        };
        let takes_value = matches!(flag, "--sections" | "--max-bytes" | "--deadline-ms") || PLACE_FLAGS.contains(&flag);
        if !takes_value {
            parsed.problems.push(format!("unknown flag {}", short(flag)));
            continue;
        }
        let value = match inline {
            Some(value) => value,
            None => match args.get(i) {
                Some(next) => {
                    i += 1;
                    next.clone()
                }
                None => {
                    parsed.problems.push(format!("{flag} needs a value"));
                    continue;
                }
            },
        };
        match flag {
            "--sections" => {
                let mut wanted = Vec::new();
                for name in value.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                    if SECTIONS.iter().any(|s| s.name == name) {
                        wanted.push(name.to_string());
                    } else {
                        parsed.problems.push(format!("unknown section `{}`", short(name)));
                    }
                }
                parsed.sections = Some(wanted);
            }
            "--max-bytes" => match value.trim().parse::<usize>() {
                Ok(n) => parsed.max_bytes = n,
                Err(_) => parsed.problems.push(format!("--max-bytes: not a whole number: `{}`", short(&value))),
            },
            "--deadline-ms" => match value.trim().parse::<u64>() {
                Ok(n) if n > MAX_DEADLINE_MS => {
                    parsed.deadline_ms = MAX_DEADLINE_MS;
                    parsed.problems.push(format!("--deadline-ms {n} is over {MAX_DEADLINE_MS}: {MAX_DEADLINE_MS} was used"));
                }
                Ok(n) if n > 0 => parsed.deadline_ms = n,
                _ => parsed.problems.push(format!("--deadline-ms: not a positive whole number: `{}`", short(&value))),
            },
            "--runs-dir" => parsed.runs_dir = Some(PathBuf::from(value)),
            _ => {}
        }
    }
    parsed
}

/// What the start hook said on standard input, as far as the audit line wants it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct HookInput {
    /// `none` (nothing was there, or a terminal), `json`, `not_json` or `not_read` (it did not
    /// arrive in time).
    kind: &'static str,
    folder: Option<String>,
    source: Option<String>,
}

fn read_hook_input(text: &str) -> HookInput {
    if text.trim().is_empty() {
        return HookInput { kind: "none", ..HookInput::default() };
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(fields)) => {
            let get = |key: &str| fields.get(key).and_then(Value::as_str).map(str::to_string);
            HookInput { kind: "json", folder: get("cwd"), source: get("source") }
        }
        Ok(_) | Err(_) => HookInput { kind: "not_json", ..HookInput::default() },
    }
}

/// Starts reading the hook's standard input on its own thread, so that an input that never ends
/// can cost nothing. A terminal is not read.
fn start_reading_stdin() -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        let _ = sender.send(String::new());
        return receiver;
    }
    let _ = std::thread::Builder::new().name("brief-stdin".to_string()).spawn(move || {
        let mut bytes = Vec::new();
        let _ = std::io::stdin().take(STDIN_CAP).read_to_end(&mut bytes);
        let _ = sender.send(String::from_utf8_lossy(&bytes).to_string());
    });
    receiver
}

/// Writes `bytes` to `out` on a thread of its own and waits for it `limit` at most: a standard
/// output nobody reads (a full pipe) cannot hold the program. Whether it was all written.
fn write_bounded<W: Write + Send + 'static>(mut out: W, bytes: Vec<u8>, limit: Duration) -> bool {
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("brief-out".to_string()).spawn(move || {
        let written = out.write_all(&bytes).and_then(|()| out.flush()).is_ok();
        let _ = sender.send(written);
    });
    spawned.is_ok() && receiver.recv_timeout(limit).unwrap_or(false)
}

/// Runs `nk brief` on the whole command line and returns the exit code, which is always 0.
pub(crate) fn run(args: &[String]) -> i32 {
    let env: Env = Arc::new(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
    if env("NANIKA_NO_INJECT").as_deref() == Some("1") {
        return 0;
    }
    let started = Instant::now();
    let parsed = parse(args);
    let stdin = start_reading_stdin();
    let home = env("HOME").map(PathBuf::from);
    let runs_dir = parsed
        .runs_dir
        .clone()
        .or_else(|| env("NK_RUNS_DIR").map(|v| expand_tilde(&v, home.as_deref())))
        .or_else(|| home.as_ref().map(|h| h.join(".alluka/engine/runs")));
    let ctx = Ctx {
        env: env.clone(),
        now_ms: now_ms(),
        deadline: started + Duration::from_millis(parsed.deadline_ms),
        runs_dir,
        sqlite: PathBuf::from(env("NK_SQLITE_BIN").unwrap_or_else(|| "sqlite3".to_string())),
        details: Arc::default(),
    };
    let jobs: Vec<Job> = SECTIONS
        .iter()
        .filter(|s| parsed.sections.as_ref().is_none_or(|wanted| wanted.iter().any(|w| w == s.name)))
        .map(|s| {
            let (ctx, read) = (ctx.clone(), s.read);
            Job { name: s.name.to_string(), title: s.title.to_string(), run: Box::new(move || read(&ctx)) }
        })
        .collect();
    let mut done = gather(jobs, ctx.deadline);
    let text = render(&mut done, parsed.max_bytes);
    let bytes = text.len();
    write_bounded(std::io::stdout(), text.into_bytes(), STDOUT_WAIT);
    let total_ms = started.elapsed().as_millis() as u64;
    // A program a late section was waiting on is ended by that section's own thread, at once and
    // with one signal; this lets the thread finish before the process goes.
    wait_for_programs(CLEANUP_WAIT);
    let input = match stdin.try_recv().or_else(|_| stdin.recv_timeout(STDIN_GRACE)) {
        Ok(text) => read_hook_input(&text),
        Err(_) => HookInput { kind: "not_read", ..HookInput::default() },
    };
    let line = audit_line(&ctx, &parsed, &input, &done, total_ms, bytes);
    append_audit(&ctx, &line);
    0
}

/// The audit line for one start: when, the folder, the total time, the bytes printed, and for
/// each section how it ended and how long it took.
fn audit_line(ctx: &Ctx, parsed: &BriefArgs, input: &HookInput, done: &[Done], total_ms: u64, bytes: usize) -> Value {
    let sections: Vec<Value> = done
        .iter()
        .map(|d| {
            let mut entry = json!({"name": d.name, "result": d.state.word(), "ms": d.ms});
            if let State::Failed(why) = &d.state {
                entry["error"] = json!(clean(why, 200));
            }
            let details: Vec<String> = ctx.details.lock().map(|all| all.iter().filter(|(name, _)| *name == d.name).map(|(_, text)| text.clone()).collect()).unwrap_or_default();
            if !details.is_empty() {
                entry["detail"] = json!(details);
            }
            entry
        })
        .collect();
    let mut line = json!({
        "at": iso_utc(ctx.now_ms),
        "at_ms": ctx.now_ms,
        "folder": input.folder,
        "input": input.kind,
        "source": input.source,
        "total_ms": total_ms,
        "deadline_ms": parsed.deadline_ms,
        "bytes": bytes,
        "sections": sections,
    });
    if !parsed.problems.is_empty() {
        line["problems"] = json!(parsed.problems);
    }
    line
}

/// Where the audit line goes: `NK_BRIEF_AUDIT`, else `~/.alluka/logs/nk-brief.jsonl`.
fn audit_path(ctx: &Ctx) -> Option<PathBuf> {
    ctx.var("NK_BRIEF_AUDIT").map(PathBuf::from).or_else(|| ctx.home().map(|h| h.join(".alluka/logs").join(AUDIT_NAME)))
}

/// Appends the line to the audit file on a thread of its own and waits for it 100 ms at most. A
/// failure to write it is ignored: the brief must never fail or wait because of its own record.
fn append_audit(ctx: &Ctx, line: &Value) {
    let Some(path) = audit_path(ctx) else { return };
    let mut text = line.to_string();
    text.push('\n');
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("brief-audit".to_string()).spawn(move || {
        let _ = sender.send(write_audit(&path, &text));
    });
    if spawned.is_ok() {
        let _ = receiver.recv_timeout(AUDIT_WAIT);
    }
}

/// Writes one line to the audit file, which must be called `nk-brief.jsonl` (in whatever folder)
/// and be a plain file, or not exist yet: any other name (another `.jsonl` file, such as a run's
/// log, included), a database, a pipe or a link is not written to, because the brief never appends
/// to something else because a variable was wrong. A file over 5 MB is renamed to `<name>.1`,
/// taking the place of an older one, and a new file is started. The file is private (mode 0600)
/// whether it is new or was already there.
fn write_audit(path: &Path, line: &str) -> Result<(), String> {
    if path.file_name().and_then(|n| n.to_str()) != Some(AUDIT_NAME) {
        return Err(format!("the audit file must be called {AUDIT_NAME}"));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => return Err("the audit path is not a plain file".to_string()),
        Ok(meta) if meta.len() > AUDIT_LIMIT_BYTES => {
            let mut older = path.as_os_str().to_owned();
            older.push(".1");
            std::fs::rename(path, PathBuf::from(older)).map_err(|e| format!("cannot rotate the audit file: {e}"))?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("cannot make the audit folder: {e}"))?;
            }
        }
        Err(e) => return Err(format!("cannot look at the audit file: {e}")),
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path).map_err(|e| format!("cannot open the audit file: {e}"))?;
    // `mode` only counts when the file is made: one that was already there (from round 1, made
    // with the process's usual mask) is made private here.
    file.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("cannot make the audit file private: {e}"))?;
    file.write_all(line.as_bytes()).map_err(|e| format!("cannot write the audit file: {e}"))
}

/// Milliseconds since the epoch as `2026-11-15T09:30:00Z` (UTC).
pub(crate) fn iso_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rest) = ((secs / 86_400) as i64, secs % 86_400);
    // Days since 1970-01-01 to a calendar date (the civil-from-days algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// How long ago, roughly, in the words a brief uses: `0m` to `59m`, then whole hours up to two
/// days (`5h`), then days.
pub(crate) fn age(ms: u64) -> String {
    let minutes = ms / 60_000;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = (minutes + 30) / 60;
    if hours < 48 { format!("{hours}h") } else { format!("{}d", (hours + 12) / 24) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn the_command_word_is_found_after_the_place_flags_and_only_when_it_is_brief() {
        let args = words("--runs-dir /r brief --sections runs");
        assert_eq!(after_command_word(&args), Some(&args[3..]));
        assert_eq!(after_command_word(&words("brief")), Some(&[][..]));
        assert_eq!(after_command_word(&words("--runs-dir=/r -q brief x")).map(<[String]>::len), Some(1));
        assert_eq!(after_command_word(&words("run brief.md")), None);
        assert_eq!(after_command_word(&words("--runs-dir brief status r1")), None, "the value of a place flag is not the command");
        assert_eq!(after_command_word(&words("")), None);
    }

    #[test]
    fn the_flags_are_read_and_whatever_cannot_be_read_is_noted_and_never_an_error() {
        let parsed = parse(&words("--runs-dir /x brief --sections runs,kb --max-bytes=2000 --deadline-ms 300"));
        assert_eq!(parsed.sections, Some(vec!["runs".to_string(), "kb".to_string()]));
        assert_eq!((parsed.max_bytes, parsed.deadline_ms, parsed.runs_dir), (2000, 300, Some(PathBuf::from("/x"))));
        assert!(parsed.problems.is_empty(), "the command word and the place flag before it are not problems: {:?}", parsed.problems);

        let defaults = parse(&words("brief"));
        assert_eq!((defaults.max_bytes, defaults.deadline_ms, defaults.sections), (6144, 800, None));

        let bad = parse(&words("brief --bogus word --max-bytes lots --deadline-ms 0 --sections nonsense --deadline-ms"));
        assert_eq!((bad.max_bytes, bad.deadline_ms), (6144, 800), "a bad value means the default");
        assert_eq!(bad.sections, Some(vec![]), "a list of names that are all unknown chooses nothing");
        assert_eq!(bad.problems.len(), 6, "{:?}", bad.problems);
    }

    #[test]
    fn a_deadline_is_five_seconds_at_most_and_a_value_that_could_not_be_read_is_recorded_cut_short() {
        for text in ["5001", "3600000", "18446744073709551615"] {
            let parsed = parse(&words(&format!("brief --deadline-ms {text}")));
            assert_eq!(parsed.deadline_ms, 5000, "{text}");
            assert!(parsed.problems[0].contains("5000"), "{:?}", parsed.problems);
        }
        assert_eq!(parse(&words("brief --deadline-ms 5000")).deadline_ms, 5000);
        assert!(parse(&words("brief --deadline-ms 5000")).problems.is_empty());
        let long = "z".repeat(500);
        let bad = parse(&[format!("--max-bytes={long}"), format!("--{long}"), long.clone(), "--sections".into(), format!("{long}\nnext")]);
        assert_eq!(bad.problems.len(), 4, "{:?}", bad.problems);
        for problem in &bad.problems {
            assert!(problem.len() < 100 && !problem.contains(&"z".repeat(41)) && !problem.contains('\n'), "{problem}");
        }
    }

    #[test]
    fn the_hook_input_is_read_calmly() {
        assert_eq!(read_hook_input(r#"{"cwd":"/w","source":"startup","session_id":"s"}"#), HookInput { kind: "json", folder: Some("/w".into()), source: Some("startup".into()) });
        assert_eq!(read_hook_input("{}").kind, "json");
        assert_eq!(read_hook_input("").kind, "none");
        assert_eq!(read_hook_input("  \n").kind, "none");
        for bad in ["hello", "[1]", "{\"cwd\":", "42", "null"] {
            assert_eq!(read_hook_input(bad), HookInput { kind: "not_json", ..HookInput::default() }, "{bad}");
        }
        assert_eq!(read_hook_input(r#"{"cwd":7}"#).folder, None, "a cwd that is not text names no folder");
    }

    #[test]
    fn a_time_is_written_as_utc_iso_and_an_age_in_the_words_a_brief_uses() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_794_735_600_000), "2026-11-15T09:40:00Z");
        assert_eq!(iso_utc(1_709_164_800_000 + 86_399_000), "2024-02-29T23:59:59Z", "a leap day");
        assert_eq!(age(0), "0m");
        assert_eq!(age(59 * 60_000 + 59_000), "59m");
        assert_eq!(age(299 * 60_000), "5h");
        assert_eq!(age(47 * 3_600_000), "47h");
        assert_eq!(age(3 * 86_400_000), "3d");
    }

    #[test]
    fn a_standard_output_that_never_takes_the_bytes_costs_the_limit_and_no_more() {
        struct Stuck;
        impl Write for Stuck {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_secs(5));
                Ok(0)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let started = Instant::now();
        assert!(!write_bounded(Stuck, b"the brief".to_vec(), Duration::from_millis(100)));
        assert!(started.elapsed() < Duration::from_millis(1500), "{:?}", started.elapsed());
        assert!(write_bounded(Vec::new(), b"the brief".to_vec(), Duration::from_secs(5)), "a writer that works is written to");
    }

    #[test]
    fn the_audit_file_is_written_only_when_it_is_called_nk_brief_jsonl_and_is_a_plain_file_or_not_there_yet() {
        let dir = tempfile::tempdir().unwrap();
        let p = |name: &str| dir.path().join(name);
        // Another name: a database, a log, another .jsonl file (a run's own log among them).
        std::fs::write(p("store.db"), "db").unwrap();
        std::fs::write(p("events.jsonl"), "{}\n").unwrap();
        for name in ["store.db", "x.log", "plain", "events.jsonl", "nk-brief.jsonl.txt", "other.jsonl", "my-nk-brief.jsonl"] {
            assert!(write_audit(&p(name), "line\n").is_err(), "{name}");
        }
        assert_eq!(std::fs::read(p("store.db")).unwrap(), b"db");
        assert_eq!(std::fs::read(p("events.jsonl")).unwrap(), b"{}\n");
        assert!(!p("other.jsonl").exists() && !p("my-nk-brief.jsonl").exists());
        // The right name, but a link or a folder.
        std::fs::create_dir_all(p("a")).unwrap();
        std::fs::write(p("a/real"), "").unwrap();
        std::fs::create_dir_all(p("b")).unwrap();
        std::os::unix::fs::symlink(p("a/real"), p("b/nk-brief.jsonl")).unwrap();
        std::fs::create_dir_all(p("c/nk-brief.jsonl")).unwrap();
        assert!(write_audit(&p("b/nk-brief.jsonl"), "line\n").is_err());
        assert!(write_audit(&p("c/nk-brief.jsonl"), "line\n").is_err());
        assert_eq!(std::fs::read(p("a/real")).unwrap(), b"");
        // A plain one, and one that is not there yet (in a folder that is made).
        std::fs::write(p("nk-brief.jsonl"), "").unwrap();
        write_audit(&p("nk-brief.jsonl"), "one\n").unwrap();
        write_audit(&p("nk-brief.jsonl"), "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(p("nk-brief.jsonl")).unwrap(), "one\ntwo\n");
        write_audit(&p("new/deeper/nk-brief.jsonl"), "x\n").unwrap();
        assert_eq!(std::fs::metadata(p("new/deeper/nk-brief.jsonl")).unwrap().mode() & 0o777, 0o600, "a new audit file is private");
    }

    #[test]
    fn an_audit_file_that_was_already_there_is_made_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nk-brief.jsonl");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_audit(&path, "new\n").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\nnew\n");
    }

    #[test]
    fn an_audit_file_over_five_megabytes_becomes_dot_one_and_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nk-brief.jsonl");
        let older = dir.path().join("nk-brief.jsonl.1");
        std::fs::write(&older, "older\n").unwrap();
        std::fs::write(&path, vec![b'x'; AUDIT_LIMIT_BYTES as usize]).unwrap();
        write_audit(&path, "at the limit\n").unwrap();
        assert_eq!(std::fs::metadata(&older).unwrap().len(), 6, "exactly 5 MB is not over the limit: the older file stays");
        assert!(std::fs::metadata(&path).unwrap().len() > AUDIT_LIMIT_BYTES, "and the line was added to the file");
        std::fs::write(&path, vec![b'y'; AUDIT_LIMIT_BYTES as usize + 1]).unwrap();
        write_audit(&path, "new line\n").unwrap();
        assert_eq!(std::fs::metadata(&older).unwrap().len(), AUDIT_LIMIT_BYTES + 1, "the full file took the older one's place");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new line\n");
    }
}
