//! `nk doctor --workers`: whether each runtime can start.
//!
//! Run `run_01a1e72c72b7-00b0bf00`: a plan sent two phases to Codex, and every attempt died in seconds because a Codex that is
//! installed and signed in could not start under the settings a run gives it. `nk doctor` without the flag cannot see that: it
//! runs `--version` on the programs and asks Codex to read its own settings, and it starts no agent. Behind this flag, because it
//! spends a few tokens, the doctor starts the real worker, once for each runtime that is installed and signed in, on an empty
//! scratch folder of its own with a one-word task, under the settings a run would give it (the same worker configuration, so the
//! same sandbox, the same hidden list, the same environment), within a time limit of its own ([`WORKER_LIMIT`]: a worker that has
//! to start an agent and reach a model needs longer than a program that prints its version). The row says
//! `starts`, or the first line of why not. A runtime that is not installed, or not signed in, gets a plain line and is not an
//! error: nothing is tried for it.

use crate::doctor::{Probe, Row, probe_env, probe_inherited, run_probe};
use crate::fmt::clip;
use nk_core::{
    AttemptResult, CancelToken, Event, EventKind, EventSink, Outcome, PhaseId, RunId, Runtime, Tier, WorkRequest, Worker, WorkerExit,
    now_ms,
};
use nk_engine::Policy;
use nk_worker::{ProcessWorker, WorkerConfig};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The one-word task. A worker that can start answers it; nothing in it asks for a tool.
const TASK: &str = "Reply with the single word: ok";

/// How long the doctor gives a worker to answer: 30 seconds. The doctor's 5 seconds (for a program's version, and for the question
/// whether a runtime is signed in) end before a Codex worker, which starts its sandbox and reaches a model, can say either that
/// it works or why not (about 10 seconds on a quiet Mac, live).
pub(crate) const WORKER_LIMIT: Duration = Duration::from_secs(30);

/// The longest line of why not, in characters.
const SHOWN: usize = 200;

/// What the row of a runtime is called.
fn row_name(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Claude => "claude worker",
        Runtime::Codex => "codex worker",
    }
}

/// The runtime's own program name, as `probe_inherited` and `probe_env` know it.
fn program_name(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Claude => "claude",
        Runtime::Codex => "codex",
    }
}

/// The arguments of the runtime's own question "am I signed in?": it prints a line (which is never shown, because it may name an
/// account) and exits 0 when the person is signed in.
fn sign_in_args(runtime: Runtime) -> [&'static str; 2] {
    match runtime {
        Runtime::Claude => ["auth", "status"],
        Runtime::Codex => ["login", "status"],
    }
}

/// A sink that takes everything and remembers whether the worker said or did anything.
struct Watching {
    spoke: AtomicBool,
}

impl EventSink for Watching {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        if matches!(kind, EventKind::WorkerText { .. } | EventKind::ToolCall { .. } | EventKind::ToolResult { .. }) {
            self.spoke.store(true, Ordering::SeqCst);
        }
        Ok(Event { seq: 0, at_ms: now_ms(), run: RunId::new(0, 0), phase: phase.cloned(), attempt, kind })
    }
}

/// A folder of the doctor's own to run the worker in, removed afterwards.
struct Scratch(PathBuf);

