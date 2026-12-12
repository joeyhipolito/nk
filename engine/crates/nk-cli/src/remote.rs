//! In the command line: checks that run on a machine that is not this Mac. The machine, the sending and the fallbacks are
//! `nk-remote`; this file is the wiring of a run (`checker_for`, `noting`), the three commands (`nk remote status|stop|check`), the line
//! `nk serve check` says, and the loop's look at an idle machine (`IdleTurns`, `start_idle_watch`).
//!
//! Everything here is off unless `remote.json` exists (`~/.alluka/engine/remote.json`, or `NK_REMOTE_CONFIG`): with no file no
//! program is started, no state is written and a run is wired as it always was.

use crate::commands::{EXIT_FAILED, EXIT_OK, EXIT_USAGE};
use crate::wiring::stderr_line;
use nk_check::ProcessChecker;
use nk_core::{CancelToken, Change, CheckSpec, Checker, Fault, MissionSpec, Outcome, RunId, Workspace, WorkspacePlace, Workspaces, now_ms};
use nk_remote::{Counts, IdleStop, MachineState, Remote, RemoteChecker, RemoteSettings, Repos, SlotUse, SlotView, Status, StopOutcome, There, scrub};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long `nk remote check` lets the command run when `--timeout-secs` is not given.
pub(crate) const DEFAULT_CHECK_SECS: u64 = 600;

/// How long `nk remote stop` waits for a check that is using the machine.
const STOP_WAIT: Duration = Duration::from_secs(120);

/// The loop looks at the machine at most this often.
const IDLE_EVERY_MS: u64 = 60_000;

/// The flags of `nk remote check`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteCheckArgs {
    /// `--repo`: the repository (its folder as it is on this Mac); the current folder when not given.
    pub repo: PathBuf,
    /// `--timeout-secs`: how long the command may run there.
    pub timeout_secs: u64,
    /// The command, word for word as written after `--`. Never empty.
    pub command: Vec<String>,
}

// ---------------------------------------------------------------------------------------------------------------- settings

/// The settings, read through `get` (the environment). `Ok(None)` is off. A file that is there and wrong is a fault that names the key.
pub(crate) fn settings_in(get: &dyn Fn(&str) -> Option<String>) -> Outcome<Option<Arc<RemoteSettings>>> {
    RemoteSettings::load(get).map(|found| found.map(Arc::new))
}

/// The file the settings are looked for in, for the words of `nk remote status` when there is none.
pub(crate) fn settings_path(get: &dyn Fn(&str) -> Option<String>) -> String {
    match (get(nk_remote::CONFIG_VAR).filter(|v| !v.is_empty()), get("HOME").filter(|h| !h.is_empty())) {
        (Some(path), _) => path,
        (None, Some(home)) => Path::new(&home).join(".alluka").join("engine").join(nk_remote::FILE).display().to_string(),
        (None, None) => format!("~/.alluka/engine/{}", nk_remote::FILE),
    }
}

fn real_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

// ---------------------------------------------------------------------------------------------------------------- wiring

/// The checker of a run: `process` as it is when remote checks are off, and a [`RemoteChecker`] holding it when `remote.json` exists.
/// The second value is where the run's workspaces must be noted (see [`noting`]); it is `None` when remote checks are off.
/// A `remote.json` that is wrong is a fault that names the key, before anything is built.
pub(crate) fn checker_for(process: ProcessChecker, get: &dyn Fn(&str) -> Option<String>) -> Outcome<(Arc<dyn Checker>, Option<Repos>)> {
    match settings_in(get)? {
        None => Ok((Arc::new(process), None)),
        Some(settings) => {
            let repos = Repos::default();
            let checker = RemoteChecker::new(process, Remote::new(settings), repos.clone());
            Ok((Arc::new(checker), Some(repos)))
        }
    }
}

/// [`checker_for`] with the real environment.
pub(crate) fn checker_from_env(process: ProcessChecker) -> Outcome<(Arc<dyn Checker>, Option<Repos>)> {
    checker_for(process, &real_env)
}

/// The workspaces, told to `repos` as they are made, so that a check finds the repository its workspace is a copy of.
/// With `None` the workspaces are returned as they are.
pub(crate) fn noting(inner: Arc<dyn Workspaces>, repos: Option<Repos>) -> Arc<dyn Workspaces> {
    match repos {
        Some(repos) => Arc::new(RepoNoting { inner, repos }),
        None => inner,
    }
}

