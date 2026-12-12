//! A person stops a run from Nanika, with the real `nk serve`
//! loop, the real planner and engine, a fake `claude` whose worker hangs (and starts a child of its
//! own), and a fake `nika` that answers `run control` from a file and records every call.
//!
//! - **The stop**: once the worker hangs, `run control` starts naming the run. The loop writes the
//!   stop down, cancels the run, says `stop-seen`; the worker's whole process group is gone within
//!   five seconds **of the moment the fake `nika` first answered `run control` with the stop** (the
//!   fake touches a file then, and the test counts from that file's time); the run's log holds
//!   `CancelRequested` with the name and then a cancelled finish; the task is closed `cancelled` with
//!   the line of the stop, and nothing is said in the thread after it.
//! - **A loop killed between writing the stop and cancelling the run**: the loop is killed while the
//!   worker hangs, the entry is given the `stop` such a loop would have written, and the loop is
//!   started again. The run is not carried on (no second attempt); it is finished as cancelled, with
//!   the name once in its log, Nanika is told the stop was seen (the dead loop never said it), and the
//!   task is closed with the line.
//! - **A stop pressed while the loop is down** (round 2): the loop is stopped gently (Ctrl-C's way)
//!   while the worker hangs, Nanika then names the run, and the loop is started again. It asks before it
//!   carries the run on: no worker is started again, the run ends as cancelled, and the task is closed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Kept, World, wait_for_exit};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;

/// The shared fake `nika` of the serve tests, and `run control` / `run stop-seen`. The first time it
/// answers `run control` with a stop it touches `first-stop-answer`: the moment the person's Stop is
/// first told to the loop, from which the tests count their seconds.
const NIKA: &str = r##"#!/bin/sh
dir="$CREW_FAKE_DIR"
rec=$({ for a in "$@"; do printf '%s\037' "$a"; done; printf 'ENV=%s|%s|%s|%s\036' "${NIKA_SERVER-unset}" "${NIKA_TOKEN-unset}" "${CREW_SERVER-unset}" "${CREW_TOKEN-unset}"; }); printf '%s' "$rec" >> "$dir/calls.log"
case "$1" in
  tasks) if [ -f "$dir/closed" ]; then echo '[]'; else cat "$dir/tasks.json"; fi ;;
  members) cat "$dir/members.json" ;;
  channels) cat "$dir/channels.json" ;;
  task)
    if [ "$3" = "--state" ]; then case "$4" in done|error|cancelled) touch "$dir/closed" ;; esac; fi
    echo '{}' ;;
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  ask)
    echo apr_1 >&2
    line=$(head -n 1 "$dir/answers" 2>/dev/null)
    if [ -z "$line" ]; then exec sleep 30; fi
    tail -n +2 "$dir/answers" > "$dir/answers.rest"; mv "$dir/answers.rest" "$dir/answers"
    printf '{"id":"apr_1","status":"answered","answer":"%s","answered_by":"mem_joan"}\n' "$line" ;;
  run)
    case "$2" in
      control)
        if [ -f "$dir/control.json" ] && [ ! -f "$dir/first-stop-answer" ]; then touch "$dir/first-stop-answer"; fi
        cat "$dir/control.json" 2>/dev/null || echo '{}' ;;
      stop-seen) touch "$dir/stop-seen" ;;
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"##;

impl World {
    fn nika_dir(&self) -> PathBuf {
        self.path().join("crew-fake")
    }

    /// The fake Nanika: its members and channels, and one task made by joan in #runs.
    fn nika_with_a_task(&self) {
        fs::create_dir_all(self.nika_dir()).unwrap();
        self.write("crew-fake/members.json", MEMBERS);
        self.write("crew-fake/channels.json", r##"[{"channel":{"id":"chan_1","name":"runs"},"unread":0}]"##);
        let task = serde_json::json!([{
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Create the file", "request": "Create built.txt",
            "state": "created", "created_at": 1, "updated_at": 1, "result": null
        }]);
        self.write("crew-fake/tasks.json", &task.to_string());
        self.write("crew-fake/answers", "run\n");
        let nika = self.write("crew-stop", NIKA);
        fs::set_permissions(&nika, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn settings(&self) -> PathBuf {
        let json = format!(
            r##"{{ "agent": "nk", "crew_program": "{}", "server": "http://crew.test", "token": "tok-agent",
                   "allow": ["joan"], "channels": {{"#runs": "{}"}}, "deliver": "never", "poll_seconds": 1,
                   "control_poll_seconds": 1, "state_file": "{}" }}"##,
            self.path().join("crew-stop").display(),
            self.repo().display(),
            self.path().join("serve-state.json").display()
        );
        self.write("serve.json", &json)
    }

    /// Every whole call the fake `nika` recorded, as its arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        let raw = fs::read_to_string(self.nika_dir().join("calls.log")).unwrap_or_default();
        common::whole_records(&raw)
            .map(|record| {
                let mut parts: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                parts.pop();
                parts
            })
            .collect()
    }

