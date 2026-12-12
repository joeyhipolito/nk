//! Round 3 of `nk-stop`, item 1: **a stop that was found is never followed by work.** When the question
//! asked before a run is carried on names the run and the stop cannot be written into the state file,
//! the run is not carried on in this start: the write is tried three times a second apart, and if it
//! still fails the task is left as it is (working, not resumed, no watcher) with one note; the next
//! start asks again.
//!
//! Round 4: the person is also told where they look: the loop says so once in the task's thread.
//!
//! The loop plays against a small fake `nika` and a simulated resume. Every wait is bounded.

use crate::{HistoryFn, ResumeFn, ServeConfig, serve};
use nk_core::{CancelToken, Event, EventKind, HumanGate, MissionRunner, Outcome, Reporter, RunId, RunOutcome, RunSummary};
use nk_plan::Plan;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
us=$(printf '\037'); rs=$(printf '\036'); rec=""
for a in "$@"; do rec="$rec$a$us"; done
until mkdir "$dir/.lock" 2>/dev/null; do :; done
printf '%s' "$rec$rs" >> "$dir/calls.log"
rmdir "$dir/.lock"
case "$1" in
  tasks)
    st=$(cat "$dir/task-state" 2>/dev/null || echo created)
    case "$st" in
      done|error|cancelled) echo '[]' ;;
      *) printf '['; sed "s/__STATE__/$st/" "$dir/task.json"; printf ']' ;;
    esac ;;
  members) cat "$dir/members.json" ;;
  channels) echo '[]' ;;
  task) if [ "$3" = "--state" ]; then echo "$4" > "$dir/task-state"; fi; echo '{}' ;;
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  run)
    case "$2" in
      control) cat "$dir/control.json" 2>/dev/null || echo '{}' ;;
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"#;

const RUN: &str = "run_sim1";

/// What the loop says in the task's thread when a stop was found and could not be written down.
const HOLD_SAID: &str = "A person asked to stop this run, but I could not record that on this Mac, so I have not carried the run on. It is finished as stopped the next time I start.";

struct World {
    dir: TempDir,
}

impl World {
    /// A task Nanika lists as `working`, an entry that says its run was in progress when the loop went down
    /// (no stop), and a Nanika that names that run in `run control`: a person pressed Stop meanwhile.
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, crate::fakenika::script(SCRIPT)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let world = Self { dir };
        world.set("members.json", r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#);
        world.set("task-state", "working");
        let task = serde_json::json!({
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Add the parser", "request": "Add the parser",
            "state": "__STATE__", "created_at": 1, "updated_at": 1, "result": null
        });
        world.set("task.json", &task.to_string());
        let entry = serde_json::json!({
            "run": RUN, "closing": null,
            "carry": { "goal": "Add the parser", "repo": null, "size": null, "feedback": [], "plan": null, "answering": false, "phase": "build" }
        });
        world.set("serve-state.json", &serde_json::json!({ "tasks": { "task_1": entry } }).to_string());
        let stop = serde_json::json!({ "run_id": RUN, "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 5 });
        world.set("control.json", &serde_json::json!({ "stops": [stop] }).to_string());
        world
    }

    fn set(&self, file: &str, contents: &str) {
        std::fs::write(self.dir.path().join(file), contents).unwrap();
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(file)).unwrap_or_default()
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let raw = crate::fakenika::raw_calls(self.dir.path());
        raw.rsplit_once('\x1e')
            .map_or("", |(whole, _)| whole)
            .split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut parts: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                parts.pop();
                parts
            })
            .collect()
    }

    fn closing(&self) -> Option<(String, String)> {
        self.calls()
            .iter()
            .find(|c| c.first().is_some_and(|v| v == "task") && c.get(2).is_some_and(|a| a == "--state") && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled")))
            .map(|c| (c[3].clone(), c.get(5).cloned().unwrap_or_default()))
    }

    /// The messages posted in the task's thread: `send <channel> <text> --thread <root>`.
    fn thread_messages(&self) -> Vec<String> {
        self.calls()
            .iter()
            .filter(|c| c.first().is_some_and(|v| v == "send") && c.get(1).is_some_and(|v| v == "chan_1") && c.get(3).is_some_and(|v| v == "--thread") && c.get(4).is_some_and(|v| v == "msg_root"))
            .filter_map(|c| c.get(2).cloned())
            .collect()
    }

    fn config(&self) -> ServeConfig {
        let mut config = ServeConfig::new(self.dir.path().join("crew"), "nk", self.dir.path().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 3;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        config.control_poll = Duration::from_millis(20);
        config
    }
}

fn event(seq: u64, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 * seq, run: RunId::from(RUN), phase: None, attempt: None, kind }
}

/// What the simulated resume saw: how often it was called, and what its token said once the log was read.
#[derive(Default)]
struct Resumed {
    calls: AtomicU32,
    cancelled_by: Mutex<Option<Option<String>>>,
}

