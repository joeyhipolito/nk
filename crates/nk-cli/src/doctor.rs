//! `nk doctor`: what a run on this computer would use, and what is wrong with it. Every
//! finding is a row that is `ok`, a warning or a problem, with one plain sentence saying what
//! to do. It starts no agent and spends nothing (unless it is given `--workers`, which starts the
//! real worker of each installed, signed-in runtime once, for a few tokens: see `doctor_workers.rs`);
//! it runs `--version` on the programs, asks
//! Nanika one cheap read-only question (and one more, whether this `nika` knows `run control`, which
//! says whether a person's Stop in Nanika can reach this computer: with `--config` it is asked with
//! the serve settings' own `nika` program, server and token, as `nk serve check` does), asks Codex
//! to read its own settings (a command that is given no prompt and so cannot reach a model), and
//! writes only a temp file that it removes. The programs it starts get the same filtered
//! environment a worker or a check gets.

use crate::places::{Places, budget_cents};
use crate::sandbox::{SandboxFlags, SandboxSettings, apply};
use crate::serve::{HIDE_EXCEPTION, Settings, load_settings, stop_row, with_own_files};
use nk_core::{Runtime, now_ms};
use nk_nika::{Arg, ControlError, NikaCli};
use nk_worker::{CLAUDE_MEMORY_SWITCH, ConfinementReport, EnvReport, WorkerConfig, confinement_report, env_report, env_report_for, inherited_env};
use serde::Serialize;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long each program may take to print its version, and Nanika to answer.
pub(crate) const LIMIT: Duration = Duration::from_secs(5);

/// The `codex model` row: which model every Codex tier gets, from what `NK_CODEX_MODEL` is (`value`: `None` when it is not set).
/// Set and not empty, it is the model of every tier; unset or empty, nk names none and Codex uses the model of its own settings;
/// a name the model table refuses (it holds `fable`) is a problem in the table's own sentence, and the table keeps Codex's own.
pub(crate) fn codex_model_row(value: Option<&str>) -> Row {
    const NAME: &str = "codex model";
    let variable = crate::wiring::CODEX_MODEL_VARIABLE;
    let asked = crate::wiring::codex_model_asked(value.map(std::ffi::OsStr::new));
    match asked {
        None => Row::ok(NAME, format!("nk names no Codex model, so Codex uses the one in its own settings; set {variable} to use another")),
        Some(name) => match crate::wiring::apply_codex_model(&mut nk_engine::Policy::default(), Some(&name)) {
            Ok(()) => Row::ok(NAME, format!("every Codex tier uses `{name}` ({variable})")),
            Err(fault) => Row::problem(NAME, fault.message, format!("fix {variable} or unset it; until then every Codex tier uses the model in Codex's own settings")),
        },
    }
}

/// The arguments of the Codex settings check, and nothing else: no prompt, so with the
/// standard input closed Codex stops at "No prompt provided" and can never reach a model.
const CODEX_SETTINGS_ARGS: [&str; 2] = ["exec", "--strict-config"];

/// How often the loop asks Nanika whether a person pressed Stop when no serve settings were given to
/// say otherwise (the settings' own default).
const DEFAULT_CONTROL_POLL: Duration = Duration::from_secs(3);

/// The flags of `nk doctor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DoctorArgs {
    /// The repository the sandbox is described for; the current folder when not given.
    pub repo: Option<PathBuf>,
    pub json: bool,
    pub sandbox: SandboxFlags,
    /// `--config FILE`: the `nk serve` settings file whose own three files (the file itself, the
    /// token file it names, its state file) and `"hide"` list are added to the hidden paths, as
    /// `nk serve` adds them for its workers. Without it, only `--hide` and `NK_HIDE` are.
    pub config: Option<PathBuf>,
    /// `--workers`: also start the real worker of each runtime that is installed and signed in, once, on an empty scratch
    /// folder with a one-word task. It spends a few tokens, so it is behind a flag; without it no worker is started.
    pub workers: bool,
}

/// How serious a finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Ok,
    Warn,
    Problem,
}

/// One finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Row {
    pub name: String,
    pub status: Status,
    /// What was found, in one line.
    pub detail: String,
    /// What to do about it; present for a warning or a problem.
    pub advice: Option<String>,
}

impl Row {
    pub(crate) fn ok(name: &str, detail: impl Into<String>) -> Row {
        Row { name: name.to_string(), status: Status::Ok, detail: detail.into(), advice: None }
    }
    pub(crate) fn warn(name: &str, detail: impl Into<String>, advice: impl Into<String>) -> Row {
        Row { name: name.to_string(), status: Status::Warn, detail: detail.into(), advice: Some(advice.into()) }
    }
    pub(crate) fn problem(name: &str, detail: impl Into<String>, advice: impl Into<String>) -> Row {
        Row { name: name.to_string(), status: Status::Problem, detail: detail.into(), advice: Some(advice.into()) }
    }
}

/// Whether any row is a problem (warnings do not count).
pub(crate) fn has_problem(rows: &[Row]) -> bool {
    rows.iter().any(|r| r.status == Status::Problem)
}

/// The rows as text: one line each, the advice under it, and a last line with the totals.
pub(crate) fn rows_text(rows: &[Row]) -> String {
    let mut out = String::new();
    for row in rows {
        let label = match row.status {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Problem => "PROBLEM",
        };
        out.push_str(&format!("{label:<8} {:<18} {}\n", row.name, row.detail));
        if let Some(advice) = &row.advice {
            out.push_str(&format!("{:<8} {:<18} -> {advice}\n", "", ""));
        }
    }
    let count = |s: Status| rows.iter().filter(|r| r.status == s).count();
    let (warnings, problems) = (count(Status::Warn), count(Status::Problem));
    out.push_str(&match (warnings, problems) {
        (0, 0) => format!("all {} checks are ok", rows.len()),
        (w, 0) => format!("no problems; {w} warning{}", if w == 1 { "" } else { "s" }),
        (w, p) => format!("{p} problem{} to fix first; {w} warning{}", if p == 1 { "" } else { "s" }, if w == 1 { "" } else { "s" }),
    });
    out
}

/// The program `bin` names: a path with a `/` is used as it is when it is an executable file;
/// a bare name is looked for in each folder of `path_var`.
pub(crate) fn find_program(bin: &Path, path_var: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if bin.components().count() > 1 || bin.is_absolute() {
        return runnable(bin).then(|| bin.to_path_buf());
    }
    path_var?.split(':').filter(|d| !d.is_empty()).map(|d| Path::new(d).join(bin)).find(|p| runnable(p))
}

/// The first `X.Y.Z` in `text` (`2.1.322 (Claude Code)`, `git version 2.50.1`).
pub(crate) fn parse_version(text: &str) -> Option<[u64; 3]> {
    for word in text.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',') {
        let mut parts = word.trim_start_matches('v').split('.');
        let mut number = || parts.next()?.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u64>().ok();
        if let (Some(a), Some(b), Some(c)) = (number(), number(), number()) {
            return Some([a, b, c]);
        }
    }
    None
}

/// Reads a child's output stream to the end on its own thread, so a full pipe never stops it.
fn drain<R: Read + Send + 'static>(stream: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut stream) = stream {
            let _ = stream.read_to_end(&mut buf);
        }
        buf
    })
}

/// What happened when a program was run with a time limit and its standard input closed.
pub(crate) enum Probe {
    /// It ended. `output` is its standard output then its standard error, so the first line
    /// is a line of standard output when it printed any, else of standard error.
    Exited { code: Option<i32>, output: String },
    /// It did not end in time and was killed.
    TimedOut,
    /// It could not be started.
    NotStarted(String),
}

/// Runs `program args` with exactly the environment `inherited` (the filtered one: see
/// [`probe_inherited`]) and `env` set on top of it, stdin closed and `limit` to finish; the
/// child is killed when time runs out. Nothing of this process's own environment reaches it
/// except through `inherited`.
pub(crate) fn run_probe(program: &Path, args: &[&str], env: &[(&str, &str)], inherited: &[(OsString, OsString)], limit: Duration) -> Probe {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.env_clear();
    command.envs(inherited.iter().map(|(name, value)| (name, value)));
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return Probe::NotStarted(format!("could not be started: {e}")),
    };
    let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Probe::TimedOut;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Probe::NotStarted(format!("could not be waited for: {e}")),
        }
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    let output = format!("{}{}", String::from_utf8_lossy(&out), String::from_utf8_lossy(&err));
    Probe::Exited { code: status.code(), output }
}

/// Runs `program args` with the environment `inherited` and `env` set on top, stdin closed and
/// `limit` to finish. `Ok` is its first line of output when it exited 0. The child is killed
/// when time runs out.
fn run_limited_with(program: &Path, args: &[&str], env: &[(&str, &str)], inherited: &[(OsString, OsString)], limit: Duration) -> Result<String, String> {
    let (code, output) = match run_probe(program, args, env, inherited, limit) {
        Probe::NotStarted(why) => return Err(why),
        Probe::TimedOut => return Err(format!("did not answer within {} seconds", limit.as_secs())),
        Probe::Exited { code, output } => (code, output),
    };
    let line = output.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string();
    if code == Some(0) { Ok(line) } else { Err(format!("exited with {}{}", code.map_or("a signal".to_string(), |c| c.to_string()), if line.is_empty() { String::new() } else { format!(": {line}") })) }
}

/// [`run_limited_with`] with nothing extra set and this process's environment filtered for a
/// check (no runtime). Used by the tests.
#[cfg(test)]
fn run_limited(program: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    run_limited_with(program, args, &[], &inherited_env(std::env::vars_os(), None, &[]), limit)
}

/// What a program was, and what to say when it is missing.
struct Program<'a> {
    name: &'a str,
    bin: &'a Path,
    /// A missing optional program is a warning; a missing required one is a problem.
    optional: bool,
    /// The variable that points to it.
    variable: &'a str,
    /// What does not work without it.
    needed_for: &'a str,
}

/// The environment the doctor gives a program it runs, on top of the filtered one: for
/// `claude`, the same switch every worker gets, so that the doctor never loads the person's
/// memory either.
pub(crate) fn probe_env(program: &str) -> Vec<(&'static str, &'static str)> {
    if program == "claude" { vec![CLAUDE_MEMORY_SWITCH] } else { Vec::new() }
}

/// The runtime a probe of `program` stands for: `claude` and `codex` are the two runtimes (and
/// keep the key each needs); any other program the doctor starts (git, gh, bash, crew) is no
/// runtime and keeps none of them, as a check does.
fn probe_runtime(program: &str) -> Option<Runtime> {
    match program {
        "claude" => Some(Runtime::Claude),
        "codex" => Some(Runtime::Codex),
        _ => None,
    }
}

