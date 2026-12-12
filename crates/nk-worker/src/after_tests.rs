//! The worker owns and watches what it starts. A real stand-in program
//! (a shell script written to a temp folder) is started, so the processes are real.

use super::*;
use nk_core::{Event, PhaseId, ProcessRole, RunId, Worker};
use std::fs;
use std::os::unix::fs::PermissionsExt;

/// A sink that keeps every event whole (the phase and attempt it was sent with too).
#[derive(Default)]
struct Keep {
    events: Mutex<Vec<Event>>,
}

impl Keep {
    fn all(&self) -> Vec<Event> {
        self.events.lock().map(|e| e.clone()).unwrap_or_default()
    }
}

impl EventSink for Keep {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let mut events = self.events.lock().map_err(|_| Fault::internal("poisoned"))?;
        let event = Event { seq: events.len() as u64 + 1, at_ms: 0, run: RunId::from("run_test"), phase: phase.cloned(), attempt, kind };
        events.push(event.clone());
        Ok(event)
    }
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
    path
}

fn request(dir: &Path, timeout: Duration) -> WorkRequest {
    WorkRequest {
        run: RunId::from("run_test"),
        phase: PhaseId::from("build"),
        attempt: 2,
        workdir: dir.to_path_buf(),
        prompt: "please build it".into(),
        runtime: Runtime::Claude,
        model: String::new(),
        tier: Tier::Work,
        timeout,
        may_write: true,
        resume_session: None,
        skills: Vec::new(),
    }
}

fn worker(claude: &Path) -> ProcessWorker {
    ProcessWorker::new(WorkerConfig {
        claude_program: claude.to_path_buf(),
        claude_write_sandbox: ClaudeWriteSandbox::Off,
        discover_tool_caches: false,
        unreadable_paths: Vec::new(),
        ..WorkerConfig::default()
    })
}

const STREAM: &str = r#"printf '%s\n' '{"type":"system","subtype":"init","session_id":"s1","model":"claude-sonnet-5-5"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"working on it"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1","total_cost_usd":0.1,"usage":{"input_tokens":1,"output_tokens":2}}'"#;

/// What an agent's shell command does: it starts a program in a session of its own that leaves
/// a `sleep` (one of the system's own programs, which shows no tag) running, writes that
/// `sleep`'s pid to the file named by `$1`, and ends.
fn leave_one_behind(pid_file: &Path) -> String {
    format!(
        r#"perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 </dev/null >/dev/null 2>&1 & echo \$! > \"{pid}\"; sleep 0.5"' </dev/null >/dev/null 2>&1 &
sleep 1"#,
        pid = pid_file.display()
    )
}

fn pid_in(path: &Path) -> String {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        let text = fs::read_to_string(path).unwrap_or_default();
        if !text.trim().is_empty() {
            return text.trim().to_string();
        }
        thread::sleep(Duration::from_millis(20));
    }
    String::new()
}

fn alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

fn gone(pid: &str) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if !alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn an_agent_that_ends_by_itself_and_leaves_a_command_in_a_session_of_its_own_leaves_nothing_when_run_returns() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let pid_file = dir.path().join("left.pid");
    let claude = script(dir.path(), "claude", &format!("cat > /dev/null\n{}\n{STREAM}", leave_one_behind(&pid_file)));
    let sink = Keep::default();

    let result = worker(&claude).run(&request(dir.path(), Duration::from_secs(30)), &sink, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(result.exit, WorkerExit::Completed);
    let left = pid_in(&pid_file);
    assert!(!left.is_empty(), "the stand-in told the pid of what it left");
    assert!(gone(&left), "process {left}, left in a session of its own by the agent, still runs after run returned");
}

#[test]
fn a_time_limit_ends_what_the_agent_started_in_a_session_of_its_own() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let pid_file = dir.path().join("left.pid");
    let claude = script(dir.path(), "claude", &format!("cat > /dev/null\n{}\nsleep 300", leave_one_behind(&pid_file)));
    let sink = Keep::default();

    let result = worker(&claude).run(&request(dir.path(), Duration::from_secs(3)), &sink, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(result.exit, WorkerExit::TimedOut);
    let left = pid_in(&pid_file);
    assert!(gone(&left), "process {left} outlived the time limit");
}