impl Scratch {
    fn make() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("nk-doctor-workers-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A folder this doctor made, by a name only it knows, and what the worker left in it.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether the runtime says its person is signed in: `Some(true)` or `Some(false)` when its own status command answered, `None`
/// when it could not be asked (not started, or no answer in time): then the worker is tried all the same and says why not.
fn signed_in(runtime: Runtime, program: &Path, config: &WorkerConfig, parent: &[(OsString, OsString)], limit: Duration) -> Option<bool> {
    let name = program_name(runtime);
    match run_probe(program, &sign_in_args(runtime), &probe_env(name), &probe_inherited(name, &config.pass_env, parent), limit) {
        Probe::Exited { code: Some(0), .. } => Some(true),
        Probe::Exited { .. } => Some(false),
        Probe::TimedOut | Probe::NotStarted(_) => None,
    }
}

/// The row for one runtime's worker, from what the attempt ended as.
fn judge(runtime: Runtime, result: &AttemptResult, spoke: bool, limit: Duration) -> Row {
    let name = row_name(runtime);
    let began = result.session.is_some() || spoke || result.usage.input_tokens > 0 || result.usage.output_tokens > 0;
    match &result.exit {
        WorkerExit::Completed => Row::ok(name, "starts"),
        WorkerExit::TimedOut if began => Row::ok(name, format!("starts (it was still working when the {} second limit ended)", limit.as_secs())),
        WorkerExit::TimedOut => Row::warn(
            name,
            format!("did not start within {} seconds", limit.as_secs()),
            "run it by hand to see where it waits; a run gives it much longer, but a worker that says nothing in this time is worth a look",
        ),
        WorkerExit::Crashed { detail, .. } => {
            let line = detail.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("the worker ended with no message");
            Row::problem(
                name,
                clip(line, SHOWN),
                "a run that uses this runtime stops at its first attempt and asks what to do; fix this, or have the plan use the other runtime's workers",
            )
        }
        WorkerExit::Cancelled => Row::warn(name, "was cancelled before it answered", "run the doctor again"),
    }
}

/// The rows of `--workers`: for each runtime, `found` is where its program is (`None` when it is not installed). A runtime that is
/// installed and signed in is started for real, once, on an empty scratch folder, as a writer would be (the strictest settings a
/// worker gets), with the model the run would give a quick phase, and the time `limit` to answer. The question whether a runtime is
/// signed in is asked within `probe_limit`, the time every program of the doctor gets. The model of each is the one `models` gives
/// a quick phase (so `NK_CODEX_MODEL` reaches the Codex worker, as it does in a run).
pub(crate) fn worker_rows(
    models: &Policy,
    config: &WorkerConfig,
    found: [(Runtime, Option<&Path>); 2],
    parent: &[(OsString, OsString)],
    probe_limit: Duration,
    limit: Duration,
) -> Vec<Row> {
    let mut rows = Vec::new();

    for (runtime, program) in found {
        let name = row_name(runtime);
        let Some(program) = program else {
            rows.push(Row::ok(name, "not installed, so no worker was started"));
            continue;
        };
        if signed_in(runtime, program, config, parent, probe_limit) == Some(false) {
            let args = sign_in_args(runtime);
            rows.push(Row::ok(name, format!("not signed in (`{} {} {}` says so), so no worker was started", program_name(runtime), args[0], args[1])));
            continue;
        }
        let Ok(scratch) = Scratch::make() else {
            rows.push(Row::warn(name, "no scratch folder could be made in the temp folder, so no worker was started", "check that the temp folder can be written"));
            continue;
        };
        let request = WorkRequest {
            run: RunId::new(now_ms(), std::process::id()),
            phase: PhaseId::from("doctor"),
            attempt: 1,
            workdir: scratch.0.clone(),
            prompt: TASK.to_string(),
            runtime,
            model: models.model(runtime, Tier::Quick),
            tier: Tier::Quick,
            timeout: limit,
            may_write: true,
            resume_session: None,
            skills: Vec::new(),
        };
        let sink = Watching { spoke: AtomicBool::new(false) };
        // A probe builds nothing: it is not told the standing rule about heavy commands, so its one-word task stays one word.
        let probe = WorkerConfig { heavy_command_rule: false, ..config.clone() };
        let row = match ProcessWorker::new(probe).run(&request, &sink, &CancelToken::new()) {
            Ok(result) => judge(runtime, &result, sink.spoke.load(Ordering::SeqCst), limit),
            Err(fault) => Row::problem(
                name,
                clip(fault.message.lines().next().unwrap_or("the worker could not be started"), SHOWN),
                "a run that uses this runtime stops at its first attempt and asks what to do; fix this, or have the plan use the other runtime's workers",
            ),
        };
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::{DoctorArgs, Status, gather};
    use crate::places::Places;
    use crate::sandbox::SandboxFlags;
    use std::os::unix::fs::PermissionsExt;

    /// A fake `claude`. It notes every call (its arguments, and for a worker run its folder and what it was told) beside itself,
    /// answers `--version` and `auth status` (exit 1 when a file `signed-out` is beside it), and for a worker run prints a stream
    /// that ends well (or, with a file `dies` beside it, dies at once the way Codex did).
    fn claude(dir: &Path) -> PathBuf {
        let body = r#"#!/bin/sh
d="$(dirname "$0")"
echo "$@" >> "$d/claude.calls"
case "$1" in
  --version) echo "2.1.400 (Claude Code)"; exit 0;;
  auth) [ -f "$d/signed-out" ] && exit 1; echo "signed in"; exit 0;;
esac
pwd >> "$d/claude.cwd"
cat > "$d/claude.stdin"
if [ -f "$d/dies" ]; then echo "claude: could not start the sandbox" >&2; echo "second line" >&2; exit 1; fi
echo '{"type":"system","subtype":"init","claude_code_version":"2.1.400","session_id":"s-1"}'
if [ -f "$d/slow" ]; then sleep "$(cat "$d/slow")"; fi
echo '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"s-1"}'
"#;
        write_program(dir, "claude", body)
    }

    /// A fake `codex`: the same, with Codex's own forms (`login status`, `exec --strict-config`, `exec --json`).
    fn codex(dir: &Path) -> PathBuf {
        let body = r#"#!/bin/sh
d="$(dirname "$0")"
echo "$@" >> "$d/codex.calls"
case "$1" in
  --version) echo "codex-cli 0.167.1"; exit 0;;
  login) [ -f "$d/signed-out" ] && exit 1; echo "Logged in"; exit 0;;
esac
if [ "$2" = "--strict-config" ]; then echo "No prompt provided" >&2; exit 1; fi
pwd >> "$d/codex.cwd"
cat > "$d/codex.stdin"
if [ -f "$d/hangs" ]; then exec sleep 30; fi
if [ -f "$d/slow" ]; then sleep "$(cat "$d/slow")"; fi
if [ -f "$d/dies" ]; then
  echo "2026-11-17 ERROR codex_core::session: failed to load AGENTS.md: sandbox-exec: execvp() failed: Operation not permitted" >&2
  echo "Error: thread/start failed" >&2
  exit 1
fi
echo '{"type":"thread.started","thread_id":"th-1"}'
echo '{"type":"item.completed","item":{"id":"a","type":"agent_message","text":"ok"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":1}}'
"#;
        write_program(dir, "codex", body)
    }

    fn write_program(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn places(dir: &Path, claude_bin: PathBuf, codex_bin: PathBuf) -> Places {
        Places {
            runs_dir: dir.join("runs"),
            worktrees_dir: dir.join("worktrees"),
            personas_dir: dir.join("personas"),
            skills_dirs: vec![],
            prices_file: None,
            claude_bin,
            codex_bin,
            nika_bin: dir.join("no-nika"),
            git_bin: dir.join("no-git"),
            gh_bin: dir.join("no-gh"),
        }
    }

    /// The doctor, as `nk doctor` (or `nk doctor --workers`) runs it, with these programs.
    fn doctor(home: &Path, tools: &Path, workers: bool) -> Vec<Row> {
        doctor_with_model(home, tools, workers, None)
    }

    /// [`doctor`] with `NK_CODEX_MODEL` set to `model` in the environment the doctor is given (the process's own is not touched).
    fn doctor_with_model(home: &Path, tools: &Path, workers: bool, model: Option<&str>) -> Vec<Row> {
        let env = |name: &str| match name {
            "HOME" => Some(home.display().to_string()),
            "PATH" => Some(String::new()),
            "NK_CODEX_MODEL" => model.map(str::to_string),
            _ => None,
        };
        let places = places(home, tools.join("claude"), tools.join("codex"));
        gather(&DoctorArgs { repo: None, json: false, sandbox: SandboxFlags::default(), config: None, workers }, &places, &env, home)
    }

    fn row<'a>(rows: &'a [Row], name: &str) -> &'a Row {
        rows.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("no row {name} in {rows:?}"))
    }

    fn calls(tools: &Path, name: &str) -> String {
        std::fs::read_to_string(tools.join(format!("{name}.calls"))).unwrap_or_default()
    }

    #[test]
    fn without_the_flag_no_worker_is_started() {
        let home = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        claude(tools.path());
        codex(tools.path());
        let rows = doctor(home.path(), tools.path(), false);
        assert!(!rows.iter().any(|r| r.name == "claude worker" || r.name == "codex worker"), "{rows:?}");
        // The programs were asked their versions (and Codex its settings), and no worker run was made.
        for name in ["claude", "codex"] {
            let seen = calls(tools.path(), name);
            assert!(!seen.contains("--json") && !seen.contains("stream-json") && !seen.contains("-p "), "{name} was started as a worker: {seen}");
            assert!(!tools.path().join(format!("{name}.stdin")).exists(), "{name} was given a task");
        }
    }

    #[test]
    fn with_the_flag_each_installed_signed_in_runtime_is_started_once_on_a_scratch_folder_with_a_one_word_task() {
        let home = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        claude(tools.path());
        codex(tools.path());
        let rows = doctor(home.path(), tools.path(), true);
        for name in ["claude worker", "codex worker"] {
            assert_eq!((row(&rows, name).status, row(&rows, name).detail.as_str()), (Status::Ok, "starts"), "{name}");
        }
        for runtime in ["claude", "codex"] {
            let told = std::fs::read_to_string(tools.path().join(format!("{runtime}.stdin"))).unwrap();
            assert_eq!(told, "Reply with the single word: ok", "a one-word task");
            let cwd = std::fs::read_to_string(tools.path().join(format!("{runtime}.cwd"))).unwrap();
            assert_eq!(cwd.lines().count(), 1, "started once: {cwd}");
            let folder = Path::new(cwd.trim());
            assert!(folder.display().to_string().contains("nk-doctor-workers-"), "{cwd}");
            assert!(!folder.exists(), "the scratch folder is removed afterwards: {cwd}");
        }
        // Under the settings a run would give it: Codex in its permission profile, Claude in its sandbox.
        let codex_args = calls(tools.path(), "codex");
        let worker_call = codex_args.lines().find(|l| l.starts_with("exec --json")).unwrap_or_else(|| panic!("{codex_args}"));
        assert!(worker_call.contains("--strict-config") && worker_call.contains("default_permissions=\"nk-worker\""), "{worker_call}");
        let claude_args = calls(tools.path(), "claude");
        let worker_call = claude_args.lines().find(|l| l.starts_with("-p ")).unwrap_or_else(|| panic!("{claude_args}"));
        assert!(worker_call.contains("--settings") && worker_call.contains("--permission-mode bypassPermissions"), "{worker_call}");
        // The model a run gives a quick phase.
        assert!(worker_call.contains("--model claude-haiku-5-5"), "{worker_call}");
    }

    #[test]
    fn the_worker_has_thirty_seconds_and_the_sign_in_question_keeps_the_doctors_five() {
        assert_eq!(WORKER_LIMIT, Duration::from_secs(30));
        assert_eq!(crate::doctor::LIMIT, Duration::from_secs(5));
    }

    #[test]
    fn a_worker_that_needs_longer_than_the_sign_in_question_is_given_is_still_judged_by_its_own_limit() {
        let home = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let program = codex(tools.path());
        std::fs::write(tools.path().join("slow"), "2").unwrap();
        let config = WorkerConfig { codex_program: program.clone(), ..WorkerConfig::default() };
        let found = [(Runtime::Claude, None), (Runtime::Codex, Some(program.as_path()))];
        // The sign-in question has a fraction of a second and the worker takes two seconds: with ten seconds of its own it starts.
        let rows = worker_rows(&Policy::default(), &config, found, &[], Duration::from_millis(300), Duration::from_secs(10));
        assert_eq!((row(&rows, "codex worker").status, row(&rows, "codex worker").detail.as_str()), (Status::Ok, "starts"));
        // With a limit as short as the sign-in's, the same worker did not start in time.
        let rows = worker_rows(&Policy::default(), &config, found, &[], Duration::from_millis(300), Duration::from_millis(300));
        assert_eq!(row(&rows, "codex worker").status, Status::Warn);
        drop(home);
    }

    #[test]
    fn nk_doctor_workers_waits_longer_than_five_seconds_for_a_worker() {
        let home = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        claude(tools.path());
        codex(tools.path());
        // Six seconds: more than the doctor's five, well inside the worker's thirty (Codex took about ten on a quiet Mac).
        std::fs::write(tools.path().join("slow"), "6").unwrap();
        let rows = doctor(home.path(), tools.path(), true);
        for name in ["claude worker", "codex worker"] {
            assert_eq!((row(&rows, name).status, row(&rows, name).detail.as_str()), (Status::Ok, "starts"), "{name}");
        }
    }

    #[test]
    fn the_codex_model_row_is_always_there_and_the_codex_worker_is_started_on_the_model_the_variable_names() {
        let home = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        claude(tools.path());
        codex(tools.path());
        // Without the flag, with the variable unset: the row says Codex's own model; no worker is started.
        let rows = doctor(home.path(), tools.path(), false);
        assert!(row(&rows, "codex model").detail.contains("its own settings"), "{:?}", row(&rows, "codex model"));
        assert!(!calls(tools.path(), "codex").lines().any(|l| l.starts_with("exec --json")));
        // Unset: the worker is not given a model (Codex chooses).
        doctor(home.path(), tools.path(), true);
        let call = calls(tools.path(), "codex");
        let worker_call = call.lines().find(|l| l.starts_with("exec --json")).unwrap_or_else(|| panic!("{call}"));
        assert!(!worker_call.contains(" -m "), "{worker_call}");
        std::fs::remove_file(tools.path().join("codex.calls")).unwrap();
        // Set: the row names it and the worker runs on it.
        let rows = doctor_with_model(home.path(), tools.path(), true, Some("gpt-6-luna"));
        assert_eq!(row(&rows, "codex model").detail, "every Codex tier uses `gpt-6-luna` (NK_CODEX_MODEL)");
        let call = calls(tools.path(), "codex");
        let worker_call = call.lines().find(|l| l.starts_with("exec --json")).unwrap_or_else(|| panic!("{call}"));
        assert!(worker_call.contains("-m gpt-6-luna"), "{worker_call}");
        // Refused: a problem in the table's sentence; the worker is given no model.
        std::fs::remove_file(tools.path().join("codex.calls")).unwrap();
        let rows = doctor_with_model(home.path(), tools.path(), true, Some("some-fable"));
        assert_eq!(row(&rows, "codex model").status, Status::Problem);
        let call = calls(tools.path(), "codex");
        let worker_call = call.lines().find(|l| l.starts_with("exec --json")).unwrap_or_else(|| panic!("{call}"));
        assert!(!worker_call.contains(" -m "), "{worker_call}");
    }

    #[test]
    fn a_runtime_that_is_not_installed_or_not_signed_in_gets_a_plain_line_and_is_not_an_error() {
        let home = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        codex(tools.path());
        // Claude is not installed at all; Codex is installed and says it is not signed in.
        std::fs::write(tools.path().join("signed-out"), "").unwrap();
        let rows = doctor(home.path(), tools.path(), true);
        let missing = row(&rows, "claude worker");
        assert_eq!(missing.status, Status::Ok);
        assert!(missing.detail.contains("not installed") && missing.advice.is_none(), "{missing:?}");
        let out = row(&rows, "codex worker");
        assert_eq!(out.status, Status::Ok);
        assert!(out.detail.contains("not signed in") && out.detail.contains("codex login status"), "{out:?}");
        assert!(!tools.path().join("codex.stdin").exists(), "no worker was started for a runtime that is signed out");
    }

    #[test]
    fn a_worker_that_does_not_start_says_the_first_line_of_why_and_is_a_problem() {
        let home = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        claude(tools.path());
        codex(tools.path());
        std::fs::write(tools.path().join("dies"), "").unwrap();
        let rows = doctor(home.path(), tools.path(), true);
        for name in ["claude worker", "codex worker"] {
            let one = row(&rows, name);
            assert_eq!(one.status, Status::Problem, "{name}");
            assert!(!one.detail.contains("second line") && !one.detail.contains("thread/start failed"), "the first line only: {}", one.detail);
        }
        assert!(row(&rows, "codex worker").detail.contains("failed to load AGENTS.md"), "{:?}", row(&rows, "codex worker"));
        assert!(row(&rows, "claude worker").detail.contains("could not start the sandbox"), "{:?}", row(&rows, "claude worker"));
        assert!(crate::doctor::has_problem(&rows));
    }

    #[test]
    fn a_worker_that_says_nothing_in_the_time_is_a_warning_and_not_a_start() {
        let home = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let program = codex(tools.path());
        std::fs::write(tools.path().join("hangs"), "").unwrap();
        let config = WorkerConfig { codex_program: program.clone(), ..WorkerConfig::default() };
        let started = std::time::Instant::now();
        let rows = worker_rows(&Policy::default(), &config, [(Runtime::Claude, None), (Runtime::Codex, Some(program.as_path()))], &[], Duration::from_secs(5), Duration::from_millis(500));
        assert!(started.elapsed() < Duration::from_secs(20), "the worker was stopped at the limit");
        let hung = row(&rows, "codex worker");
        assert_eq!(hung.status, Status::Warn, "{hung:?}");
        assert!(hung.detail.contains("did not start within"), "{hung:?}");
        drop(home);
    }
}