/// Workspaces that say, for each one made, which repository it is for.
struct RepoNoting {
    inner: Arc<dyn Workspaces>,
    repos: Repos,
}

impl Workspaces for RepoNoting {
    fn prepare(&self, run: &RunId, spec: &MissionSpec) -> Outcome<Workspace> {
        let workspace = self.inner.prepare(run, spec)?;
        if let Some(repo) = &spec.repo {
            self.repos.note(&workspace.path, repo);
        }
        Ok(workspace)
    }
    fn record(&self, workspace: &Workspace, message: &str) -> Outcome<Option<Change>> {
        self.inner.record(workspace, message)
    }
    fn release(&self, workspace: &Workspace, discard: bool) -> Outcome<()> {
        self.inner.release(workspace, discard)
    }
    fn discard_changes(&self, workspace: &Workspace) -> Outcome<bool> {
        self.inner.discard_changes(workspace)
    }
    fn tracked_changed(&self, workspace: &Workspace) -> Outcome<bool> {
        self.inner.tracked_changed(workspace)
    }
    fn place(&self, workspace: &Workspace, spec: &MissionSpec) -> Outcome<WorkspacePlace> {
        self.inner.place(workspace, spec)
    }
}

// ---------------------------------------------------------------------------------------------------------------- commands

fn say_out(text: &str) {
    let _ = writeln!(std::io::stdout(), "{text}");
}

/// The settings for a command that needs them: a refusal (exit 2) when they are wrong or there are none.
fn needed(get: &dyn Fn(&str) -> Option<String>) -> Result<Arc<RemoteSettings>, i32> {
    match settings_in(get) {
        Ok(Some(settings)) => Ok(settings),
        Ok(None) => {
            stderr_line(&format!("nk: remote checks are off: there is no {} (looked for {})", nk_remote::FILE, settings_path(get)));
            Err(EXIT_USAGE)
        }
        Err(fault) => {
            stderr_line(&format!("nk: {}", fault.message));
            Err(EXIT_USAGE)
        }
    }
}

/// `nk remote status`.
pub(crate) fn run_remote_status() -> i32 {
    match settings_in(&real_env) {
        Ok(None) => {
            say_out(&off_text(&settings_path(&real_env)));
            EXIT_OK
        }
        Ok(Some(settings)) => {
            let remote = Remote::new(settings);
            say_out(&status_text_with_slots(remote.settings(), &remote.status(), &remote.state().all_counts(), now_ms(), &remote.slot_views()));
            EXIT_OK
        }
        Err(fault) => {
            stderr_line(&format!("nk: {}", fault.message));
            EXIT_USAGE
        }
    }
}

/// What `nk remote status` says when there is no `remote.json`.
pub(crate) fn off_text(path: &str) -> String {
    format!("remote checks: off (no {} at {path}); every check runs on this Mac", nk_remote::FILE)
}

/// `5s`, `4m 10s`, `1h 2m 3s` (the room's way of saying a time).
fn human(ms: u64) -> String {
    nk_room::human(ms / 1000)
}

/// The compute units as the log and the notes say them.
fn units(value: f64) -> String {
    format!("{value:.2} compute units")
}

/// What `nk remote status` prints for settings that are there: the file, the machine, the balance, the last use, the pause, the idle
/// stop, each listed repository with its counts. Nothing of an account is in it. `now` is the time to judge by. (With no slots to say; the
/// command itself says them through [`status_text_with_slots`], and the earlier tests keep this form.)
#[cfg(test)]
pub(crate) fn status_text(settings: &RemoteSettings, status: &Status, counts: &[(String, Counts)], now: u64) -> String {
    status_text_with_slots(settings, status, counts, now, &[])
}