#[test]
fn a_stop_ends_what_the_agent_started_in_a_session_of_its_own_too() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let pid_file = dir.path().join("left.pid");
    let claude = script(dir.path(), "claude", &format!("cat > /dev/null\n{}\nsleep 300", leave_one_behind(&pid_file)));
    let sink = Keep::default();
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let waiting = pid_file.clone();
    let stopper = thread::spawn(move || {
        let _ = pid_in(&waiting);
        trigger.cancel();
    });

    let result = worker(&claude).run(&request(dir.path(), Duration::from_secs(60)), &sink, &cancel).unwrap_or_else(|e| panic!("{e}"));

    let _ = stopper.join();
    assert_eq!(result.exit, WorkerExit::Cancelled);
    let left = pid_in(&pid_file);
    assert!(gone(&left), "process {left} outlived the stop");
}

#[test]
fn the_program_is_written_down_before_it_starts_and_again_before_any_of_its_output_is_read() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let claude = script(dir.path(), "claude", &format!("cat > /dev/null\n{STREAM}"));
    let sink = Keep::default();

    let result = worker(&claude).run(&request(dir.path(), Duration::from_secs(30)), &sink, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(result.exit, WorkerExit::Completed);
    let events = sink.all();
    let marks: Vec<(usize, &Event)> = events.iter().enumerate().filter(|(_, e)| matches!(e.kind, EventKind::ProcessStarted { .. })).collect();
    assert_eq!(marks.len(), 2, "written twice: {events:?}");
    let EventKind::ProcessStarted { pid: pid_a, started: started_a, tag: tag_a, role: role_a } = marks[0].1.kind else { panic!("a mark") };
    let EventKind::ProcessStarted { pid: pid_b, started: started_b, tag: tag_b, role: role_b } = marks[1].1.kind else { panic!("a mark") };
    assert_eq!((pid_a, started_a), (0, 0), "before the start: the tag alone");
    assert_ne!(tag_a, 0);
    assert_eq!(tag_b, tag_a, "the same tag both times");
    assert!(pid_b > 1 && started_b != 0, "right after the start: all three numbers");
    assert_eq!((role_a, role_b), (ProcessRole::Worker, ProcessRole::Worker));
    for (_, mark) in &marks {
        assert_eq!(mark.phase.as_ref().map(PhaseId::as_str), Some("build"), "with the request's phase");
        assert_eq!(mark.attempt, Some(2), "and its attempt");
    }
    let first_text = events.iter().position(|e| matches!(e.kind, EventKind::WorkerText { .. })).unwrap_or(usize::MAX);
    assert!(marks[1].0 < first_text, "the second mark is in the sink before the first WorkerText: {events:?}");
    assert!(marks[0].0 < marks[1].0);
}

#[test]
fn the_tag_the_event_names_is_the_one_the_agent_carries() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let env_file = dir.path().join("env.txt");
    let claude = script(dir.path(), "claude", &format!("cat > /dev/null\nenv > '{}'\n{STREAM}", env_file.display()));
    let sink = Keep::default();

    let result = worker(&claude).run(&request(dir.path(), Duration::from_secs(30)), &sink, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(result.exit, WorkerExit::Completed);
    let tag = sink.all().iter().find_map(|e| if let EventKind::ProcessStarted { tag, .. } = e.kind { Some(tag) } else { None }).unwrap_or(0);
    let env = fs::read_to_string(&env_file).unwrap_or_default();
    assert!(env.lines().any(|line| line == format!("NK_OWNED_{tag:016x}=1")), "the agent does not carry the tag it was written down under (tag {tag:016x})");
}