/// The environment the doctor starts a probe of `program` with: `parent` (this process's own,
/// unless a test gives one) less what the rules drop for that program's runtime, with the
/// `pass_env` names let through. This is the rule every worker and check starts with, so the
/// doctor never hands a program a secret a worker would not get.
pub(crate) fn probe_inherited(program: &str, pass_env: &[String], parent: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
    inherited_env(parent.iter().cloned(), probe_runtime(program), pass_env)
}

/// What `program --version` printed, run with the filtered environment and the doctor's own
/// extra variables for that program (see [`probe_env`]).
fn probe_version(path: &Path, program: &str, pass_env: &[String], parent: &[(OsString, OsString)], limit: Duration) -> Result<String, String> {
    run_limited_with(path, &["--version"], &probe_env(program), &probe_inherited(program, pass_env, parent), limit)
}

/// The row that says workers do not get the person's memory.
fn memory_row() -> Row {
    let (name, value) = CLAUDE_MEMORY_SWITCH;
    Row::ok(
        "worker memory",
        format!("workers run without your memory: every claude the engine starts has {name}={value}, so a worker never gets what Claude Code remembers about you or your repositories"),
    )
}

/// The names in `names` for a row: `none`, or the names joined by `, `.
fn names_or_none(names: &[String]) -> String {
    if names.is_empty() { "none".to_string() } else { names.join(", ") }
}

/// The row that says which environment variables a worker or a check does not inherit, and which
/// sensitive ones it does. Names only: no value is ever read into it. `claude` and `codex` are
/// what each runtime's workers would be given (the two differ in the key each keeps); `check` is
/// what an acceptance check would be given (the same rule, with no runtime and so no runtime key).
fn env_row(claude: &EnvReport, codex: &EnvReport, check: &EnvReport) -> Row {
    let one = |report: &EnvReport| {
        format!(
            "{} not passed ({}); let through anyway: {}",
            report.dropped.len(),
            names_or_none(&report.dropped),
            names_or_none(&report.let_through)
        )
    };
    // The names dropped only for what they hold, whichever program is asking.
    let mut for_value: Vec<String> = [claude, codex, check].iter().flat_map(|report| report.dropped_for_value.iter().cloned()).collect();
    for_value.sort();
    for_value.dedup();
    Row::ok(
        "worker environment",
        format!(
            "workers and checks do not inherit variables that carry a sign-in or reach an agent; a check gets the same rule as a worker, with no runtime key. \
For claude workers, {}. For codex workers, {}. For checks, {}. \
Names whose value is an address with a password in it are dropped for that reason alone (the value is never shown): {}. \
A runtime's own key is let through for its workers, and so is any name given by --pass-env NAME (repeatable), \"pass_env\" in the nk serve settings or NK_PASS_ENV (names separated by `:`). \
Still true: a check is a command run as you, outside the wall that confines a worker's tools; with the sandbox on it cannot READ the paths a worker cannot (a denylist: a sign-in that is on no list is readable), and it can still write wherever you can and use the network; only its environment is filtered",
            one(claude),
            one(codex),
            one(check),
            names_or_none(&for_value)
        ),
    )
}

/// What `nk doctor` and `nk serve check` say about the variables the rules drop whose values are
/// too short to take out of text: their names, never their values. A value shorter than eight
/// characters is too likely to be an ordinary word (a variable that holds `plan` would change every
/// "plan" a worker writes, and that text goes on to the planner), so what a run writes to its log,
/// to Nanika and to a thread keeps it. A password in an address and a secret value in a query are
/// masked whatever their length.
pub(crate) fn short_values_text(vars: impl IntoIterator<Item = (OsString, OsString)>) -> String {
    let names = nk_core::env::short_value_names(vars);
    let min = nk_core::env::MIN_VALUE_LEN;
    let masked = "A password in an address and a secret value in a query are masked whatever their length";
    if names.is_empty() {
        return format!("every value the rules drop is {min} characters or longer, so each is taken out of what a run writes (its log, Nanika, a thread). {masked}");
    }
    format!(
        "{} variable{} the rules drop hold{} a value shorter than {min} characters, which is left in what a run writes (its log, Nanika, a thread): {}. A value that short is too likely to be an ordinary word, so taking it out would change the worker's own words (the names are listed, never the values). {masked}",
        names.len(),
        if names.len() == 1 { "" } else { "s" },
        if names.len() == 1 { "s" } else { "" },
        names.join(", ")
    )
}

/// The row for [`short_values_text`].
fn short_values_row(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Row {
    Row::ok("values left in text", short_values_text(vars))
}

/// The one sentence of the wall's known limit: a worker runs as the person.
const KNOWN_LIMIT: &str = "a worker runs as you and is signed in as you, so the programs it starts can ask the system keychain what your programs can ask it. The wall (the hidden paths, the filtered environment, the cleaned logs) is against accidents, not against a worker that sets out to steal";

/// The row that says what the wall is not.
fn known_limit_row() -> Row {
    Row::ok("known limit", KNOWN_LIMIT)
}

/// `nk serve check`: the check itself, then, when the settings were readable, one line that names
/// the variables whose values are too short to take out of text (see [`short_values_text`]).
pub(crate) fn serve_check(args: &crate::serve::ServeArgs, places: &Places) -> i32 {
    let code = crate::serve::run_check(args, places);
    if code != crate::commands::EXIT_USAGE {
        println!("values left in text: {}", short_values_text(std::env::vars_os()));
        // One line on remote checks; a remote.json that is wrong is refused by name.
        if let Some(refused) = crate::remote::print_serve_check_line() {
            return refused;
        }
    }
    code
}

/// The row about a person's Stop in Nanika reaching this computer: how often the loop asks, that it
/// does not (`control_poll` is zero in the serve settings), or that this `nika` or its server does not
/// know `run control`, found out by asking `cli` once. Without serve settings the loop's default
/// is what is said. Only a command that is not known is a finding: a question that fails for any
/// other reason says nothing about it (the "crew answers" row says whether Nanika can be reached).
fn stop_from_nika_row(control_poll: Option<Duration>, cli: &NikaCli) -> Row {
    const NAME: &str = "stop from Nanika";
    let poll = control_poll.unwrap_or(DEFAULT_CONTROL_POLL);
    let available = poll.is_zero() || !matches!(cli.control(), Err(ControlError::NotAvailable(_)));
    let said = stop_row(poll, available);
    let detail = said.trim_start_matches("stop from Nanika: ").to_string();
    if available {
        Row::ok(NAME, detail)
    } else {
        Row::warn(
            NAME,
            detail,
            "upgrade the Nanika server (or this `nika` program); until then a person's Stop button does not reach this computer, and the app says that it has not answered",
        )
    }
}

/// `row` with a few words after its detail, saying whose Nanika it was asked of.
fn said_with(mut row: Row, whose: &str) -> Row {
    row.detail = format!("{} ({whose})", row.detail);
    row
}

/// The row for a hidden list that could not be made: the failure says which folder.
fn hidden_list_problem(message: &str) -> Row {
    Row::problem(
        "unreadable paths",
        message.to_string(),
        "fix the folder's permissions; every worker is refused until the list of paths to hide can be made",
    )
}

/// The row that says which paths were added to the hidden list by request, and where each came
/// from: `--hide` (`from_flags`), `NK_HIDE` (`from_env`) and, when `nk doctor` was given the serve
/// settings file (`serve`), that file's own three files, each with why it is hidden, and its
/// `"hide"` list. It also says the one exception: a path that is the worker's own workspace, or above
/// it, is opened for that worker.
fn hide_row(from_flags: &[PathBuf], from_env: &[PathBuf], serve: Option<(&Path, &Settings)>) -> Row {
    let mut parts: Vec<String> = Vec::new();
    if !from_flags.is_empty() {
        parts.push(format!("from --hide: {}", join_paths(from_flags)));
    }
    if !from_env.is_empty() {
        parts.push(format!("from NK_HIDE: {}", join_paths(from_env)));
    }
    if let Some((file, settings)) = serve {
        let own = settings.own_files().iter().map(|(path, why)| format!("{} ({why})", path.display())).collect::<Vec<_>>().join(", ");
        let mut text = format!("from the serve settings {}: its own files {own}", file.display());
        if !settings.sandbox.hide.is_empty() {
            text.push_str(&format!(", and its \"hide\" list {}", join_paths(&settings.sandbox.hide)));
        }
        parts.push(text);
    }
    let said = if parts.is_empty() {
        "nothing was added with --hide or NK_HIDE (give --config FILE with the nk serve settings to list the loop's own sign-in files too)".to_string()
    } else {
        format!("added: {}", parts.join("; "))
    };
    Row::ok("hidden by request", format!("{said}. Every one is hidden from every worker, except that {HIDE_EXCEPTION}"))
}

/// The row for one program, from what was found: `found` is where it is, `version` is the
/// answer of `--version` (`None` when it was not run because the program is missing).
fn program_row(p: &Program, found: Option<&Path>, version: Option<&Result<String, String>>) -> Row {
    let Some(path) = found else {
        let detail = format!("not found (`{}`)", p.bin.display());
        let advice = format!("install it, or set {} to where it is; {}", p.variable, p.needed_for);
        return if p.optional { Row::warn(p.name, detail, advice) } else { Row::problem(p.name, detail, advice) };
    };
    match version {
        Some(Ok(line)) => Row::ok(p.name, format!("{} ({line})", path.display())),
        Some(Err(why)) => Row::warn(
            p.name,
            format!("{} was found but `--version` {why}", path.display()),
            format!("run `{} --version` yourself to see why", path.display()),
        ),
        None => Row::ok(p.name, path.display().to_string()),
    }
}

/// Claude Code's version against the oldest the sandbox can use. Only a confined writer needs
/// it, so with the sandbox off an old version is fine.
fn claude_version_row(row: Row, version_line: Option<&str>, minimum: &str, sandbox_on: bool) -> Row {
    let (Some(line), Some(min)) = (version_line, parse_version(minimum)) else { return row };
    let Some(found) = parse_version(line) else {
        return Row::warn("claude", row.detail, "its version could not be read, so the sandbox's minimum version was not checked");
    };
    if found >= min {
        return Row { detail: format!("{}; the sandbox needs {minimum} or newer", row.detail), ..row };
    }
    let detail = format!("{}; the sandbox needs {minimum} or newer", row.detail);
    if sandbox_on {
        Row::problem("claude", detail, "upgrade Claude Code (a confined writer is refused on an older one), or run with --sandbox off")
    } else {
        Row::ok("claude", format!("{detail} (not needed: the sandbox is off)"))
    }
}

/// The row for Codex's own settings. A confined Codex writer is started with
/// `--strict-config`, so a field this Codex does not know in the person's
/// `~/.codex/config.toml` stops every Codex writer. This runs `codex exec --strict-config`
/// with nothing on standard input and no prompt: with good settings Codex stops at "No prompt
/// provided" (ok); with a bad field it stops earlier with a settings error (a problem, quoting
/// the error's first line). With no prompt it can never reach a model. It starts with the
/// environment `inherited` (what a Codex worker would be given).
fn codex_settings_row(program: &Path, inherited: &[(OsString, OsString)], limit: Duration) -> Row {
    const NAME: &str = "codex settings";
    match run_probe(program, &CODEX_SETTINGS_ARGS, &[], inherited, limit) {
        Probe::NotStarted(why) => Row::warn(NAME, format!("`codex exec --strict-config` {why}"), "run it yourself to see why; a confined Codex writer is started with that flag"),
        Probe::TimedOut => Row::warn(
            NAME,
            format!("`codex exec --strict-config` did not answer within {} seconds", limit.as_secs()),
            "run it yourself to see why; a confined Codex writer is started with that flag",
        ),
        Probe::Exited { output, .. } if output.contains("No prompt provided") => Row::ok(NAME, "Codex reads your settings with --strict-config (it stopped at \"No prompt provided\")"),
        Probe::Exited { output, .. } => {
            // The first line that says something other than the notice that it is reading stdin.
            let first = output.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("Reading prompt from stdin"));
            match first {
                Some(line) => Row::problem(
                    NAME,
                    format!("Codex refused your settings: {}", crate::fmt::clip(line, 200)),
                    "fix that field in ~/.codex/config.toml (every confined Codex writer stops on it until then), or fall back with --sandbox off for Codex missions",
                ),
                None => Row::warn(NAME, "`codex exec --strict-config` printed nothing", "run it yourself to see why; a confined Codex writer is started with that flag"),
            }
        }
    }
}