    fn run_log(&self) -> String {
        let ids = self.run_ids();
        ids.first().and_then(|id| fs::read_to_string(self.runs().join(id).join("events.jsonl")).ok()).unwrap_or_default()
    }

    /// The events of the run's log of the given `type`.
    fn log_events(&self, kind: &str) -> Vec<serde_json::Value> {
        self.run_log().lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok()).filter(|event| event["type"] == kind).collect()
    }

    fn pid(&self, name: &str) -> Option<u32> {
        fs::read_to_string(self.path().join(name)).ok().and_then(|text| text.trim().parse().ok())
    }

    /// Nanika now names the run: a person pressed Stop.
    fn stop_pressed(&self, run: &str) {
        self.write("crew-fake/control.json", &serde_json::json!({ "stops": [{ "run_id": run, "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 5 }] }).to_string());
    }
}

/// A fake `claude`: it plans when it is asked to write a mission, answers triage with "work", and
/// the worker of the run's phase (the prompt that names the objective) writes its own pid, starts a
/// child of its own, writes that pid too, and hangs.
fn hanging_claude(world: &World) -> PathBuf {
    let script = format!(
        r##"#!/bin/sh
printf '%s\n' '{{"type":"system","subtype":"init","claude_code_version":"2.1.322"}}'
prompt=$(cat)
case "$prompt" in
  *"PHASE: build | OBJECTIVE:"*)
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"Here is the plan.\n```\nPHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n```","total_cost_usd":0.03,"usage":{{"input_tokens":2,"output_tokens":3}}}}'
    ;;
  *"Create built.txt in the repo root"*)
    echo $$ > "{dir}/claude.pid"
    sleep 300 &
    echo $! > "{dir}/child.pid"
    wait
    ;;
  *)
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"{{\"kind\":\"work\",\"size\":\"normal\"}}","total_cost_usd":0.01,"usage":{{"input_tokens":2,"output_tokens":3}}}}'
    ;;
esac
"##,
        dir = world.path().display()
    );
    let path = world.write("claude-hanging", &script);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn serve(world: &World, claude: &Path, config: &Path, stderr_file: &Path) -> Kept {
    Kept(
        world
            .command("claude-all", &[])
            .env("NK_CLAUDE_BIN", claude)
            .args(["serve", "--config", config.to_str().unwrap()])
            .stderr(fs::File::create(stderr_file).unwrap())
            .spawn()
            .unwrap(),
    )
}