/// A resume that behaves as the engine does: the history is given first, then the run ends as
/// cancelled when its token says so.
fn resume_that_records(world: &World, resumed: Arc<Resumed>) -> Arc<ResumeFn> {
    let dir = world.dir.path().to_path_buf();
    Arc::new(move |run: &str, _r: Arc<dyn Reporter>, _g: Arc<dyn HumanGate>, learn: Arc<HistoryFn>, cancel: &CancelToken| {
        resumed.calls.fetch_add(1, Ordering::SeqCst);
        let history = vec![
            event(1, EventKind::WorkspaceReady { path: "/wt/run_sim1".into(), branch: "nk/run_sim1".into(), base_commit: "abc1234".into() }),
            event(2, EventKind::ChangeRecorded { commit: "def5678".into(), files_changed: 1, insertions: 2, deletions: 0 }),
        ];
        learn(&history);
        *resumed.cancelled_by.lock().unwrap() = Some(cancel.cancelled_by().map(str::to_string));
        let cancelled = cancel.is_cancelled();
        let mut events = history;
        let outcome = if cancelled { RunOutcome::Cancelled } else { RunOutcome::Accepted };
        events.push(event(3, EventKind::RunFinished { outcome: outcome.clone() }));
        let log_path = dir.join("events.jsonl");
        let lines: Vec<String> = events.iter().map(|e| serde_json::to_string(e).unwrap()).collect();
        std::fs::write(&log_path, format!("{}\n", lines.join("\n"))).unwrap();
        Ok(RunSummary { run: RunId::from(run), outcome, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path })
    })
}

/// Runs the loop until `done` is true (20 seconds at most; it panics with what it saw if not), then stops it.
/// Returns the loop's own log lines.
fn drive(world: &World, resume: Arc<ResumeFn>, done: impl Fn(&World, &[String]) -> bool) -> Vec<String> {
    let config = {
        let mut config = world.config();
        config.resume = Some(resume);
        config
    };
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            serve(
                &config,
                &|_, _| Err::<Plan, _>(nk_core::Fault::internal("no planning in this test")),
                &|_, _| Err::<Arc<dyn MissionRunner>, _>(nk_core::Fault::internal("no new run in this test")) as Outcome<Arc<dyn MissionRunner>>,
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        let started = Instant::now();
        loop {
            if done(world, &log.lock().unwrap()) {
                break;
            }
            if started.elapsed() > crate::fakenika::LONG {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point.\ncalls: {:#?}\nlog: {:#?}", world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap().unwrap();
    });
    log.into_inner().unwrap()
}

fn stop_seen_calls(world: &World) -> usize {
    world.calls().iter().filter(|c| c.first().is_some_and(|v| v == "run") && c.get(1).is_some_and(|v| v == "stop-seen")).count()
}

#[test]
fn a_stop_that_was_found_but_cannot_be_written_down_leaves_the_task_as_it_is_and_the_next_start_finishes_the_run_as_stopped() {
    let world = World::new();
    let before = world.read("serve-state.json");
    // Writing the state file fails every time: its temporary file cannot be made.
    let obstacle = world.dir.path().join("serve-state.json.tmp");
    std::fs::create_dir(&obstacle).unwrap();

    let resumed = Arc::new(Resumed::default());
    let began = Instant::now();
    let log = drive(&world, resume_that_records(&world, resumed.clone()), |_, log| log.iter().any(|line| line.contains("left as it is")));
    assert!(began.elapsed() >= Duration::from_secs(2), "the write was tried three times, a second apart: {:?}", began.elapsed());
    // Let the loop go round a few more times: it must not carry the run on, nor watch it.
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(resumed.calls.load(Ordering::SeqCst), 0, "no resume was called: no work follows a stop that was found");
    assert_eq!(stop_seen_calls(&world), 0, "Nanika is not told about a stop that could not be written down");
    assert_eq!(world.read("serve-state.json"), before, "the entry is unchanged");
    assert!(world.closing().is_none(), "the task is left working");
    assert_eq!(log.iter().filter(|line| line.contains("left as it is")).count(), 1, "one note: {log:?}");

    // The write works again: the next start asks again, and finishes the run as stopped.
    std::fs::remove_dir(&obstacle).unwrap();
    let again = Arc::new(Resumed::default());
    drive(&world, resume_that_records(&world, again.clone()), |world, _| world.closing().is_some() && world.calls().iter().any(|c| c.first().is_some_and(|v| v == "state") && c.iter().any(|a| a == "idle")));
    assert_eq!(again.calls.load(Ordering::SeqCst), 1);
    assert_eq!(*again.cancelled_by.lock().unwrap(), Some(Some("@joan in Nanika".to_string())), "handed over already cancelled, so no work is done");
    assert_eq!(world.closing().map(|(state, line)| (state, line.starts_with("Stopped by @joan."))), Some(("cancelled".to_string(), true)));
    assert_eq!(stop_seen_calls(&world), 1);
}

/// Round 4: the person is told where they look. The loop says once, in the task's thread, that the
/// stop could not be recorded and the run was not carried on; the note in its own log stays.
#[test]
fn a_stop_that_could_not_be_written_down_is_said_once_in_the_tasks_thread() {
    let world = World::new();
    let obstacle = world.dir.path().join("serve-state.json.tmp");
    std::fs::create_dir(&obstacle).unwrap();

    let resumed = Arc::new(Resumed::default());
    let log = drive(&world, resume_that_records(&world, resumed.clone()), |world, log| log.iter().any(|line| line.contains("left as it is")) && !world.thread_messages().is_empty());
    // The loop goes round a few more times; the thread is still told only once.
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(world.thread_messages(), [HOLD_SAID], "once, in these words: {:?}", world.calls());
    assert_eq!(log.iter().filter(|line| line.contains("left as it is")).count(), 1, "the note in the loop's own log stays: {log:?}");
    assert_eq!(resumed.calls.load(Ordering::SeqCst), 0);
}

/// `PathBuf` is used for the world's folder only through `TempDir`; this keeps the import honest.
#[allow(dead_code)]
fn _path(world: &World) -> PathBuf {
    world.dir.path().to_path_buf()
}