/// A short, tidy list for a row: the paths joined by `, `.
fn join_paths(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
}

/// Tries to create and remove a file in `dir`: whether a run could write there. The file is
/// named for this process and the moment, so it can only ever be one of ours.
fn can_write_in(dir: &Path) -> Result<(), String> {
    let file = dir.join(format!(".nk-doctor-{}-{}", std::process::id(), now_ms()));
    std::fs::OpenOptions::new().write(true).create_new(true).open(&file).map_err(|e| e.to_string())?;
    std::fs::remove_file(&file).map_err(|e| format!("a temp file was made in {} but could not be removed: {e}", dir.display()))
}

/// The nearest folder at or above `path` that exists.
fn nearest_existing(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| !p.as_os_str().is_empty() && p.exists())
}

/// The row for a folder a run uses. With `needs_write` the folder (or, when it does not exist
/// yet, the nearest one above it that does, where it would be made) must be writable.
fn folder_row(name: &str, path: &Path, needs_write: bool, how_to_move: &str) -> Row {
    if path.exists() && !path.is_dir() {
        return Row::problem(name, format!("{} is not a folder", path.display()), format!("remove it or point somewhere else with {how_to_move}"));
    }
    let exists = path.is_dir();
    if !needs_write {
        return if exists {
            Row::ok(name, path.display().to_string())
        } else {
            Row::warn(name, format!("{} does not exist", path.display()), format!("create it, or point somewhere else with {how_to_move}"))
        };
    }
    let target = if exists { Some(path) } else { nearest_existing(path) };
    let Some(target) = target else {
        return Row::problem(name, format!("{} cannot be made", path.display()), format!("point somewhere else with {how_to_move}"));
    };
    match can_write_in(target) {
        Ok(()) if exists => Row::ok(name, format!("{} (writable)", path.display())),
        Ok(()) => Row::ok(name, format!("{} does not exist yet; the first run makes it ({} is writable)", path.display(), target.display())),
        Err(why) => Row::problem(name, format!("{} cannot be written: {why}", target.display()), format!("fix its permissions or point somewhere else with {how_to_move}")),
    }
}

/// The skills folders: ok when at least one exists, a warning when none does.
fn skills_row(dirs: &[PathBuf]) -> Row {
    let present: Vec<PathBuf> = dirs.iter().filter(|d| d.is_dir()).cloned().collect();
    let all = join_paths(dirs);
    if dirs.is_empty() {
        return Row::warn("skills folders", "none are set", "give one with --skills-dir or NK_SKILLS_DIRS; a phase that names a skill is told it was not found");
    }
    if present.is_empty() {
        return Row::warn("skills folders", format!("none of {all} exists"), "create one or point somewhere else with --skills-dir or NK_SKILLS_DIRS; a phase that names a skill is told it was not found");
    }
    Row::ok("skills folders", format!("{} of {} exist: {}", present.len(), dirs.len(), join_paths(&present)))
}

/// The money limit in effect, from `NK_BUDGET`.
fn budget_row(env: &dyn Fn(&str) -> Option<String>) -> Row {
    match budget_cents(None, env) {
        Ok(None) => Row::ok("budget", "no limit (give one with --budget, or NK_BUDGET)"),
        Ok(Some(cents)) => Row::ok("budget", format!("${}.{:02} per run (from NK_BUDGET)", cents / 100, cents % 100)),
        Err(fault) => Row::problem("budget", fault.message, "fix NK_BUDGET or unset it; every `nk run` is refused until then"),
    }
}

/// The price file, when one is named: it must be readable and well formed.
fn prices_row(file: &Path) -> Row {
    let mut config = WorkerConfig::default();
    match config.load_prices(file) {
        Ok(()) => Row::ok("prices file", format!("{} ({} models priced)", file.display(), config.prices.len())),
        Err(fault) => Row::problem("prices file", fault.message, "fix the file or stop naming it with --prices or NK_PRICES; every run is refused until then"),
    }
}

/// A worker report's sandbox word, said so a person knows what it means.
fn sandbox_words(sandbox: &str) -> &str {
    match sandbox {
        "confined" => "confined",
        "permission-profile" => "confined (a Codex permission profile)",
        "workspace-write" => "in Codex's older workspace-write sandbox (they can read everything)",
        "off" => "NOT confined",
        other => other,
    }
}

/// The rows about the sandbox, from `nk-worker`'s own read-only description of what a writing
/// worker would be given. `on` is whether the settings ask for the sandbox. `missing` are the
/// extra writable folders that do not exist.
fn sandbox_rows(on: bool, claude: &ConfinementReport, codex: &ConfinementReport, repo: &Path, notes: &[String]) -> Vec<Row> {
    let mut rows = Vec::new();
    if !on {
        rows.push(Row::warn(
            "sandbox",
            "OFF: writing workers can change and read anything you can",
            "turn it back on with --sandbox on (or remove NK_SANDBOX=off); nothing else below applies while it is off",
        ));
        return rows;
    }
    rows.push(Row::ok("sandbox", format!("on: claude writers are {}, codex writers are {}", sandbox_words(&claude.sandbox), sandbox_words(&codex.sandbox))));
    for note in notes {
        rows.push(Row::warn("sandbox setting", note.clone(), "check the --readable value, or leave it out"));
    }
    let temp = if claude.temp_folders.is_empty() { "the system temp folders".to_string() } else { format!("the temp folders ({})", join_paths(&claude.temp_folders)) };
    let extra = match claude.writable_folders.len() {
        0 => String::new(),
        n => format!(" and {n} extra: {}", join_paths(&claude.writable_folders)),
    };
    rows.push(Row::ok("writable folders", format!("the workspace, {temp}{extra}")));
    for dir in claude.writable_folders.iter().filter(|d| !d.is_dir()) {
        rows.push(Row::warn("writable folder", format!("{} does not exist", dir.display()), "create it or remove it from --writable or NK_WRITABLE_DIRS; a worker cannot write to a folder that is not there"));
    }
    rows.push(Row::ok(
        "tool caches",
        if claude.tool_caches.is_empty() { "none found (nothing to let the workers' shell write)".to_string() } else { format!("{} found, writable by the shell only: {}", claude.tool_caches.len(), join_paths(&claude.tool_caches)) },
    ));
    if !claude.skipped_caches.is_empty() {
        rows.push(Row::warn(
            "caches skipped",
            claude.skipped_caches.join("; "),
            "those caches were too wide to allow, so the tool that uses them may fail for workers; point its cache variable at a narrower folder",
        ));
    }
    rows.push(Row::ok(
        "unreadable paths",
        if claude.unreadable_paths.is_empty() {
            "none hidden (none of the usual sign-in paths exist here, or each was made readable)".to_string()
        } else {
            // Codex hides the same paths only when it runs in a permission profile. A read-only
            // worker (a reviewer, the planner) is given the same list as the writer of its program.
            let whom = if codex.unreadable_paths == claude.unreadable_paths {
                "hidden from claude and codex writers, and from read-only workers (reviewers, the planner)".to_string()
            } else if codex.unreadable_paths.is_empty() {
                "hidden from claude writers and read-only claude workers (a codex worker can read everything in its present sandbox)".to_string()
            } else {
                format!("hidden from claude writers ({} of them from codex writers too), and from read-only workers", codex.unreadable_paths.len())
            };
            format!("{} {whom}: {}", claude.unreadable_paths.len(), join_paths(&claude.unreadable_paths))
        },
    ));
    rows.push(Row::ok(
        "git paths denied",
        if claude.git_denied_paths.is_empty() {
            format!("none for {}: only a linked worktree gets them, and a run's workspace always is one", repo.display())
        } else {
            format!("{}; a worker cannot change branches or refs", join_paths(&claude.git_denied_paths))
        },
    ));
    rows
}