/// [`status_text`] with the slots: with `checks_at_once` 2 or more, after the machine's line comes `checks at once: N` and one line
/// for each slot, `slot 1: in use (nk <pid>)` or `slot 1: free`, and for each repository the slot holds a copy of, the workspace last put
/// there. With 1 there is no such line and the text is what it always was.
pub(crate) fn status_text_with_slots(settings: &RemoteSettings, status: &Status, counts: &[(String, Counts)], now: u64, slots: &[SlotView]) -> String {
    let mut lines = vec![format!("remote checks: on (settings: {})", settings.source.display())];
    let machine = match &status.machine {
        MachineState::Up(endpoint) => format!("up ({})", scrub(endpoint)),
        MachineState::Down => "not running".to_string(),
        MachineState::Unknown(why) => format!("unknown: {}", scrub(why)),
    };
    let memory = if settings.high_mem { "high memory" } else { "standard memory" };
    lines.push(format!("machine:       {} ({memory}); {machine}", settings.machine));
    if settings.checks_at_once >= 2 {
        lines.push(format!("checks at once: {}", settings.checks_at_once));
        for view in slots {
            let using = match &view.using {
                SlotUse::Free => "free".to_string(),
                SlotUse::InUse(Some(pid)) => format!("in use (nk {pid})"),
                SlotUse::InUse(None) => "in use".to_string(),
            };
            let copies: String = view.copies.iter().map(|(repo, workspace)| format!("; holds a copy of {repo}, last from {workspace}")).collect();
            lines.push(format!("slot {}: {using}{copies}", view.slot));
        }
    }
    lines.push(format!("tool:          {}{}", settings.program.display(), if status.program_found { "" } else { " (not found)" }));
    lines.push(match &status.balance {
        Ok(value) => format!("balance:       {}; a machine is made only at {} or more", units(*value), units(settings.min_balance_units)),
        Err(why) => format!("balance:       {}; a machine is made only at {} or more", scrub(why), units(settings.min_balance_units)),
    });
    lines.push(match status.last_use_ms {
        Some(at) => format!("last used:     {} ago", human(now.saturating_sub(at))),
        None => "last used:     never by this nk (since it was last stopped)".to_string(),
    });
    lines.push(match &status.paused {
        Some((until, why)) => format!("paused:        for {} more: {}", human(until.saturating_sub(now)), scrub(why)),
        None => "paused:        no".to_string(),
    });
    lines.push(format!("idle stop:     after {} minutes unused, by `nk serve`, looking once a minute", settings.idle_stop_minutes));
    lines.push(format!("upload parts:  at most {} MiB each (`part_mb`); only what the machine lacks is sent", settings.part_mb));
    lines.push(format!("repositories:  {}", settings.repositories.len()));
    for rule in &settings.repositories {
        let shown = rule.repo.display().to_string();
        let found = counts.iter().find(|(path, _)| *path == shown || *path == nk_remote::real(&rule.repo).display().to_string());
        lines.push(format!(
            "  {shown}: sends when it holds {}; {} setup command(s), {} extra file(s); a fail there is {}{}",
            rule.send_when.iter().map(|t| format!("`{t}`")).collect::<Vec<_>>().join(" or "),
            rule.setup.len(),
            rule.extra_files.len(),
            if rule.confirm_fail_here { "run here too" } else { "not run here" },
            // The texts that keep a check here.
            rule.never_when.iter().map(|t| format!("; never when it holds `{t}`")).collect::<String>(),
        ));
        if !rule.send_also.is_empty() {
            lines.push(format!("    send_also: {} (named like secrets, tracked by git, sent by exact path)", rule.send_also.join(", ")));
        }
        if let Some(why) = &rule.refused {
            lines.push(format!("    WARNING: this repository's checks run here and none goes to the machine: {why}"));
        }
        match found {
            Some((_, c)) => lines.push(format!(
                "    checks: {} passed there, {} failed there and here, {} failed there and passed here, {} ran here after a fault, {} failed there before the work (not run here){}",
                c.passed_there,
                c.failed_there_and_here,
                c.failed_there_passed_here,
                c.ran_here_after_fault,
                c.failed_there_before_work,
                extra_counts(c),
            )),
            None => lines.push("    checks: none yet".to_string()),
        }
    }
    lines.join("\n")
}

/// The counts that are said only when there is something to say.
fn extra_counts(c: &Counts) -> String {
    let mut text = String::new();
    if c.failed_there_not_confirmed > 0 {
        text.push_str(&format!(", {} failed there and were not run here", c.failed_there_not_confirmed));
    }
    if c.ran_here_busy > 0 {
        text.push_str(&format!(", {} ran here while another check had the machine (not a fault)", c.ran_here_busy));
    }
    text
}