#[test]
fn a_failing_sink_before_the_start_starts_nothing() {
    struct Refuses;
    impl EventSink for Refuses {
        fn emit(&self, _: Option<&PhaseId>, _: Option<u32>, _: EventKind) -> Outcome<Event> {
            Err(Fault::io("disk full"))
        }
    }
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let marker = dir.path().join("ran");
    let claude = script(dir.path(), "claude", &format!("touch '{}'\n{STREAM}", marker.display()));

    let fault = worker(&claude).run(&request(dir.path(), Duration::from_secs(30)), &Refuses, &CancelToken::new()).err();

    assert_eq!(fault.map(|f| f.message), Some("disk full".to_string()));
    assert!(!marker.exists(), "the agent was not started when the tag could not be written down");
}

#[test]
fn a_note_says_what_could_not_be_ended_or_looked_at() {
    let quiet = nk_proc::Ended { ended: 3, left: 0, looked: true };
    assert_eq!(end_note(&quiet), None, "nothing to say when all that could be found is gone");
    let left = end_note(&nk_proc::Ended { ended: 1, left: 2, looked: true }).unwrap_or_default();
    assert!(left.contains('2') && left.contains("still"), "{left}");
    let blind = end_note(&nk_proc::Ended { ended: 1, left: 0, looked: false }).unwrap_or_default();
    assert!(blind.contains("could not") && blind.contains("list"), "{blind}");
}

/// Not a test of its own: the child of [`the_worker_keeps_every_nk_owned_variable_of_its_parent`]. It
/// runs one worker with a stand-in agent that writes its environment down. Without the
/// variable it does nothing.
#[test]
fn environment_helper() {
    let Some(dir) = std::env::var_os("NK_WORKER_TEST_ENV_HELPER").map(PathBuf::from) else { return };
    let env_file = dir.join("env.txt");
    let claude = script(&dir, "claude", &format!("cat > /dev/null\nenv > '{}'\n{STREAM}", env_file.display()));
    let result = worker(&claude).run(&request(&dir, Duration::from_secs(30)), &Keep::default(), &CancelToken::new());
    assert_eq!(result.map(|r| r.exit).ok(), Some(WorkerExit::Completed));
}

#[test]
fn the_worker_keeps_every_nk_owned_variable_of_its_parent() {
    // An engine started by another engine's agent carries that agent's tag. The rule that
    // drops `NK_` variables must not take it away, or the outer agent could not be ended with
    // everything under it.
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let program = std::env::current_exe().unwrap_or_else(|e| panic!("{e}"));
    let status = Command::new(program)
        .args(["--exact", "after_tests::environment_helper", "--test-threads=1"])
        .env("NK_OWNED_00000000000000aa", "1")
        .env("NK_OWNED_00000000000000bb", "1")
        .env("NK_WORKER_TEST_ENV_HELPER", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(status.success(), "the helper ran a worker");
    let env = fs::read_to_string(dir.path().join("env.txt")).unwrap_or_default();
    let owned: Vec<&str> = env.lines().filter(|line| line.starts_with("NK_OWNED_")).collect();
    assert!(owned.contains(&"NK_OWNED_00000000000000aa=1") && owned.contains(&"NK_OWNED_00000000000000bb=1"), "both outer tags reach the agent: {owned:?}");
    assert_eq!(owned.len(), 3, "and the attempt's own tag besides: {owned:?}");
}

#[test]
fn an_agent_that_leaves_a_system_program_in_its_own_session_and_ends_at_once_leaves_nothing() {
    // The `sleep` starts in the agent's session and the agent ends in the same
    // instant: no look of the watch can have seen it under the agent, and its parent is gone.
    // The program has ended and is not collected yet, so its session is still its own.
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let pid_file = dir.path().join("left.pid");
    let body = format!("cat > /dev/null\nsleep 300 </dev/null >/dev/null 2>&1 &\necho $! > '{}'\n{STREAM}", pid_file.display());
    let claude = script(dir.path(), "claude", &body);

    let result = worker(&claude).run(&request(dir.path(), Duration::from_secs(30)), &Keep::default(), &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(result.exit, WorkerExit::Completed);
    let left = pid_in(&pid_file);
    assert!(!left.is_empty(), "the stand-in told the pid of what it left");
    assert!(gone(&left), "process {left}, orphaned the moment the agent ended, still runs after run returned");
}