/// Everything `nk doctor` looks at. `env` looks up an environment variable and `cwd` is the
/// folder the sandbox is described for when no `--repo` was given.
pub(crate) fn gather(args: &DoctorArgs, places: &Places, env: &dyn Fn(&str) -> Option<String>, cwd: &Path) -> Vec<Row> {
    let mut rows = Vec::new();
    let home = env("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    // The serve settings, when `--config` names them: read first, because what they hold (their
    // own three files and their "hide" list) is added to the hidden paths exactly as `nk serve`
    // adds them for its workers.
    let serve: Option<(PathBuf, Result<Settings, Vec<String>>)> = args.config.as_ref().map(|file| {
        let file = crate::sandbox::normalize(file, home.as_deref(), Some(cwd));
        let loaded = load_settings(&file, home.as_deref());
        (file, loaded)
    });
    if let Some((file, Err(problems))) = &serve {
        rows.push(Row::problem(
            "serve settings",
            format!("{} cannot be used: {}", file.display(), problems.join("; ")),
            "fix the settings file, or leave out --config; the loop's own sign-in files are not listed below until it can be read",
        ));
    }
    let serve_settings: Option<(&Path, &Settings)> = match &serve {
        Some((file, Ok(settings))) => Some((file.as_path(), settings)),
        _ => None,
    };
    let flags = match serve_settings {
        Some((_, settings)) => args.sandbox.over(&settings.sandbox),
        None => args.sandbox.clone(),
    };
    let (settings, sandbox_problem) = match flags.resolve(env) {
        Ok(settings) => (serve_settings.map_or(settings.clone(), |(_, loop_settings)| with_own_files(settings, loop_settings)), None),
        Err(fault) => (SandboxSettings::default(), Some(fault)),
    };
    let mut config = WorkerConfig {
        claude_program: places.claude_bin.clone(),
        codex_program: places.codex_bin.clone(),
        user_skills_dirs: places.skills_dirs.clone(),
        ..WorkerConfig::default()
    };
    let notes = apply(&settings, &mut config, home.as_deref(), Some(cwd));
    // The runs and worktrees folders are walled like a worker's own config walls them.
    config.runs_dir = Some(places.runs_dir.clone());
    config.worktrees_dir = Some(places.worktrees_dir.clone());
    // The folder the doctor is asked about: the one the sandbox is described for, and the one the
    // list of hidden paths is made for.
    let repo = match &args.repo {
        Some(repo) => crate::sandbox::normalize(repo, home.as_deref(), Some(cwd)),
        None => cwd.to_path_buf(),
    };
    // The list a worker working in that folder would be given now: the home folder listed again,
    // as every attempt does, with the one exception applied (a worker's own workspace, or a folder
    // above it, is opened for that worker), so the doctor never lists as hidden what a worker in
    // that folder can read.
    let mut hidden_problem = None;
    if settings.on {
        match config.hidden_for(Some(&repo)) {
            Ok(list) => config.unreadable_paths = list,
            Err(fault) => hidden_problem = Some(fault.message),
        }
    }
    let claude_report = confinement_report(&config, &repo, Runtime::Claude);
    let codex_report = confinement_report(&config, &repo, Runtime::Codex);

    // The programs. Each one the doctor starts gets the filtered environment a worker (or, for
    // a program that is no runtime, a check) would get, with the same names let through.
    let parent: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let path_var = env("PATH");
    let programs = [
        Program { name: "claude", bin: &places.claude_bin, optional: false, variable: "NK_CLAUDE_BIN", needed_for: "no mission can run without it" },
        Program { name: "codex", bin: &places.codex_bin, optional: true, variable: "NK_CODEX_BIN", needed_for: "a phase set to run on codex fails without it" },
        Program { name: "nika", bin: &places.nika_bin, optional: true, variable: "NK_NIKA_BIN", needed_for: "without it nothing is reported to Nanika and nobody is asked there" },
        Program { name: "git", bin: &places.git_bin, optional: false, variable: "NK_GIT_BIN", needed_for: "every run works in a git workspace" },
        Program { name: "gh", bin: &places.gh_bin, optional: true, variable: "NK_GH_BIN", needed_for: "`nk deliver --pr` needs it" },
        Program { name: "bash", bin: Path::new("bash"), optional: false, variable: "PATH", needed_for: "acceptance checks written as text run through bash" },
    ];
    let (mut nika_found, mut codex_found, mut claude_found) = (None, None, None);
    for program in &programs {
        let found = find_program(program.bin, path_var.as_deref());
        let version = found.as_deref().map(|path| probe_version(path, program.name, &config.pass_env, &parent, LIMIT));
        let mut row = program_row(program, found.as_deref(), version.as_ref());
        if program.name == "claude" {
            let line = version.as_ref().and_then(|v| v.as_ref().ok()).map(String::as_str);
            row = claude_version_row(row, line, &claude_report.min_claude_version, settings.on);
        }
        match program.name {
            "nika" => nika_found = found,
            "codex" => codex_found = found,
            "claude" => claude_found = found,
            _ => {}
        }
        rows.push(row);
    }
    rows.push(memory_row());
    rows.push(env_row(
        &env_report(&config, Runtime::Claude),
        &env_report(&config, Runtime::Codex),
        &env_report_for(parent.iter().cloned(), None, &config.pass_env),
    ));
    rows.push(short_values_row(parent.iter().cloned()));
    rows.push(known_limit_row());

    // The folders, the prices and the budget.
    rows.push(folder_row("runs folder", &places.runs_dir, true, "--runs-dir or NK_RUNS_DIR"));
    rows.push(folder_row("worktrees folder", &places.worktrees_dir, true, "--worktrees-dir or NK_WORKTREES_DIR"));
    rows.push(folder_row("personas folder", &places.personas_dir, false, "--personas-dir or NK_PERSONAS_DIR; a phase that names a persona runs without its text"));
    rows.push(skills_row(&places.skills_dirs));
    if let Some(file) = &places.prices_file {
        rows.push(prices_row(file));
    }
    rows.push(budget_row(env));

    // The sandbox.
    let sandbox_settled = sandbox_problem.is_none();
    match sandbox_problem {
        Some(fault) => rows.push(Row::problem("sandbox", fault.message, "fix NK_SANDBOX (on or off) or unset it; every run is refused until then")),
        None => {
            if repo.is_dir() {
                let kind = if repo.join(".git").exists() { "a git repository" } else { "not a git repository" };
                rows.push(if repo.join(".git").exists() {
                    Row::ok("sandbox for", format!("{} ({kind})", repo.display()))
                } else {
                    Row::warn("sandbox for", format!("{} ({kind})", repo.display()), "run `nk doctor` from the repository, or give it with --repo")
                });
            } else {
                rows.push(Row::problem("sandbox for", format!("{} is not a folder", repo.display()), "give a folder with --repo"));
            }
            rows.extend(sandbox_rows(settings.on, &claude_report, &codex_report, &repo, &notes));
            if let Some(message) = &hidden_problem {
                rows.push(hidden_list_problem(message));
            }
            // Which of the hidden paths were added by request, and why (the sandbox is on, so the
            // hidden list applies at all).
            if settings.on {
                let from_env = SandboxFlags::default().resolve(env).map(|only_env| only_env.hide).unwrap_or_default();
                rows.push(hide_row(&args.sandbox.hide, &from_env, serve_settings));
            }
        }
    }

    // Codex's own settings: only a confined Codex writer is started with `--strict-config`.
    if let Some(program) = &codex_found
        && sandbox_settled
        && settings.on
    {
        rows.push(codex_settings_row(program, &probe_inherited("codex", &config.pass_env, &parent), LIMIT));
    }

    // Which model every Codex tier gets: `NK_CODEX_MODEL`, or Codex's own.
    rows.push(codex_model_row(env(crate::wiring::CODEX_MODEL_VARIABLE).as_deref()));

    // Whether each runtime can start: the real worker, once, behind the flag. It is started under the configuration
    // built above, the one a run gives its workers, so what the row says is what a run would meet.
    if args.workers {
        let found = [(Runtime::Claude, claude_found.as_deref()), (Runtime::Codex, codex_found.as_deref())];
        // The model of every tier is what `NK_CODEX_MODEL` says, read through the same `env` as the `codex model` row.
        let models = crate::wiring::policy_with(None, crate::wiring::codex_model_asked(env(crate::wiring::CODEX_MODEL_VARIABLE).as_deref().map(std::ffi::OsStr::new)).as_deref());
        rows.extend(crate::doctor_workers::worker_rows(&models, &config, found, &parent, LIMIT, crate::doctor_workers::WORKER_LIMIT));
    }

    // Nanika: one cheap read-only call the code already uses (`nika members`), asked of the person's
    // own `nika` as ever.
    if let Some(program) = &nika_found {
        let cli = NikaCli::new(program.clone(), None, None, LIMIT);
        rows.push(match cli.run(&[Arg::literal("members")], None) {
            Ok(_) => Row::ok("nika answers", "`nika members` worked"),
            Err(fault) => Row::warn("nika answers", format!("`nika members` failed: {}", cli.redact(&fault.message)), "Nanika is optional; check its login and server, or ignore this if you do not use it"),
        });
    }
    // Whether a person's Stop in Nanika can reach this computer (`nika run control`): asked of the Nanika
    // the loop would use. With the serve settings that is their own `nika` program, server and token,
    // as `nk serve check` asks; without them, the person's own Nanika settings, and the row says so.
    match serve_settings {
        Some((_, loop_settings)) => {
            let wanted = loop_settings.nika_program.clone().unwrap_or_else(|| places.nika_bin.clone());
            match find_program(&wanted, path_var.as_deref()) {
                Some(found) => {
                    let cli = NikaCli::new(found, loop_settings.server.clone(), loop_settings.token.clone(), LIMIT);
                    rows.push(said_with(stop_from_nika_row(Some(loop_settings.control_poll), &cli), "asked with the serve settings' nika program, server and token"));
                }
                None => rows.push(Row::warn(
                    "stop from Nanika",
                    format!("the serve settings' nika program ({}) was not found, so it could not be asked whether it knows \"run control\"", wanted.display()),
                    "install it, or fix \"nika_program\" in the serve settings; the loop cannot see a Stop from Nanika without it",
                )),
            }
        }
        None => {
            if let Some(program) = &nika_found {
                let cli = NikaCli::new(program.clone(), None, None, LIMIT);
                rows.push(said_with(stop_from_nika_row(None, &cli), "asked with your own Nanika settings; give --config to ask with the serve settings'"));
            }
        }
    }
    rows
}

/// Runs `nk doctor`: prints the rows (or JSON) and returns 0 when there is no problem, 1
/// otherwise.
pub(crate) fn run_doctor(args: &DoctorArgs, places: &Places) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let rows = gather(args, places, &|name| std::env::var(name).ok(), &cwd);
    if args.json {
        match serde_json::to_string_pretty(&rows) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("nk: cannot encode the rows: {e}");
                return 1;
            }
        }
    } else {
        println!("{}", rows_text(&rows));
    }
    i32::from(has_problem(&rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn the_codex_model_row_says_which_model_every_tier_gets_in_its_three_forms() {
        let set = codex_model_row(Some("gpt-6-luna"));
        assert_eq!((set.name.as_str(), set.status), ("codex model", Status::Ok));
        assert_eq!(set.detail, "every Codex tier uses `gpt-6-luna` (NK_CODEX_MODEL)");
        for unset in [None, Some(""), Some("  ")] {
            let row = codex_model_row(unset);
            assert_eq!((row.name.as_str(), row.status), ("codex model", Status::Ok), "{unset:?}");
            assert!(row.detail.contains("Codex uses the one in its own settings") && row.detail.contains("set NK_CODEX_MODEL to use another"), "{unset:?}: {}", row.detail);
        }
        let refused = codex_model_row(Some("gpt-Fable-9"));
        assert_eq!((refused.name.as_str(), refused.status), ("codex model", Status::Problem));
        assert!(refused.detail.contains("`gpt-Fable-9` is not allowed") && refused.detail.contains("fable"), "{}", refused.detail);
        assert!(refused.advice.as_deref().is_some_and(|a| a.contains("NK_CODEX_MODEL")), "{refused:?}");
    }

    fn prog<'a>(bin: &'a Path, optional: bool) -> Program<'a> {
        Program { name: "tool", bin, optional, variable: "NK_TOOL_BIN", needed_for: "nothing works without it" }
    }

    /// This process's environment, filtered the way a check's is: what a probe of a program that
    /// is no runtime would start with (the tests of the probes themselves give their own).
    fn plain_env() -> Vec<(OsString, OsString)> {
        inherited_env(std::env::vars_os(), None, &[])
    }

    /// A parent environment for the tests of the filter: no real variable is read or set.
    fn parent(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(name, value)| (OsString::from(name), OsString::from(value))).collect()
    }

    #[test]
    fn versions_are_found_in_the_usual_spellings() {
        assert_eq!(parse_version("2.1.322 (Claude Code)"), Some([2, 1, 322]));
        assert_eq!(parse_version("git version 2.50.1"), Some([2, 50, 1]));
        assert_eq!(parse_version("codex-cli 0.167.0"), Some([0, 167, 0]));
        assert_eq!(parse_version("GNU bash, version 3.2.57(1)-release (arm64)"), Some([3, 2, 57]));
        assert_eq!(parse_version("gh version 2.51.0 (2024-05-01)"), Some([2, 51, 0]));
        assert_eq!(parse_version("v1.2.3-beta"), Some([1, 2, 3]));
        assert_eq!(parse_version("no numbers here"), None);
        assert_eq!(parse_version("1.2"), None);
        assert!(parse_version("2.1.322").unwrap() >= parse_version("2.1.314").unwrap());
        assert!(parse_version("2.1.9").unwrap() < parse_version("2.1.314").unwrap(), "numbers, not text");
    }

    #[test]
    fn a_program_is_found_by_path_or_by_the_path_variable() {
        let dir = tempfile::tempdir().unwrap();
        let tool = script(dir.path(), "tool", "#!/bin/sh\n", 0o755);
        script(dir.path(), "plain", "#!/bin/sh\n", 0o644);
        let path_var = format!("/nonexistent:{}", dir.path().display());
        assert_eq!(find_program(&tool, None), Some(tool.clone()), "a path is used as it is");
        assert_eq!(find_program(Path::new("tool"), Some(&path_var)), Some(tool));
        assert_eq!(find_program(Path::new("plain"), Some(&path_var)), None, "not executable");
        assert_eq!(find_program(Path::new("tool"), None), None);
        assert_eq!(find_program(&dir.path().join("missing"), None), None);
        assert_eq!(find_program(Path::new("tool"), Some("")), None);
    }

    #[test]
    fn a_version_is_read_with_a_time_limit_and_a_failure_is_explained() {
        let dir = tempfile::tempdir().unwrap();
        let good = script(dir.path(), "good", "#!/bin/sh\necho 'tool 1.2.3'\necho second\n", 0o755);
        assert_eq!(run_limited(&good, &["--version"], Duration::from_secs(5)), Ok("tool 1.2.3".to_string()));
        let on_stderr = script(dir.path(), "err", "#!/bin/sh\necho 'tool 9.9.9' >&2\n", 0o755);
        assert_eq!(run_limited(&on_stderr, &[], Duration::from_secs(5)), Ok("tool 9.9.9".to_string()));
        let both = script(dir.path(), "both", "#!/bin/sh\necho 'a warning' >&2\necho 'tool 4.5.6'\n", 0o755);
        assert_eq!(run_limited(&both, &[], Duration::from_secs(5)), Ok("tool 4.5.6".to_string()), "standard output wins over a warning on standard error");
        let failing = script(dir.path(), "bad", "#!/bin/sh\necho 'unknown flag' >&2\nexit 3\n", 0o755);
        assert_eq!(run_limited(&failing, &[], Duration::from_secs(5)), Err("exited with 3: unknown flag".to_string()));
        let hang = script(dir.path(), "hang", "#!/bin/sh\nexec sleep 30\n", 0o755);
        let started = Instant::now();
        let why = run_limited(&hang, &[], Duration::from_millis(300)).unwrap_err();
        assert!(why.contains("did not answer within"), "{why}");
        assert!(started.elapsed() < Duration::from_secs(5), "the child was killed at the limit");
        assert!(run_limited(&dir.path().join("none"), &[], Duration::from_secs(1)).unwrap_err().contains("could not be started"));
    }

    #[test]
    fn a_probe_is_given_the_variables_it_is_told_to_set() {
        let dir = tempfile::tempdir().unwrap();
        let echo = script(dir.path(), "echo-env", "#!/bin/sh\necho \"seen=$NK_DOCTOR_PROBE_SWITCH\"\n", 0o755);
        assert_eq!(run_limited_with(&echo, &[], &[("NK_DOCTOR_PROBE_SWITCH", "yes")], &plain_env(), Duration::from_secs(5)), Ok("seen=yes".to_string()));
        assert_eq!(run_limited(&echo, &[], Duration::from_secs(5)), Ok("seen=".to_string()), "none given, none set");
    }

    #[test]
    fn the_doctor_runs_claude_with_the_memory_switch_and_no_other_program() {
        assert_eq!(probe_env("claude"), vec![("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")]);
        for other in ["codex", "crew", "git", "gh", "bash"] {
            assert!(probe_env(other).is_empty(), "{other}");
        }
    }

    #[test]
    fn only_claude_and_codex_are_runtimes_to_the_doctors_probes() {
        assert_eq!(probe_runtime("claude"), Some(Runtime::Claude));
        assert_eq!(probe_runtime("codex"), Some(Runtime::Codex));
        for other in ["crew", "git", "gh", "bash", "tool"] {
            assert_eq!(probe_runtime(other), None, "{other}");
        }
    }

    #[test]
    fn a_probe_starts_with_only_what_the_filter_lets_through_and_nothing_else_of_this_process() {
        let dir = tempfile::tempdir().unwrap();
        // Prints the names of the variables it was started with, one per line.
        let names = script(dir.path(), "names", "#!/bin/sh\n/usr/bin/env\n", 0o755);
        let names_of = |program: &str, pass_env: &[String]| -> Vec<String> {
            let parent = parent(&[
                ("PATH", "/usr/bin:/bin"),
                ("PLAIN_NAME", "p"),
                ("MY_SECRET_TOKEN", "s3cret"),
                ("ANTHROPIC_API_KEY", "ak"),
                ("OPENAI_API_KEY", "ok"),
                ("DB_URL", "postgres://user:hunter2@host/db"),
            ]);
            let inherited = probe_inherited(program, pass_env, &parent);
            match run_probe(&names, &[], &probe_env(program), &inherited, Duration::from_secs(5)) {
                Probe::Exited { output, .. } => output.lines().filter_map(|l| l.split_once('=').map(|(name, _)| name.to_string())).collect(),
                _ => Vec::new(),
            }
        };
        let claude = names_of("claude", &[]);
        assert!(claude.contains(&"PLAIN_NAME".to_string()) && claude.contains(&"PATH".to_string()), "{claude:?}");
        assert!(claude.contains(&"ANTHROPIC_API_KEY".to_string()), "claude keeps its own key: {claude:?}");
        assert!(claude.contains(&"CLAUDE_CODE_DISABLE_AUTO_MEMORY".to_string()), "the doctor's own switch is set after the filter: {claude:?}");
        for dropped in ["MY_SECRET_TOKEN", "OPENAI_API_KEY", "DB_URL"] {
            assert!(!claude.contains(&dropped.to_string()), "{dropped} must not reach claude: {claude:?}");
        }
        let codex = names_of("codex", &[]);
        assert!(codex.contains(&"OPENAI_API_KEY".to_string()) && !codex.contains(&"ANTHROPIC_API_KEY".to_string()), "{codex:?}");
        assert!(!codex.contains(&"MY_SECRET_TOKEN".to_string()), "{codex:?}");
        let git = names_of("git", &[]);
        assert!(git.contains(&"PLAIN_NAME".to_string()), "{git:?}");
        for dropped in ["MY_SECRET_TOKEN", "ANTHROPIC_API_KEY", "OPENAI_API_KEY", "DB_URL"] {
            assert!(!git.contains(&dropped.to_string()), "{dropped} must not reach a program that is no runtime: {git:?}");
        }
        let passed = names_of("claude", &["MY_SECRET_TOKEN".to_string()]);
        assert!(passed.contains(&"MY_SECRET_TOKEN".to_string()), "a name the person let through arrives: {passed:?}");
    }

    #[test]
    fn the_version_probe_of_each_program_uses_the_filtered_environment_and_the_pass_env_names() {
        let dir = tempfile::tempdir().unwrap();
        // Says whether the secret arrived, in the one line a version probe reads.
        let tool = script(dir.path(), "tool", "#!/bin/sh\nif [ -n \"$MY_SECRET_TOKEN\" ]; then echo 'tool LEAKED'; else echo 'tool 1.2.3'; fi\n", 0o755);
        let parent = parent(&[("PATH", "/usr/bin:/bin"), ("MY_SECRET_TOKEN", "s3cret")]);
        for program in ["claude", "codex", "git", "gh", "bash", "crew"] {
            assert_eq!(probe_version(&tool, program, &[], &parent, Duration::from_secs(5)), Ok("tool 1.2.3".to_string()), "{program}");
        }
        assert_eq!(
            probe_version(&tool, "claude", &["MY_SECRET_TOKEN".to_string()], &parent, Duration::from_secs(5)),
            Ok("tool LEAKED".to_string()),
            "the person let this name through, so every worker (and so the doctor's probe) gets it"
        );
    }

    #[test]
    fn the_codex_settings_probe_starts_with_the_codex_environment_and_never_a_secret() {
        let dir = tempfile::tempdir().unwrap();
        let codex = script(
            dir.path(),
            "codex",
            "#!/bin/sh\nif [ -n \"$MY_SECRET_TOKEN\" ]; then echo 'secret arrived' >&2; exit 1; fi\nif [ -z \"$OPENAI_API_KEY\" ]; then echo 'codex key missing' >&2; exit 1; fi\necho 'No prompt provided via stdin.' >&2\nexit 1\n",
            0o755,
        );
        let parent = parent(&[("PATH", "/usr/bin:/bin"), ("MY_SECRET_TOKEN", "s3cret"), ("OPENAI_API_KEY", "ok")]);
        let row = codex_settings_row(&codex, &probe_inherited("codex", &[], &parent), Duration::from_secs(5));
        assert_eq!(row.status, Status::Ok, "the secret was filtered out and codex's own key kept: {row:?}");
    }

    #[test]
    fn the_doctor_says_workers_run_without_the_persons_memory() {
        let row = memory_row();
        assert_eq!((row.name.as_str(), row.status), ("worker memory", Status::Ok));
        assert!(row.advice.is_none());
        assert!(row.detail.starts_with("workers run without your memory"), "{}", row.detail);
        assert!(row.detail.contains("CLAUDE_CODE_DISABLE_AUTO_MEMORY=1"), "{}", row.detail);
    }

    #[test]
    fn the_environment_row_names_what_is_dropped_and_what_is_let_through_for_workers_and_checks() {
        let claude = EnvReport {
            dropped: vec!["CREW_TOKEN".into(), "OPENAI_API_KEY".into(), "PIP_INDEX".into()],
            dropped_for_value: vec!["PIP_INDEX".into()],
            let_through: vec!["ANTHROPIC_API_KEY".into(), "GH_TOKEN".into()],
        };
        let codex = EnvReport { dropped: vec!["CREW_TOKEN".into(), "PIP_INDEX".into()], dropped_for_value: vec!["PIP_INDEX".into()], let_through: vec!["GH_TOKEN".into()] };
        let check = EnvReport {
            dropped: vec!["ANTHROPIC_API_KEY".into(), "CREW_TOKEN".into(), "PIP_INDEX".into()],
            dropped_for_value: vec!["PIP_INDEX".into()],
            let_through: Vec::new(),
        };
        let row = env_row(&claude, &codex, &check);
        assert_eq!((row.name.as_str(), row.status), ("worker environment", Status::Ok));
        assert!(row.advice.is_none(), "it stays ok");
        assert!(row.detail.contains("workers and checks do not inherit variables"), "{}", row.detail);
        assert!(row.detail.contains("a check gets the same rule as a worker, with no runtime key"), "{}", row.detail);
        assert!(row.detail.contains("For claude workers, 3 not passed (CREW_TOKEN, OPENAI_API_KEY, PIP_INDEX); let through anyway: ANTHROPIC_API_KEY, GH_TOKEN"), "{}", row.detail);
        assert!(row.detail.contains("For codex workers, 2 not passed (CREW_TOKEN, PIP_INDEX); let through anyway: GH_TOKEN"), "{}", row.detail);
        assert!(row.detail.contains("For checks, 3 not passed (ANTHROPIC_API_KEY, CREW_TOKEN, PIP_INDEX); let through anyway: none"), "{}", row.detail);
        assert!(
            row.detail.contains("whose value is an address with a password in it are dropped for that reason alone (the value is never shown): PIP_INDEX."),
            "named once, not once per program: {}",
            row.detail
        );
        assert!(row.detail.contains("--pass-env NAME") && row.detail.contains("\"pass_env\"") && row.detail.contains("NK_PASS_ENV"), "{}", row.detail);
        assert!(
            row.detail.contains("a check is a command run as you, outside the wall that confines a worker's tools; with the sandbox on it cannot READ the paths a worker cannot (a denylist: a sign-in that is on no list is readable), and it can still write wherever you can and use the network; only its environment is filtered"),
            "{}",
            row.detail
        );
    }

    #[test]
    fn the_environment_row_says_none_when_nothing_was_dropped_for_its_value_and_never_shows_a_value() {
        let quiet = EnvReport::default();
        let row = env_row(&quiet, &quiet, &quiet);
        assert!(row.detail.contains("(the value is never shown): none."), "{}", row.detail);
        assert!(row.detail.contains("For checks, 0 not passed (none); let through anyway: none"), "{}", row.detail);
    }

    #[test]
    fn a_hidden_list_that_cannot_be_made_is_a_problem_row_that_says_which_folder() {
        let row = hidden_list_problem("cannot list /h/.claude to decide which of its files a worker must not read (permission denied)");
        assert_eq!((row.name.as_str(), row.status), ("unreadable paths", Status::Problem));
        assert!(row.detail.contains("/h/.claude") && row.advice.as_deref().unwrap_or("").contains("fix the folder's permissions"), "{row:?}");
    }

    #[test]
    fn a_missing_program_is_a_warning_when_optional_and_a_problem_when_required() {
        let bin = Path::new("tool");
        let optional = program_row(&prog(bin, true), None, None);
        assert_eq!(optional.status, Status::Warn);
        assert!(optional.detail.contains("not found") && optional.advice.unwrap().contains("NK_TOOL_BIN"));
        let required = program_row(&prog(bin, false), None, None);
        assert_eq!(required.status, Status::Problem);
        assert!(required.advice.unwrap().contains("nothing works without it"));
    }

    #[test]
    fn a_found_program_shows_where_and_which_version_and_a_silent_one_is_a_warning() {
        let bin = Path::new("tool");
        let path = Path::new("/usr/bin/tool");
        let ok = program_row(&prog(bin, false), Some(path), Some(&Ok("tool 1.2.3".to_string())));
        assert_eq!((ok.status, ok.detail.as_str()), (Status::Ok, "/usr/bin/tool (tool 1.2.3)"));
        let silent = program_row(&prog(bin, false), Some(path), Some(&Err("did not answer within 5 seconds".to_string())));
        assert_eq!(silent.status, Status::Warn);
        assert!(silent.detail.contains("was found but `--version` did not answer"), "{}", silent.detail);
    }

    #[test]
    fn claude_must_be_new_enough_only_when_the_sandbox_is_on() {
        let base = || Row::ok("claude", "/bin/claude (2.1.322 (Claude Code))");
        let fine = claude_version_row(base(), Some("2.1.322 (Claude Code)"), "2.1.314", true);
        assert_eq!(fine.status, Status::Ok);
        assert!(fine.detail.contains("the sandbox needs 2.1.314 or newer"), "{}", fine.detail);
        let exactly = claude_version_row(base(), Some("2.1.314"), "2.1.314", true);
        assert_eq!(exactly.status, Status::Ok, "the minimum itself is enough");
        let old = claude_version_row(base(), Some("2.1.300 (Claude Code)"), "2.1.314", true);
        assert_eq!(old.status, Status::Problem);
        assert!(old.advice.unwrap().contains("--sandbox off"));
        let old_but_off = claude_version_row(base(), Some("2.1.300"), "2.1.314", false);
        assert_eq!(old_but_off.status, Status::Ok);
        assert!(old_but_off.detail.contains("not needed: the sandbox is off"));
        let unreadable = claude_version_row(base(), Some("who knows"), "2.1.314", true);
        assert_eq!(unreadable.status, Status::Warn);
        let untouched = claude_version_row(base(), None, "2.1.314", true);
        assert_eq!(untouched, base(), "no version to compare leaves the row as it was");
    }

    // ---- Codex's own settings

    /// A fake `codex` that records its arguments and what it was given on standard input in
    /// `dir`, then prints `body` and exits `code`.
    fn fake_codex(dir: &Path, body: &str, code: i32) -> PathBuf {
        let text = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{d}/args'\ncat > '{d}/stdin'\n{body}\nexit {code}\n",
            d = dir.display()
        );
        script(dir, "codex", &text, 0o755)
    }

    #[test]
    fn codex_that_stops_at_the_missing_prompt_has_settings_that_are_fine() {
        let dir = tempfile::tempdir().unwrap();
        let codex = fake_codex(dir.path(), "echo 'Reading prompt from stdin...' >&2\necho 'No prompt provided via stdin.' >&2", 1);
        let row = codex_settings_row(&codex, &plain_env(), Duration::from_secs(5));
        assert_eq!((row.name.as_str(), row.status), ("codex settings", Status::Ok), "{row:?}");
        assert!(row.advice.is_none());
    }

    #[test]
    fn the_codex_check_is_given_no_prompt_and_nothing_on_standard_input() {
        let dir = tempfile::tempdir().unwrap();
        let codex = fake_codex(dir.path(), "echo 'No prompt provided via stdin.' >&2", 1);
        codex_settings_row(&codex, &plain_env(), Duration::from_secs(5));
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert_eq!(args, "exec\n--strict-config\n", "exactly these two arguments: no prompt, no `-` to read one");
        assert_eq!(std::fs::read(dir.path().join("stdin")).unwrap().len(), 0, "standard input is closed, so no prompt can arrive");
        assert_eq!(CODEX_SETTINGS_ARGS, ["exec", "--strict-config"]);
    }

    #[test]
    fn codex_that_refuses_a_setting_is_a_problem_that_quotes_the_first_line_of_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let codex = fake_codex(
            dir.path(),
            "echo 'Reading prompt from stdin...' >&2\necho 'Error loading config.toml: unknown configuration field `shell_zdotdir`' >&2\necho 'in /home/example/.codex/config.toml:12' >&2",
            1,
        );
        let row = codex_settings_row(&codex, &plain_env(), Duration::from_secs(5));
        assert_eq!(row.status, Status::Problem, "{row:?}");
        assert_eq!(row.detail, "Codex refused your settings: Error loading config.toml: unknown configuration field `shell_zdotdir`");
        let advice = row.advice.unwrap();
        assert!(advice.contains("fix that field") && advice.contains("~/.codex/config.toml") && advice.contains("--sandbox off for Codex missions"), "{advice}");
        assert!(!row.detail.contains("12"), "only the first line");
    }

    #[test]
    fn a_codex_that_hangs_or_cannot_start_or_says_nothing_is_a_warning_not_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let hang = script(dir.path(), "hang", "#!/bin/sh\nexec sleep 30\n", 0o755);
        let started = Instant::now();
        let row = codex_settings_row(&hang, &plain_env(), Duration::from_millis(300));
        assert_eq!(row.status, Status::Warn);
        assert!(row.detail.contains("did not answer within"), "{}", row.detail);
        assert!(started.elapsed() < Duration::from_secs(5), "the child was killed at the limit");
        assert_eq!(codex_settings_row(&dir.path().join("missing"), &plain_env(), Duration::from_secs(1)).status, Status::Warn);
        let silent = fake_codex(dir.path(), "", 0);
        let row = codex_settings_row(&silent, &plain_env(), Duration::from_secs(5));
        assert_eq!(row.status, Status::Warn, "{row:?}");
        assert!(row.detail.contains("printed nothing"), "{}", row.detail);
    }

    #[test]
    fn a_long_error_line_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let codex = fake_codex(dir.path(), &format!("echo '{}' >&2", "e".repeat(500)), 1);
        let row = codex_settings_row(&codex, &plain_env(), Duration::from_secs(5));
        assert_eq!(row.status, Status::Problem);
        assert!(row.detail.chars().count() < 260 && row.detail.ends_with('…'), "{}", row.detail);
    }

    #[test]
    fn a_folder_that_can_be_written_is_ok_and_one_that_cannot_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let ok = folder_row("runs folder", dir.path(), true, "--runs-dir");
        assert_eq!(ok.status, Status::Ok);
        assert!(ok.detail.ends_with("(writable)"), "{}", ok.detail);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "the temp file was removed");
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let bad = folder_row("runs folder", &locked, true, "--runs-dir or NK_RUNS_DIR");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(bad.status, Status::Problem, "{bad:?}");
        assert!(bad.advice.unwrap().contains("NK_RUNS_DIR"));
    }

    #[test]
    fn a_folder_that_does_not_exist_yet_is_judged_by_the_folder_that_would_hold_it() {
        let dir = tempfile::tempdir().unwrap();
        let row = folder_row("runs folder", &dir.path().join("a/b/runs"), true, "--runs-dir");
        assert_eq!(row.status, Status::Ok);
        assert!(row.detail.contains("does not exist yet; the first run makes it"), "{}", row.detail);
        assert!(!dir.path().join("a").exists(), "nothing was made");
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(folder_row("runs folder", &file, true, "--runs-dir").status, Status::Problem);
        let read_only = folder_row("personas folder", &dir.path().join("none"), false, "--personas-dir");
        assert_eq!(read_only.status, Status::Warn);
        assert_eq!(folder_row("personas folder", dir.path(), false, "--personas-dir").status, Status::Ok);
    }

    #[test]
    fn the_skills_folders_are_ok_when_one_exists_and_a_warning_when_none_does() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().to_path_buf();
        let gone = dir.path().join("gone");
        let row = skills_row(&[here.clone(), gone.clone()]);
        assert_eq!(row.status, Status::Ok);
        assert!(row.detail.starts_with("1 of 2 exist"), "{}", row.detail);
        assert_eq!(skills_row(&[gone]).status, Status::Warn);
        assert_eq!(skills_row(&[]).status, Status::Warn);
    }

    #[test]
    fn the_budget_row_reads_nk_budget() {
        let env = |value: Option<&'static str>| move |name: &str| if name == "NK_BUDGET" { value.map(str::to_string) } else { None };
        assert_eq!(budget_row(&env(None)).detail, "no limit (give one with --budget, or NK_BUDGET)");
        assert_eq!(budget_row(&env(Some("2.5"))).detail, "$2.50 per run (from NK_BUDGET)");
        let bad = budget_row(&env(Some("lots")));
        assert_eq!(bad.status, Status::Problem);
        assert!(bad.detail.starts_with("NK_BUDGET: not a positive amount"), "{}", bad.detail);
    }

    #[test]
    fn a_named_price_file_must_be_valid() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("prices.json");
        std::fs::write(&good, r#"{"m":{"input":1,"output":2,"cache_read":0.1,"cache_write":1.25}}"#).unwrap();
        let row = prices_row(&good);
        assert_eq!(row.status, Status::Ok);
        assert!(row.detail.contains("1 models priced"), "{}", row.detail);
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{ nope").unwrap();
        assert_eq!(prices_row(&bad).status, Status::Problem);
        assert_eq!(prices_row(&dir.path().join("missing.json")).status, Status::Problem);
    }

    fn report(sandbox: &str) -> ConfinementReport {
        ConfinementReport {
            runtime: Runtime::Claude,
            workspace: "/repo".into(),
            sandbox: sandbox.to_string(),
            temp_folders: vec!["/tmp".into()],
            writable_folders: vec!["/build".into()],
            tool_caches: vec!["/h/.npm".into()],
            skipped_caches: vec!["/h (the home folder)".to_string()],
            unreadable_paths: vec!["/h/.ssh".into()],
            git_denied_paths: vec![],
            min_claude_version: "2.1.314".to_string(),
            version_checked: true,
        }
    }

    #[test]
    fn the_sandbox_rows_say_each_part_of_the_description() {
        // Codex's older sandbox hides nothing from reads, so its report lists no unreadable path.
        let mut old_codex = report("workspace-write");
        old_codex.unreadable_paths.clear();
        let rows = sandbox_rows(true, &report("confined"), &old_codex, Path::new("/repo"), &[]);
        let by_name = |name: &str| rows.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("no row {name}: {rows:?}"));
        assert_eq!(
            by_name("sandbox").detail,
            "on: claude writers are confined, codex writers are in Codex's older workspace-write sandbox (they can read everything)"
        );
        // In a permission profile Codex hides the same paths, and the row says so.
        let profile_rows = sandbox_rows(true, &report("confined"), &report("permission-profile"), Path::new("/repo"), &[]);
        let unreadable = profile_rows.iter().find(|r| r.name == "unreadable paths").unwrap_or_else(|| panic!("no row: {profile_rows:?}"));
        assert!(unreadable.detail.contains("hidden from claude and codex writers") && unreadable.detail.contains("/h/.ssh"), "{}", unreadable.detail);
        assert!(by_name("writable folders").detail.contains("the temp folders (/tmp) and 1 extra: /build"));
        assert!(by_name("tool caches").detail.contains("1 found") && by_name("tool caches").detail.contains("/h/.npm"));
        assert_eq!(by_name("caches skipped").status, Status::Warn);
        assert!(by_name("unreadable paths").detail.contains("/h/.ssh") && by_name("unreadable paths").detail.contains("codex worker can read everything"));
        assert!(by_name("git paths denied").detail.contains("only a linked worktree gets them"));
        let missing = rows.iter().find(|r| r.name == "writable folder").expect("the extra folder does not exist");
        assert_eq!(missing.status, Status::Warn);
        assert!(missing.detail.contains("/build does not exist"));
    }

    #[test]
    fn the_unreadable_paths_row_lists_every_path_and_says_read_only_workers_get_the_same_list() {
        let mut claude = report("confined");
        claude.unreadable_paths = ["/h/.ssh", "/h/.claude/projects", "/h/.codex/sessions", "/h/.config/crew", "/h/.alluka/secrets"].iter().map(PathBuf::from).collect();
        let mut codex = report("permission-profile");
        codex.unreadable_paths = claude.unreadable_paths.clone();
        let rows = sandbox_rows(true, &claude, &codex, Path::new("/repo"), &[]);
        let row = rows.iter().find(|r| r.name == "unreadable paths").unwrap();
        for path in ["/h/.ssh", "/h/.claude/projects", "/h/.codex/sessions", "/h/.config/crew", "/h/.alluka/secrets"] {
            assert!(row.detail.contains(path), "{path} missing: {}", row.detail);
        }
        assert!(row.detail.starts_with("5 hidden from claude and codex writers, and from read-only workers (reviewers, the planner): "), "{}", row.detail);
    }

    #[test]
    fn the_unreadable_paths_row_lists_the_fresh_hidden_list_with_the_other_runs_workspaces() {
        // The doctor's list is `hidden_now()`: the home folder listed again, and every entry of a
        // worktrees folder (no attempt is running, so none is the attempt's own).
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(home.path().join(".claude/history.jsonl"), "").unwrap();
        let worktrees = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(worktrees.path().join("run_other")).unwrap();
        let mut config = WorkerConfig {
            hidden_home: Some(home.path().to_path_buf()),
            worktrees_dir: Some(worktrees.path().to_path_buf()),
            unreadable_paths: Vec::new(),
            discover_tool_caches: false,
            ..WorkerConfig::default()
        };
        config.unreadable_paths = config.hidden_now().unwrap();
        let claude = confinement_report(&config, Path::new("/repo"), Runtime::Claude);
        let codex = confinement_report(&config, Path::new("/repo"), Runtime::Codex);
        let rows = sandbox_rows(true, &claude, &codex, Path::new("/repo"), &[]);
        let row = rows.iter().find(|r| r.name == "unreadable paths").unwrap();
        assert!(row.detail.contains("history.jsonl") && row.detail.contains("run_other"), "{}", row.detail);
        assert_eq!(row.status, Status::Ok);
    }

    #[test]
    fn denied_git_paths_are_listed_and_a_setting_note_is_a_warning() {
        let mut claude = report("confined");
        claude.git_denied_paths = vec!["/src/.git/refs".into(), "/src/.git/HEAD".into()];
        claude.writable_folders.clear();
        let rows = sandbox_rows(true, &claude, &report("workspace-write"), Path::new("/repo"), &["/x is not on the list".to_string()]);
        let git = rows.iter().find(|r| r.name == "git paths denied").unwrap();
        assert!(git.detail.starts_with("/src/.git/refs, /src/.git/HEAD"), "{}", git.detail);
        assert!(rows.iter().any(|r| r.name == "sandbox setting" && r.status == Status::Warn && r.detail == "/x is not on the list"));
        assert!(!rows.iter().any(|r| r.name == "writable folder"), "no extra folders, nothing missing");
    }

    #[test]
    fn with_the_sandbox_off_one_loud_warning_replaces_the_details() {
        let rows = sandbox_rows(false, &report("off"), &report("off"), Path::new("/repo"), &[]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, Status::Warn);
        assert!(rows[0].detail.starts_with("OFF:"), "{}", rows[0].detail);
        assert!(rows[0].advice.as_deref().unwrap().contains("--sandbox on"));
    }

    #[test]
    fn the_text_has_a_line_per_row_the_advice_under_it_and_totals_at_the_end() {
        let rows = vec![Row::ok("git", "/usr/bin/git (git version 2.50.1)"), Row::warn("codex", "not found", "install it"), Row::problem("claude", "not found", "install it")];
        let text = rows_text(&rows);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("ok       git") && lines[0].ends_with("(git version 2.50.1)"), "{text}");
        assert!(lines[1].starts_with("warn     codex") && lines[2].trim_start().starts_with("-> install it"), "{text}");
        assert!(lines[3].starts_with("PROBLEM  claude"), "{text}");
        assert_eq!(*lines.last().unwrap(), "1 problem to fix first; 1 warning");
        assert!(has_problem(&rows) && !has_problem(&rows[..2]));
        assert_eq!(rows_text(&rows[..1]).lines().last(), Some("all 1 checks are ok"));
        assert_eq!(rows_text(&rows[..2]).lines().last(), Some("no problems; 1 warning"));
    }

    #[test]
    fn rows_are_json_with_snake_case_statuses() {
        let json = serde_json::to_string(&[Row::warn("codex", "not found", "install it")]).unwrap();
        assert_eq!(json, r#"[{"name":"codex","status":"warn","detail":"not found","advice":"install it"}]"#);
        assert!(serde_json::to_string(&Row::ok("a", "b")).unwrap().contains(r#""advice":null"#));
    }

    // ---- round 6: what was added to the hidden list, and why

    #[test]
    fn the_hidden_by_request_row_says_where_each_added_path_came_from_and_the_one_exception() {
        let from_flags = [PathBuf::from("/a/flag-secret")];
        let from_env = [PathBuf::from("/b/env-secret"), PathBuf::from("/c/other")];
        let row = hide_row(&from_flags, &from_env, None);
        assert_eq!((row.name.as_str(), row.status), ("hidden by request", Status::Ok));
        assert!(row.detail.contains("from --hide: /a/flag-secret") && row.detail.contains("from NK_HIDE: /b/env-secret, /c/other"), "{}", row.detail);
        assert!(row.detail.contains("except that a path that is the worker's own workspace, or above it, is opened for that worker"), "{}", row.detail);
        let nothing = hide_row(&[], &[], None);
        assert!(nothing.detail.starts_with("nothing was added with --hide or NK_HIDE") && nothing.detail.contains("--config FILE"), "{}", nothing.detail);
        assert!(nothing.detail.contains("is opened for that worker"), "the exception is said even when nothing was added: {}", nothing.detail);
    }

    #[test]
    fn the_hidden_by_request_row_lists_the_serve_settings_own_files_with_why_and_its_hide_list() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("serve.json");
        std::fs::write(&file, r#"{"agent": "nk", "state_file": "/state/serve-state.json", "hide": ["/extra/one", "/extra/two"]}"#).unwrap();
        let settings = load_settings(&file, Some(dir.path())).unwrap();
        let row = hide_row(&[], &[], Some((&file, &settings)));
        assert!(row.detail.contains(&format!("from the serve settings {}", file.display())), "{}", row.detail);
        assert!(row.detail.contains(&format!("{} (the settings file of this loop", file.display())), "{}", row.detail);
        assert!(row.detail.contains("/state/serve-state.json (the loop's state file)"), "{}", row.detail);
        assert!(row.detail.contains("its \"hide\" list /extra/one, /extra/two"), "{}", row.detail);
    }

    fn args_with(config: Option<PathBuf>, hide: &[&str]) -> DoctorArgs {
        DoctorArgs {
            repo: None,
            json: false,
            sandbox: SandboxFlags { hide: hide.iter().map(PathBuf::from).collect(), ..SandboxFlags::default() },
            config,
            workers: false,
        }
    }

    fn quiet_places(dir: &Path) -> Places {
        Places {
            runs_dir: dir.join("runs"),
            worktrees_dir: dir.join("worktrees"),
            personas_dir: dir.join("personas"),
            skills_dirs: vec![],
            prices_file: None,
            claude_bin: dir.join("no-claude"),
            codex_bin: dir.join("no-codex"),
            nika_bin: dir.join("no-crew"),
            git_bin: dir.join("no-git"),
            gh_bin: dir.join("no-gh"),
        }
    }

    #[test]
    fn the_doctor_row_follows_the_flags_the_environment_and_a_serve_settings_file_given_with_config() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("serve.json");
        std::fs::write(&file, r#"{"agent": "nk", "state_file": "/state/serve-state.json", "hide": ["/from/settings"]}"#).unwrap();
        let env = |name: &str| match name {
            "HOME" => Some(dir.path().display().to_string()),
            "NK_HIDE" => Some("/from/env".to_string()),
            "PATH" => Some(String::new()),
            _ => None,
        };
        let rows = gather(&args_with(Some(file.clone()), &["/from/flag"]), &quiet_places(dir.path()), &env, dir.path());
        let row = rows.iter().find(|r| r.name == "hidden by request").unwrap_or_else(|| panic!("no row: {rows:?}"));
        for piece in ["from --hide: /from/flag", "from NK_HIDE: /from/env", "/state/serve-state.json", "\"hide\" list /from/settings"] {
            assert!(row.detail.contains(piece), "`{piece}` missing: {}", row.detail);
        }
        // The doctor's own list of unreadable paths holds them too, as the loop's workers' does.
        let unreadable = rows.iter().find(|r| r.name == "unreadable paths").map(|r| r.detail.clone()).unwrap_or_default();
        for path in ["/from/flag", "/from/env", "/from/settings", "/state/serve-state.json"] {
            assert!(unreadable.contains(path), "{path} is not on the unreadable list: {unreadable}");
        }
        assert!(unreadable.contains(&file.display().to_string()), "the settings file itself is hidden: {unreadable}");
    }

    #[test]
    fn a_serve_settings_file_that_cannot_be_read_is_a_problem_row_and_the_doctor_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let env = |name: &str| (name == "HOME").then(|| dir.path().display().to_string());
        let rows = gather(&args_with(Some(dir.path().join("missing.json")), &[]), &quiet_places(dir.path()), &env, dir.path());
        let row = rows.iter().find(|r| r.name == "serve settings").unwrap_or_else(|| panic!("no row: {rows:?}"));
        assert_eq!(row.status, Status::Problem);
        assert!(row.detail.contains("missing.json") && row.detail.contains("cannot be read"), "{}", row.detail);
        assert!(rows.iter().any(|r| r.name == "hidden by request"), "the other rows are still there");
    }

    // ---- round 7: what is left in text, the known limit, and the list for the folder asked about

    #[test]
    fn the_values_left_in_text_row_names_the_variables_whose_values_are_too_short_and_never_a_value() {
        let row = short_values_row(parent(&[("NK_NOTE", "plan"), ("AWS_REGION", "eu-west"), ("GH_TOKEN", "ghp_0123456789abcdef"), ("HOME", "/Users/example")]));
        assert_eq!((row.name.as_str(), row.status), ("values left in text", Status::Ok));
        assert!(row.detail.contains("2 variables the rules drop hold a value shorter than 8 characters"), "{}", row.detail);
        assert!(row.detail.contains("AWS_REGION, NK_NOTE"), "{}", row.detail);
        for never in ["plan", "eu-west", "ghp_0123456789abcdef", "/Users/example"] {
            assert!(!row.detail.contains(never), "a value is shown: {}", row.detail);
        }
        assert!(row.detail.contains("A password in an address and a secret value in a query are masked whatever their length"), "{}", row.detail);
        let one = short_values_text(parent(&[("NK_NOTE", "plan")]));
        assert!(one.starts_with("1 variable the rules drop holds a value shorter than 8"), "{one}");
        let none = short_values_text(parent(&[("HOME", "/h"), ("GH_TOKEN", "ghp_0123456789abcdef")]));
        assert!(none.starts_with("every value the rules drop is 8 characters or longer"), "{none}");
    }

    #[test]
    fn the_known_limit_of_the_wall_is_said_in_the_doctors_rows() {
        let row = known_limit_row();
        assert_eq!((row.name.as_str(), row.status), ("known limit", Status::Ok));
        assert!(row.detail.contains("a worker runs as you and is signed in as you") && row.detail.contains("system keychain"), "{}", row.detail);
        assert!(row.detail.contains("against accidents, not against a worker that sets out to steal"), "{}", row.detail);
        let dir = tempfile::tempdir().unwrap();
        let env = |name: &str| (name == "HOME").then(|| dir.path().display().to_string());
        let rows = gather(&args_with(None, &[]), &quiet_places(dir.path()), &env, dir.path());
        assert!(rows.iter().any(|r| r.name == "known limit") && rows.iter().any(|r| r.name == "values left in text"), "{rows:?}");
    }

    #[test]
    fn the_unreadable_paths_the_doctor_lists_are_made_for_the_folder_it_is_asked_about_so_a_workers_own_workspace_is_not_listed() {
        // The doctor is asked about a worktree of a run: a worker working in it can read it, and
        // the way down to it, so the doctor must not list them as hidden. Another run's workspace
        // beside it is hidden.
        let home = tempfile::tempdir().unwrap();
        let h = home.path().canonicalize().unwrap();
        let own = h.join(".alluka/engine/worktrees/run_a/repo");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(h.join(".alluka/engine/worktrees/run_b/repo")).unwrap();
        std::fs::create_dir_all(h.join(".alluka/vault")).unwrap();
        let places = Places { worktrees_dir: h.join(".alluka/engine/worktrees"), runs_dir: h.join(".alluka/engine/runs"), ..quiet_places(&h) };
        let env = |name: &str| (name == "HOME").then(|| h.display().to_string());
        let args = DoctorArgs { repo: Some(own.clone()), ..args_with(None, &[]) };
        let rows = gather(&args, &places, &env, &h);
        let unreadable = rows.iter().find(|r| r.name == "unreadable paths").map(|r| r.detail.clone()).unwrap_or_default();
        let listed = |path: &Path| unreadable.split(", ").any(|piece| piece.trim_end_matches([',', ' ']).ends_with(&path.display().to_string()));
        assert!(!listed(&own) && !listed(&h.join(".alluka/engine/worktrees/run_a")), "the worker's own workspace and the way to it are readable: {unreadable}");
        assert!(listed(&h.join(".alluka/engine/worktrees/run_b")), "another run's workspace is hidden: {unreadable}");
        assert!(listed(&h.join(".alluka/vault")), "{unreadable}");
    }

    // ---- a person's Stop in Nanika reaching this computer

    /// A `nika` whose `run control` prints `{}` ("knows"), ends with exit status 4 and one sentence
    /// (a server that is older: "old"), or fails for another reason ("down").
    fn nika_that(dir: &Path, how: &str) -> NikaCli {
        let body = match how {
            "knows" => "echo '{}'",
            "old" => "echo 'crew: this server does not know \"run control\": it is older than this nika, so it cannot do that yet' >&2; exit 4",
            _ => "echo 'crew: cannot reach the server' >&2; exit 1",
        };
        let program = script(dir, "crew", &format!("#!/bin/sh\n{body}\n"), 0o755);
        NikaCli::new(program, None, None, LIMIT)
    }

    #[test]
    fn the_stop_row_says_how_often_the_loop_asks_that_it_does_not_or_that_this_nika_cannot_be_asked() {
        let dir = tempfile::tempdir().unwrap();
        let knows = nika_that(dir.path(), "knows");
        let row = stop_from_nika_row(Some(Duration::from_secs(3)), &knows);
        assert_eq!((row.name.as_str(), row.status, row.detail.as_str()), ("stop from Nanika", Status::Ok, "asked every 3 s"));
        assert_eq!(stop_from_nika_row(Some(Duration::from_secs(10)), &knows).detail, "asked every 10 s", "the settings' own number");
        assert_eq!(stop_from_nika_row(None, &knows).detail, "asked every 3 s", "without settings the loop's default");
        let off = stop_from_nika_row(Some(Duration::ZERO), &knows);
        assert_eq!((off.status, off.detail.as_str()), (Status::Ok, "off"));

        let old_dir = tempfile::tempdir().unwrap();
        let old = stop_from_nika_row(Some(Duration::from_secs(3)), &nika_that(old_dir.path(), "old"));
        assert_eq!((old.status, old.detail.as_str()), (Status::Warn, "not available (this nika has no \"run control\")"));
        assert!(old.advice.as_deref().unwrap_or("").contains("upgrade the Nanika server"), "{old:?}");

        let down_dir = tempfile::tempdir().unwrap();
        let down = stop_from_nika_row(Some(Duration::from_secs(3)), &nika_that(down_dir.path(), "down"));
        assert_eq!((down.status, down.detail.as_str()), (Status::Ok, "asked every 3 s"), "an outage says nothing about whether the command exists");
    }

    #[test]
    fn a_row_says_whose_nika_it_was_asked_of_after_its_detail() {
        let said = said_with(Row::ok("stop from Nanika", "asked every 3 s"), "asked with your own Nanika settings");
        assert_eq!(said.detail, "asked every 3 s (asked with your own Nanika settings)");
    }
}