/// `nk remote stop`.
pub(crate) fn run_remote_stop() -> i32 {
    let settings = match needed(&real_env) {
        Ok(settings) => settings,
        Err(code) => return code,
    };
    let machine = settings.machine.clone();
    match Remote::new(settings).stop_now(STOP_WAIT) {
        Ok(StopOutcome::Stopped) => {
            say_out(&format!("stopped the machine {machine}"));
            EXIT_OK
        }
        Ok(StopOutcome::NotRunning) => {
            say_out(&format!("the machine {machine} was not running"));
            EXIT_OK
        }
        Err(fault) => {
            stderr_line(&format!("nk: could not stop the machine {machine}: {}", scrub(&fault.message)));
            EXIT_FAILED
        }
    }
}

/// `command` as one shell command: one word is the command as written (it may be a whole shell line), more than one are quoted word by word.
pub(crate) fn shell_join(words: &[String]) -> String {
    if let [one] = words {
        return one.clone();
    }
    words
        .iter()
        .map(|word| {
            let plain = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
            if plain { word.clone() } else { format!("'{}'", word.replace('\'', "'\\''")) }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `nk remote check`.
pub(crate) fn run_remote_check(args: &RemoteCheckArgs) -> i32 {
    let settings = match needed(&real_env) {
        Ok(settings) => settings,
        Err(code) => return code,
    };
    // Ctrl-C asks the machine to end the command before nk goes (a second one ends nk at once), as it does for a run.
    let cancel = CancelToken::new();
    let for_handler = cancel.clone();
    let presses = std::sync::atomic::AtomicU32::new(0);
    let _ = ctrlc::set_handler(move || {
        // A second press cancels too and gives the call in flight up to two seconds to be ended before nk goes: nk's own watch of
        // its calls is a thread inside nk, so a call that is not ended by then would outlive it with no record.
        if presses.fetch_add(1, Ordering::SeqCst) > 0 {
            for_handler.cancel();
            std::thread::sleep(Duration::from_secs(2));
            std::process::exit(130);
        }
        for_handler.cancel();
    });
    let (text, code) = check_in(&Remote::new(settings), args, &cancel);
    match code {
        EXIT_OK => say_out(&text),
        _ => stderr_line(&text),
    }
    code
}

/// Sends the command to the machine for the listed repository `args.repo`, and says what came of it: the text (its first line says the
/// verdict, the rest is what was sent and the end of the output) and the exit code. No fallback and no confirming run: this is a way to
/// try the machine.
pub(crate) fn check_in(remote: &Remote, args: &RemoteCheckArgs, cancel: &CancelToken) -> (String, i32) {
    check_in_saying(remote, args, cancel, &stderr_line, &nk_room::Room::from_env())
}

/// Runs `command` on this Mac for `nk remote check` when a path it names was not sent: through a checker with this
/// Mac's room, so that a heavy command waits its turn and a light one does not, and says the verdict with the command's own exit code.
fn run_here(check: &CheckSpec, repo: &Path, cancel: &CancelToken, room: &nk_room::Room) -> (String, i32) {
    let checker = ProcessChecker::new().with_room(room.clone());
    let _ = nk_check::take_signal();
    match checker.run(check, repo, cancel) {
        Ok(result) => {
            // As `nk room run` does: a command ended by a signal exits 128 plus the signal (a command's own exit 2 is nk's usage exit, as there).
            let signal = nk_check::take_signal();
            let how = if result.timed_out {
                format!("timed out here after {} s", check.timeout_secs)
            } else if result.passed {
                "passed here".to_string()
            } else {
                match (result.exit_code, signal) {
                    (Some(code), _) => format!("failed here (exit {code})"),
                    (None, Some(signal)) => format!("failed here (ended by signal {signal})"),
                    (None, None) => "failed here (exit unknown)".to_string(),
                }
            };
            let mut text = format!("{how} in {:.1} s", result.duration_ms as f64 / 1000.0);
            if !result.output_tail.trim().is_empty() {
                text.push('\n');
                text.push_str(result.output_tail.trim_end());
            }
            let code = if result.passed {
                EXIT_OK
            } else if result.timed_out {
                EXIT_FAILED
            } else {
                result.exit_code.or(signal.map(|signal| 128 + signal)).unwrap_or(EXIT_FAILED)
            };
            (text, code)
        }
        Err(fault) if fault.kind == nk_core::FaultKind::Cancelled => ("nk: cancelled".to_string(), crate::commands::EXIT_CANCELLED),
        Err(fault) => (format!("nk: {}", fault.message), EXIT_FAILED),
    }
}

/// [`check_in`], with the lines it says on stderr given to `say` (so that a test can read them).
pub(crate) fn check_in_saying(remote: &Remote, args: &RemoteCheckArgs, cancel: &CancelToken, say: &dyn Fn(&str), room: &nk_room::Room) -> (String, i32) {
    let repo = nk_remote::real(&args.repo);
    let Some(rule) = remote.settings().rule_for(&repo) else {
        return (format!("nk: {} is not a repository listed in {}", repo.display(), remote.settings().source.display()), EXIT_USAGE);
    };
    let command = shell_join(&args.command);
    let check = CheckSpec {
        name: "remote check".to_string(),
        argv: ["bash", "-o", "pipefail", "-c", command.as_str()].iter().map(|s| (*s).to_string()).collect(),
        timeout_secs: args.timeout_secs,
    };
    let machine = remote.settings().machine.clone();
    // A path the command names that exists here and would not be sent keeps the command here, which says so on stderr.
    match nk_remote::look_for_unsent(&command, &repo, remote.git(), cancel) {
        Ok(None) => {}
        Ok(Some(unsent)) => {
            say(&unsent.note("remote check", &machine));
            return run_here(&check, &repo, cancel, room);
        }
        Err(fault) if fault.kind == nk_core::FaultKind::Cancelled => return (format!("nk: cancelled; {machine} was not asked anything"), crate::commands::EXIT_CANCELLED),
        Err(fault) => {
            say(&format!("nk: it could not be looked at which paths the command names that are not sent to {machine} ({}): it ran here", scrub(&fault.message)));
            return run_here(&check, &repo, cancel, room);
        }
    }
    match remote.run_there(rule, &repo, &check, &command, &repo, cancel, &|_, _, _| Ok(())) {
        Ok(There::Verdict(verdict)) => {
            let result = &verdict.result;
            // With slots the first line says which one the check had (`passed on nk-checks (slot 2) in 10.9 s`). With 1, as it was.
            let place = verdict.slot.map_or_else(|| machine.clone(), |slot| format!("{machine} (slot {slot})"));
            let exit = result.exit_code.map_or_else(|| "unknown".to_string(), |c| c.to_string());
            let how = if result.timed_out {
                format!("timed out on {place} after {} s", args.timeout_secs)
            } else if result.passed {
                format!("passed on {place}")
            } else if let Some(slot) = verdict.slot {
                format!("failed on {machine} (slot {slot}, exit {exit})")
            } else {
                format!("failed on {machine} (exit {exit})")
            };
            let mut text = format!("{how} in {:.1} s\n{}", result.duration_ms as f64 / 1000.0, verdict.sent_note(&machine));
            if !result.output_tail.trim().is_empty() {
                text.push('\n');
                text.push_str(result.output_tail.trim_end());
            }
            (text, if result.passed { EXIT_OK } else { EXIT_FAILED })
        }
        Ok(There::Fault(why)) => (format!("nk: could not run it on {machine}: {}", scrub(&why)), EXIT_FAILED),
        Ok(There::Busy(why)) => (format!("nk: the machine {machine} is busy: {}", scrub(&why)), EXIT_FAILED),
        Ok(There::Cancelled) => (format!("nk: cancelled; {machine} was asked to end the command"), crate::commands::EXIT_CANCELLED),
        Err(fault) => (format!("nk: {}", scrub(&fault.message)), EXIT_FAILED),
    }
}

// ---------------------------------------------------------------------------------------------------------------- nk serve

/// The one line `nk serve check` says about remote checks. A `remote.json` that is wrong is `Err` with the refusal.
pub(crate) fn serve_check_line(get: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    match settings_in(get) {
        Ok(None) => Ok(format!("remote checks: off (no {} at {})", nk_remote::FILE, settings_path(get))),
        Ok(Some(settings)) => {
            let refused = settings.repositories.iter().filter(|rule| rule.refused.is_some()).count();
            let mut line = format!(
                "remote checks: on; {} repositor{} may send checks to the machine {}{}; the loop stops it after {} minutes unused ({})",
                settings.repositories.len() - refused,
                if settings.repositories.len() - refused == 1 { "y" } else { "ies" },
                settings.machine,
                // With 1 the line is what it was.
                if settings.checks_at_once >= 2 { format!("; up to {} checks at once", settings.checks_at_once) } else { String::new() },
                settings.idle_stop_minutes,
                settings.source.display()
            );
            // A repository whose `send_also` was refused runs its checks here; the rest of the file stands.
            for rule in &settings.repositories {
                if let Some(why) = &rule.refused {
                    line.push_str(&format!("\nWARNING: checks of {} run here and none goes to the machine: {why}", rule.repo.display()));
                }
            }
            Ok(line)
        }
        Err(fault) => Err(fault.message),
    }
}

/// `nk serve check`'s line, printed. An exit code is returned only when the file is refused.
pub(crate) fn print_serve_check_line() -> Option<i32> {
    match serve_check_line(&real_env) {
        Ok(line) => {
            say_out(&line);
            None
        }
        Err(message) => {
            stderr_line(&format!("nk: {message}"));
            Some(EXIT_USAGE)
        }
    }
}

/// The loop's look at an idle machine: at most once a minute, it stops the machine that has been unused for `idle_stop_minutes`.
/// It says a stop once, and a failed stop once until a stop works or the machine is used again.
#[derive(Debug, Default)]
pub(crate) struct IdleTurns {
    last_ms: Option<u64>,
    failed_said: bool,
}

impl IdleTurns {
    /// Whether the minute has passed since the last look (the first look is due at once).
    pub(crate) fn due(&self, now: u64) -> bool {
        self.last_ms.is_none_or(|last| now.saturating_sub(last) >= IDLE_EVERY_MS)
    }

    /// Looks at the machine when it is due, and returns the line to say, if there is one.
    pub(crate) fn turn(&mut self, remote: &Remote, now: u64) -> Option<String> {
        if !self.due(now) {
            return None;
        }
        self.last_ms = Some(now);
        let machine = &remote.settings().machine;
        match remote.stop_if_idle(now) {
            Ok(IdleStop::Stopped) => {
                self.failed_said = false;
                Some(format!("stopped the machine {machine}: unused for {} minutes", remote.settings().idle_stop_minutes))
            }
            Ok(IdleStop::Failed(why)) => self.said_failure(machine, &why),
            Err(fault) => self.said_failure(machine, &fault.message),
            Ok(IdleStop::NotDue | IdleStop::Busy | IdleStop::NotRunning) => {
                self.failed_said = false;
                None
            }
        }
    }

    fn said_failure(&mut self, machine: &str, why: &str) -> Option<String> {
        if std::mem::replace(&mut self.failed_said, true) {
            return None;
        }
        Some(format!("could not stop the idle machine {machine}: {}; it is tried again every minute", scrub(why)))
    }
}

/// Starts the look at an idle machine beside the serve loop, and returns what ends it. With no `remote.json` nothing is started and the
/// answer is `None`; a `remote.json` that is wrong is the refusal (to be said by name, before the loop starts).
pub(crate) fn start_idle_watch(get: &dyn Fn(&str) -> Option<String>, log: Arc<dyn Fn(&str) + Send + Sync>) -> Outcome<Option<IdleWatch>> {
    let Some(settings) = settings_in(get)? else { return Ok(None) };
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let remote = Remote::new(settings);
    let spawned = std::thread::Builder::new().name("nk-remote-idle".to_string()).spawn(move || {
        let mut turns = IdleTurns { last_ms: Some(now_ms()), failed_said: false };
        while !flag.load(Ordering::SeqCst) {
            if let Some(line) = turns.turn(&remote, now_ms()) {
                log(&line);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
    spawned.map(|thread| Some(IdleWatch { stop, thread: Some(thread) })).map_err(|e| Fault::io(format!("cannot start the look at the idle machine: {e}")))
}

/// What ends the look at an idle machine when it goes away: a look that is in the middle of a stop finishes it, and nothing of it is
/// left running once this is dropped.
pub(crate) struct IdleWatch {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for IdleWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