/// Stops a `nk serve` the way a service manager does (SIGTERM), so it leaves its run resumable.
fn terminate(child: &Kept) {
    assert!(Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
}

fn wait_until(what: &str, stderr_file: &Path, limit: Duration, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < limit, "{what}; stderr:\n{}", fs::read_to_string(stderr_file).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn closing(calls: &[Vec<String>]) -> Option<(String, String)> {
    calls
        .iter()
        .find(|c| c.first().is_some_and(|v| v == "task") && c.get(2).is_some_and(|a| a == "--state") && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled")))
        .map(|c| (c[3].clone(), c.get(5).cloned().unwrap_or_default()))
}

fn closed_and_idle(calls: &[Vec<String>]) -> bool {
    let at = calls.iter().position(|c| c.first().is_some_and(|v| v == "task") && c.iter().any(|a| a == "done" || a == "error" || a == "cancelled"));
    at.is_some_and(|i| calls[i..].iter().any(|c| c.first().is_some_and(|v| v == "state") && c.iter().any(|a| a == "idle")))
}

fn alive(pid: u32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

/// Ends a process that outlived a killed loop, so none is left behind.
fn end(pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).stderr(std::process::Stdio::null()).status();
    }
}

/// True once the run's worker has started and hangs: its attempt is in the log and it has written
/// its own pid and its child's.
fn worker_hangs(world: &World) -> bool {
    world.log_events("attempt_started").len() == 1 && world.pid("claude.pid").is_some() && world.pid("child.pid").is_some()
}

#[test]
fn a_stop_from_nika_ends_the_run_and_the_workers_whole_process_group_within_five_seconds_of_the_first_answer_that_names_it() {
    let world = World::new();
    world.nika_with_a_task();
    let claude = hanging_claude(&world);
    let config = world.settings();
    let stderr = world.path().join("stderr.txt");
    let mut serving = serve(&world, &claude, &config, &stderr);
    wait_until("the worker never started", &stderr, Duration::from_secs(90), || worker_hangs(&world));
    let (worker, child) = (world.pid("claude.pid").unwrap(), world.pid("child.pid").unwrap());
    assert!(alive(worker) && alive(child), "both are running before the stop (worker {worker}, child {child})");
    let run = world.run_ids().first().cloned().expect("the run has a log folder");

    // A person presses Stop: Nanika now names the run.
    world.stop_pressed(&run);
    wait_until("the worker's process group is still there", &stderr, Duration::from_secs(30), || !alive(worker) && !alive(child));
    let first_answer = fs::metadata(world.nika_dir().join("first-stop-answer")).and_then(|m| m.modified()).expect("Nanika was asked while the stop was pending");
    let gone_after = SystemTime::now().duration_since(first_answer).unwrap_or_default();
    assert!(gone_after < Duration::from_secs(5), "gone within five seconds of the first answer that named the stop: {gone_after:?}");
    wait_until("the stop was never said to be seen", &stderr, Duration::from_secs(30), || world.nika_dir().join("stop-seen").exists());

    wait_until("the task was never closed", &stderr, Duration::from_secs(60), || closed_and_idle(&world.calls()));
    let calls = world.calls();
    let (state, result) = closing(&calls).expect("the task was closed");
    assert_eq!(state, "cancelled");
    assert!(result.starts_with("Stopped by @joan. "), "{result}");
    assert!(result.contains("Nothing had been recorded."), "the worker recorded no change: {result}");
    // Nothing is said in the thread after the closing line, and no delivery was offered.
    let sends: Vec<&String> = calls.iter().filter(|c| c.first().is_some_and(|v| v == "send")).filter_map(|c| c.get(2)).collect();
    assert_eq!(sends.last().map(|s| s.as_str()), Some(result.as_str()), "the closing line is the last thing said: {sends:?}");
    let closing_at = calls.iter().position(|c| c.first().is_some_and(|v| v == "task") && c.iter().any(|a| a == "cancelled")).unwrap();
    assert!(!calls[closing_at..].iter().any(|c| c.first().is_some_and(|v| v == "send")), "no message after the closing: {:#?}", &calls[closing_at..]);

    // The run's log: the name, once, and then a cancelled finish.
    let requested = world.log_events("cancel_requested");
    assert_eq!(requested.len(), 1, "{}", world.run_log());
    assert_eq!(requested[0]["by"], "@joan in Nanika");
    let finished = world.log_events("run_finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0]["outcome"]["outcome"], "cancelled", "{}", finished[0]);
    assert!(requested[0]["seq"].as_u64() < finished[0]["seq"].as_u64(), "the name comes just before the end");

    common::interrupt(&serving);
    wait_for_exit(&mut serving, Duration::from_secs(30));
}

#[test]
fn a_loop_killed_between_writing_the_stop_and_cancelling_the_run_finishes_the_run_when_it_starts_again_and_never_carries_it_on() {
    let world = World::new();
    world.nika_with_a_task();
    let claude = hanging_claude(&world);
    let config = world.settings();
    let first_stderr = world.path().join("first-stderr.txt");

    let mut first = serve(&world, &claude, &config, &first_stderr);
    wait_until("the worker never started", &first_stderr, Duration::from_secs(90), || worker_hangs(&world));
    let (worker, child) = (world.pid("claude.pid"), world.pid("child.pid"));
    // Killed for good, as a crash would: the run's log is left open.
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    end(worker);
    end(child);
    assert!(world.log_events("run_finished").is_empty(), "the log is still open");
    assert_eq!(world.log_events("attempt_started").len(), 1);

    // What (a) would have written down before the loop died: the stop, in the task's entry. Nanika was
    // never told it was seen.
    let state_file = world.path().join("serve-state.json");
    let mut state: serde_json::Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let entry = state["tasks"]["task_1"].as_object_mut().expect("the entry of the task");
    let run = entry.get("run").and_then(|run| run.as_str()).expect("the entry knows the run").to_string();
    entry.insert("stop".into(), serde_json::json!({ "by": "mem_joan", "by_username": "joan", "at": 5, "run": run }));
    fs::write(&state_file, serde_json::to_string_pretty(&state).unwrap()).unwrap();
    world.write("crew-fake/tasks.json", &fs::read_to_string(world.nika_dir().join("tasks.json")).unwrap().replace("\"state\":\"created\"", "\"state\":\"working\""));
    assert!(!world.nika_dir().join("stop-seen").exists(), "the dead loop never said it");
    let before = world.calls().len();

    let second_stderr = world.path().join("second-stderr.txt");
    let mut second = serve(&world, &claude, &config, &second_stderr);
    wait_until("the task was never closed after the restart", &second_stderr, Duration::from_secs(90), || closed_and_idle(&world.calls().split_off(before)));
    let after = world.calls().split_off(before);
    let (state, result) = closing(&after).expect("the task was closed");
    assert_eq!(state, "cancelled");
    assert!(result.starts_with("Stopped by @joan. "), "{result}");
    assert!(!after.iter().any(|c| c.first().is_some_and(|v| v == "send") && c.get(2).is_some_and(|t| t.to_lowercase().contains("carrying on"))), "a stopped run is not carried on: {after:#?}");
    assert!(world.nika_dir().join("stop-seen").exists(), "the start tells Nanika the stop was seen");
    // No second attempt: the run was finished, not carried on. The name is in the log once.
    assert_eq!(world.log_events("attempt_started").len(), 1, "{}", world.run_log());
    let requested = world.log_events("cancel_requested");
    assert_eq!(requested.len(), 1, "{}", world.run_log());
    assert_eq!(requested[0]["by"], "@joan in Nanika");
    let finished = world.log_events("run_finished");
    assert_eq!(finished.len(), 1, "{}", world.run_log());
    assert_eq!(finished[0]["outcome"]["outcome"], "cancelled", "{}", finished[0]);

    common::interrupt(&second);
    wait_for_exit(&mut second, Duration::from_secs(30));
}

#[test]
fn a_stop_pressed_while_the_loop_is_down_is_found_before_the_run_is_carried_on_and_no_worker_starts_again() {
    let world = World::new();
    world.nika_with_a_task();
    let claude = hanging_claude(&world);
    let config = world.settings();
    let first_stderr = world.path().join("first-stderr.txt");

    // The first life: the worker hangs; the loop is stopped gently, as Ctrl-C or a service manager does.
    let mut first = serve(&world, &claude, &config, &first_stderr);
    wait_until("the worker never started", &first_stderr, Duration::from_secs(90), || worker_hangs(&world));
    let (old_worker, old_child) = (world.pid("claude.pid").unwrap(), world.pid("child.pid").unwrap());
    let run = world.run_ids().first().cloned().expect("the run has a log folder");
    terminate(&first);
    wait_for_exit(&mut first, Duration::from_secs(30));
    assert!(world.log_events("run_finished").is_empty(), "the run was left open, to be carried on");
    end(Some(old_worker));
    end(Some(old_child));

    // While the loop is down, a person presses Stop.
    world.stop_pressed(&run);
    world.write("crew-fake/tasks.json", &fs::read_to_string(world.nika_dir().join("tasks.json")).unwrap().replace("\"state\":\"created\"", "\"state\":\"working\""));
    let before = world.calls().len();

    let second_stderr = world.path().join("second-stderr.txt");
    let mut second = serve(&world, &claude, &config, &second_stderr);
    wait_until("the task was never closed after the restart", &second_stderr, Duration::from_secs(90), || closed_and_idle(&world.calls().split_off(before)));
    let after = world.calls().split_off(before);
    let (state, result) = closing(&after).expect("the task was closed");
    assert_eq!(state, "cancelled");
    assert!(result.starts_with("Stopped by @joan. "), "{result}");
    // No worker started again: one attempt in the log, and the worker's own pid file was not written again.
    assert_eq!(world.log_events("attempt_started").len(), 1, "{}", world.run_log());
    assert_eq!(world.pid("claude.pid"), Some(old_worker), "no new worker wrote its pid");
    assert!(!after.iter().any(|c| c.first().is_some_and(|v| v == "send") && c.get(2).is_some_and(|t| t.to_lowercase().contains("carrying on"))), "{after:#?}");
    let requested = world.log_events("cancel_requested");
    assert_eq!(requested.len(), 1, "{}", world.run_log());
    assert_eq!(requested[0]["by"], "@joan in Nanika");
    assert_eq!(world.log_events("run_finished").len(), 1);
    assert!(world.nika_dir().join("stop-seen").exists(), "Nanika was told");

    common::interrupt(&second);
    wait_for_exit(&mut second, Duration::from_secs(30));
}
