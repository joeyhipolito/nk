//! A person stops a run from Nanika. The loop plays against a fake `nika` that
//! records every call whole and answers `run control` from a file, a simulated run that holds until
//! its token is cancelled (and says, when it sees that, who cancelled it), and a simulated resume.
//!
//! The fake `nika` copies the loop's state file when it is told `run stop-seen`, so a test can say
//! what the state file held at that moment: the stop is in it before Nanika is told. With the flag
//! `seen-slow` it takes a second to say it was seen, so a test can see that the run was cancelled
//! first. Round 2 adds the cases the first outside review found missing: a stop pressed while the
//! loop was down, a loop killed after the state write, a state write that fails, a stop written just
//! as the run ends by itself, Ctrl-C and a stop in both orders, a stop for another run of the task,
//! a withdraw that does not answer, and a log that ends and was never sent.

use crate::state::StateFile;
use crate::{DeliverSetting, HistoryFn, ResumeFn, ServeConfig, serve};
use nk_core::{
    CancelToken, Event, EventKind, FailReason, HumanAsk, HumanGate, Level, MissionRunner, MissionSpec, Outcome, PhaseKind, PhaseOutcome, Reporter, RunId, RunOutcome, RunSummary,
};
use nk_plan::Plan;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
  send)
    case "$3" in
      "Stopped from Nanika"*) if [ -f "$dir/refuse-closing" ]; then echo 'crew: forbidden: you are not in this channel' >&2; exit 1; fi ;;
    esac
    n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  ask)
    wait=no
    for a in "$@"; do [ "$a" = "--wait" ] && wait=yes; done
    plan=no
    case "$2" in "Run this plan?"|"Run the plan for "*) plan=yes ;; esac
    if [ "$wait" = yes ] || [ "$plan" = yes ]; then
      n=$(cat "$dir/pn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/pn"
      echo "apr_p$n" >&2
      line=$(head -n 1 "$dir/answers" 2>/dev/null)
      if [ -z "$line" ]; then
        # A question from inside a run is waited for; the plan's question is put and stays open.
        if [ "$plan" = yes ]; then echo "{\"id\":\"apr_p$n\",\"status\":\"pending\",\"answer\":null,\"answered_by\":null}"; exit 0; fi
        exec sleep 30
      fi
      tail -n +2 "$dir/answers" > "$dir/answers.rest"; mv "$dir/answers.rest" "$dir/answers"
      printf '{"id":"apr_p%s","status":"answered","answer":"%s","answered_by":"mem_joan"}\n' "$n" "$line"
    else
      echo apr_d1 >&2
      echo '{"id":"apr_d1","status":"pending","answer":null,"answered_by":null}'
    fi ;;
  approvals)
    if [ "$2" = withdraw ]; then
      if [ -f "$dir/withdraw-hang" ]; then exec sleep 30; fi
      echo '{}'
    else echo '[]'; fi ;;
  run)
    case "$2" in
      control)
        if [ -f "$dir/control-exit4" ]; then echo 'crew: this server does not know "run control": it is older than this nika, so it cannot do that yet' >&2; exit 4; fi
        if [ -f "$dir/control-refused" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        if [ -f "$dir/control-refused-after-first" ]; then
          n=$(cat "$dir/control-n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/control-n"
          if [ "$n" -gt 1 ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        fi
        if [ -f "$dir/control-slow" ]; then sleep 1; fi
        cat "$dir/control.json" 2>/dev/null || echo '{}' ;;
      stop-seen)
        cp "$dir/serve-state.json" "$dir/state-at-seen.json" 2>/dev/null
        if [ -f "$dir/seen-slow" ]; then sleep 1; fi
        touch "$dir/stop-seen-called"
        if [ -f "$dir/seen-fail" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi ;;
      append) cat >> "$dir/appended.log"; echo '{}' ;;
      show)
        if [ -f "$dir/held" ]; then echo "{\"event_count\":$(cat "$dir/held"),\"state\":\"running\"}"; else echo 'crew: run not found' >&2; exit 1; fi ;;
      *) echo '{}' ;;
    esac ;;
  screen) cat > /dev/null ;;
  *) echo '{}' ;;
esac
"#;

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;
const RUN: &str = "run_sim1";

/// The scene: a fake `nika` folder, a throwaway repo, and the loop's state file beside them.
struct World {
    dir: TempDir,
    repo: PathBuf,
}

impl World {
    fn new(task_state: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, crate::fakenika::script(SCRIPT)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let world = Self { dir, repo };
        world.set("members.json", MEMBERS);
        world.set("answers", "run\n");
        world.set("task-state", task_state);
        let task = serde_json::json!({
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Add the parser",
            "request": format!("Add the parser repo:{}", world.repo.display()),
            "state": "__STATE__", "created_at": 1, "updated_at": 1, "result": null
        });
        world.set("task.json", &task.to_string());
        world
    }

    fn set(&self, file: &str, contents: &str) {
        std::fs::write(self.dir.path().join(file), contents).unwrap();
    }

    fn config(&self, poll: Duration) -> ServeConfig {
        let mut config = ServeConfig::new(self.dir.path().join("crew"), "nk", self.dir.path().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 3;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        config.control_poll = poll;
        config
    }

    fn state(&self) -> StateFile {
        StateFile::open(&self.dir.path().join("serve-state.json")).unwrap()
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

    fn calls_of(&self, verb: &str, second: Option<&str>) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some(verb) && second.is_none_or(|s| c.get(1).map(String::as_str) == Some(s))).collect()
    }

    /// What the thread was told, in order.
    fn sends(&self) -> Vec<String> {
        self.calls_of("send", None).iter().filter_map(|c| c.get(2).cloned()).collect()
    }

    /// The call that closed the task: its state and its result.
    fn closing(&self) -> Option<(String, String)> {
        self.calls_of("task", None)
            .iter()
            .find(|c| c.get(2).map(String::as_str) == Some("--state") && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled")))
            .map(|c| (c[3].clone(), c.get(5).cloned().unwrap_or_default()))
    }

    fn stop_for(&self, run: &str, task: Option<&str>, username: Option<&str>) {
        let mut stop = serde_json::json!({ "run_id": run, "at": 5 });
        if let Some(task) = task {
            stop["task_id"] = task.into();
        }
        if let Some(name) = username {
            stop["by"] = "mem_joan".into();
            stop["by_username"] = name.into();
        }
        self.set("control.json", &serde_json::json!({ "stops": [stop] }).to_string());
    }

    /// The state file as a loop that went down with the task's run in progress leaves it: the run, where
    /// the task stood, and (when given) a stop. The stop is given as JSON so that this reads the same
    /// whatever fields a stop has.
    fn left_by_a_loop_that_went_down(&self, stop: Option<serde_json::Value>) {
        self.set("task-state", "working");
        let mut entry = serde_json::json!({
            "run": RUN, "closing": null,
            "carry": { "goal": "Add the parser", "repo": null, "size": null, "feedback": [], "plan": null, "answering": false, "phase": "build" }
        });
        if let Some(stop) = stop {
            entry["stop"] = stop;
        }
        self.set("serve-state.json", &serde_json::json!({ "tasks": { "task_1": entry } }).to_string());
    }
}

fn joan_stop(run: Option<&str>) -> serde_json::Value {
    let mut stop = serde_json::json!({ "by": "mem_joan", "by_username": "joan", "at": 5 });
    if let Some(run) = run {
        stop["run"] = run.into();
    }
    stop
}

fn closed_and_idle(calls: &[Vec<String>]) -> bool {
    let closes = |c: &Vec<String>| c.first().is_some_and(|v| v == "task") && c.get(2).is_some_and(|a| a == "--state") && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled"));
    calls.iter().position(closes).is_some_and(|i| calls[i..].iter().any(|c| c.first().is_some_and(|v| v == "state") && c.get(1).is_some_and(|a| a == "idle")))
}

fn plan() -> Plan {
    let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    Plan { spec, text: "PHASE: build | OBJECTIVE: x".into(), tries: 1, usage: nk_core::Usage::default(), concerns: vec![] }
}

/// What the simulated run saw and did.
#[derive(Default)]
struct Seen {
    started: AtomicBool,
    /// The run has chosen how it ends (by itself) and is about to return.
    decided: AtomicBool,
    /// Who the run's token said cancelled it: the outer `Option` is "was it cancelled".
    cancelled_by: Mutex<Option<Option<String>>>,
    /// Whether `run stop-seen` had already been said when the run saw the cancel.
    seen_called_when_cancel_seen: AtomicBool,
    /// Whether the loop's own token was cancelled when the run saw its cancel.
    loop_cancelled: AtomicBool,
    question_ended_at: Mutex<Option<Instant>>,
}

/// A simulated run: goes through a workspace and a phase, then holds until it is cancelled.
#[derive(Clone)]
struct Hold {
    dir: PathBuf,
    /// Records a change on the branch before it holds.
    change: bool,
    /// Says the workspace was left in place because it held unfinished changes.
    left_in_place: bool,
    /// A question the run asks through the gate before it holds.
    ask: Option<HumanAsk>,
    /// The run ends by itself, accepted, after this long.
    finish_after: Option<Duration>,
    /// After it has chosen to end by itself, the run takes this long to return.
    linger: Duration,
    seen: Arc<Seen>,
    /// The loop's own token, which Ctrl-C trips.
    parent: CancelToken,
}

struct HoldRunner {
    hold: Hold,
    reporter: Arc<dyn Reporter>,
    gate: Arc<dyn HumanGate>,
}

fn event(seq: u64, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 * seq, run: RunId::from(RUN), phase: None, attempt: None, kind }
}

impl MissionRunner for HoldRunner {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        let hold = &self.hold;
        let mut events = vec![
            event(1, EventKind::RunStarted { title: spec.title.clone(), repo: None, phases: vec!["build".into()], spec: spec.clone(), effort_recorded: false }),
            event(2, EventKind::WorkspaceReady { path: "/wt/run_sim1".into(), branch: "nk/run_sim1".into(), base_commit: "abc1234".into() }),
            event(3, EventKind::PhaseStarted { kind: PhaseKind::Work }),
        ];
        if hold.change {
            events.push(event(4, EventKind::ChangeRecorded { commit: "def5678".into(), files_changed: 1, insertions: 2, deletions: 0 }));
        }
        for e in &events {
            self.reporter.on_event(e);
        }
        hold.seen.started.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let mut cancelled = false;
        if let Some(ask) = &hold.ask {
            let asked = event(events.len() as u64 + 1, EventKind::HumanAsked { ask: ask.clone() });
            self.reporter.on_event(&asked);
            events.push(asked);
            if self.gate.ask(&RunId::from(RUN), ask, cancel).is_err() {
                *hold.seen.question_ended_at.lock().unwrap() = Some(Instant::now());
                cancelled = true;
            }
        }
        while !cancelled && !cancel.is_cancelled() {
            if hold.finish_after.is_some_and(|after| started.elapsed() >= after) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let cancelled = cancelled || cancel.is_cancelled();
        if !cancelled {
            // The run has chosen to end by itself; it takes a while to return.
            hold.seen.decided.store(true, Ordering::SeqCst);
            std::thread::sleep(hold.linger);
        }
        let reported = events.len();
        if cancelled {
            *hold.seen.cancelled_by.lock().unwrap() = Some(cancel.cancelled_by().map(str::to_string));
            hold.seen.seen_called_when_cancel_seen.store(hold.dir.join("stop-seen-called").exists(), Ordering::SeqCst);
            hold.seen.loop_cancelled.store(hold.parent.is_cancelled(), Ordering::SeqCst);
            if let Some(by) = cancel.cancelled_by() {
                events.push(event(events.len() as u64 + 1, EventKind::CancelRequested { by: by.to_string() }));
            }
        }
        if hold.left_in_place {
            events.push(event(events.len() as u64 + 1, EventKind::Note { level: Level::Warn, message: "workspace /wt/run_sim1 was left in place: it has uncommitted changes".into() }));
        }
        let outcome = if cancelled { RunOutcome::Cancelled } else { RunOutcome::Accepted };
        let phase_outcome = if cancelled { PhaseOutcome::Failed { why: FailReason::Cancelled } } else { PhaseOutcome::Passed };
        events.push(event(events.len() as u64 + 1, EventKind::PhaseFinished { outcome: phase_outcome }));
        events.push(event(events.len() as u64 + 1, EventKind::RunFinished { outcome: outcome.clone() }));
        for e in events.iter().skip(reported) {
            self.reporter.on_event(e);
        }
        let log_path = write_log(&hold.dir, &events);
        Ok(RunSummary { run: RunId::from(RUN), outcome, duration_ms: 1_000, cost_usd: Some(0.1), attempts: 1, log_path })
    }
}

fn write_log(dir: &std::path::Path, events: &[Event]) -> PathBuf {
    let path = dir.join("events.jsonl");
    let lines: Vec<String> = events.iter().map(|e| serde_json::to_string(e).unwrap()).collect();
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    path
}

impl Hold {
    fn new(world: &World, parent: &CancelToken) -> Self {
        Self {
            dir: world.dir.path().to_path_buf(),
            change: true,
            left_in_place: false,
            ask: None,
            finish_after: None,
            linger: Duration::ZERO,
            seen: Arc::new(Seen::default()),
            parent: parent.clone(),
        }
    }
}

struct Driven {
    log: Vec<String>,
}

/// Cancels the loop when it is dropped, so it stops on every way out, a panic of a check included.
struct StopLoop<'a>(&'a CancelToken);

impl Drop for StopLoop<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Runs the loop until `done` is true of the world (30 seconds at most), then stops it. While it
/// runs, `during` is done on another thread once the run has started, and is given the run's `Hold`.
fn drive(
    world: &World,
    config: &ServeConfig,
    resume: Option<Arc<ResumeFn>>,
    tweak: impl Fn(&mut Hold),
    during: impl Fn(&World, &Hold) + Sync,
    done: impl Fn(&World) -> bool,
) -> (Driven, Hold) {
    let cancel = CancelToken::new();
    let mut hold = Hold::new(world, &cancel);
    tweak(&mut hold);
    let mut config = config.clone();
    config.resume = resume;
    let log = Mutex::new(Vec::<String>::new());
    let runner_hold = hold.clone();
    std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            serve(
                &config,
                &|_, _| Ok(plan()),
                &|reporter, gate| Ok(Arc::new(HoldRunner { hold: runner_hold.clone(), reporter, gate }) as Arc<dyn MissionRunner>),
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        let helper = scope.spawn(|| {
            let begun = Instant::now();
            while !hold.seen.started.load(Ordering::SeqCst) {
                if begun.elapsed() > Duration::from_secs(25) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            during(world, &hold);
        });
        let started = Instant::now();
        while !done(world) {
            if started.elapsed() > Duration::from_secs(30) {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point.\ncalls: {:#?}\nlog: {:#?}", world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap().unwrap();
        helper.join().unwrap();
    });
    (Driven { log: log.into_inner().unwrap() }, hold)
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A run that holds; once it has started, `then` is done (usually: Nanika starts answering with a
/// stop); ends when the task is closed and the agent idle.
fn stopped_run(world: &World, config: &ServeConfig, tweak: impl Fn(&mut Hold), then: impl Fn(&World, &Hold) + Sync) -> (Driven, Hold) {
    drive(world, config, None, tweak, then, |w| closed_and_idle(&w.calls()))
}

/// A run that ends by itself, accepted, after `millis`.
fn short_run(world: &World, config: &ServeConfig, millis: u64) -> (Driven, Hold) {
    drive(world, config, None, |hold| hold.finish_after = Some(Duration::from_millis(millis)), |_, _| {}, |w| closed_and_idle(&w.calls()))
}

// ----------------------------------------------------------------------- items 2, 3 and 5

#[test]
fn a_stop_is_written_down_then_the_run_is_cancelled_by_name_then_nika_is_told_and_the_task_closes_with_who_and_what_was_kept() {
    let world = World::new("created");
    // Nanika takes a second to hear that the stop was seen: the run has been cancelled before that.
    world.set("seen-slow", "");
    let config = world.config(Duration::from_millis(20));
    let (driven, hold) = stopped_run(&world, &config, |_| {}, |w, _| w.stop_for(RUN, Some("task_1"), Some("joan")));

    // (a) the stop is in the state file when Nanika is told, with the run it was for.
    let at_seen = std::fs::read_to_string(world.dir.path().join("state-at-seen.json")).unwrap();
    assert!(at_seen.contains("\"by_username\": \"joan\"") && at_seen.contains("\"by\": \"mem_joan\""), "{at_seen}");
    assert!(at_seen.contains(&format!("\"run\": \"{RUN}\"")), "the stop keeps the run id it was for: {at_seen}");
    assert_eq!(world.calls_of("run", Some("stop-seen")), [["run", "stop-seen", RUN]]);
    // (b) the run is cancelled by name, on its own token and not the loop's, while Nanika is still being told.
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), Some(Some("@joan in Nanika".to_string())));
    assert!(!hold.seen.seen_called_when_cancel_seen.load(Ordering::SeqCst), "the worker's group starts to go at once; Nanika is told while it goes");
    assert!(!hold.seen.loop_cancelled.load(Ordering::SeqCst), "the loop's own token was not touched: Ctrl-C keeps its meaning");

    // The closing line: who, and what was kept. It is the last thing said in the thread.
    let line = "Stopped by @joan. Its finished work is on branch nk/run_sim1.";
    assert_eq!(world.closing(), Some(("cancelled".to_string(), line.to_string())), "{:#?}", world.calls());
    assert_eq!(world.sends().last().map(String::as_str), Some(line), "{:#?}", world.sends());
    assert_eq!(world.sends().iter().filter(|text| text.starts_with("Stopped")).count(), 1);
    // No delivery step for a stopped run, and the agent is idle.
    assert!(world.calls_of("approvals", None).is_empty(), "{:#?}", world.calls());
    // No question of any title but the plan's (which is put without waiting too): a renamed delivery question would fail this.
    assert!(!world.calls().iter().any(|c| c.first().is_some_and(|v| v == "ask") && !c.iter().any(|a| a == "--wait") && c.get(1).is_some_and(|title| !crate::server::names::is_plan_title(title))), "no delivery question: {:#?}", world.calls());
    assert!(closed_and_idle(&world.calls()));
    assert_eq!(world.state().get("task_1").unwrap(), None, "the task is forgotten once closed");
    assert!(driven.log.iter().any(|l| l.contains("stopped from Nanika")), "{:?}", driven.log);
}

#[test]
fn a_run_with_nothing_recorded_says_so_and_a_folder_left_in_place_is_said_in_the_words_the_engine_used() {
    let world = World::new("created");
    let config = world.config(Duration::from_millis(20));
    stopped_run(&world, &config, |hold| (hold.change, hold.left_in_place) = (false, true), |w, _| w.stop_for(RUN, Some("task_1"), Some("joan")));
    assert_eq!(
        world.closing(),
        Some(("cancelled".to_string(), "Stopped by @joan. Nothing had been recorded. Its folder was left in place: /wt/run_sim1.".to_string()))
    );
}

#[test]
fn a_failure_to_say_the_stop_was_seen_does_not_stop_the_run_from_being_stopped() {
    let world = World::new("created");
    world.set("seen-fail", "");
    let config = world.config(Duration::from_millis(20));
    let (driven, hold) = stopped_run(&world, &config, |_| {}, |w, _| w.stop_for(RUN, Some("task_1"), Some("joan")));
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), Some(Some("@joan in Nanika".to_string())));
    assert!(driven.log.iter().any(|l| l.contains("could not tell Nanika that the stop")), "{:?}", driven.log);
    assert_eq!(world.closing().map(|(state, _)| state), Some("cancelled".to_string()));
}

#[test]
fn a_state_write_that_fails_is_not_acknowledged_and_does_not_cancel_and_the_next_poll_obeys() {
    let world = World::new("created");
    let config = world.config(Duration::from_millis(20));
    let obstacle = world.dir.path().join("serve-state.json.tmp");
    let (driven, hold) = stopped_run(
        &world,
        &config,
        |_| {},
        |w, hold| {
            // Writing the state file fails (its temporary file cannot be made); then Nanika names the run.
            std::fs::create_dir(&obstacle).unwrap();
            w.stop_for(RUN, Some("task_1"), Some("joan"));
            wait_for("the loop never asked again", || w.calls_of("run", Some("control")).len() >= 4);
            assert!(w.calls_of("run", Some("stop-seen")).is_empty(), "not said seen while it is not written down: {:#?}", w.calls());
            assert!(hold.seen.cancelled_by.lock().unwrap().is_none(), "and not cancelled");
            // The write works again: the next poll obeys.
            std::fs::remove_dir(&obstacle).unwrap();
        },
    );
    assert!(driven.log.iter().any(|l| l.contains("could not write down the stop")), "{:?}", driven.log);
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), Some(Some("@joan in Nanika".to_string())));
    assert_eq!(world.calls_of("run", Some("stop-seen")).len(), 1);
    assert_eq!(world.closing().map(|(state, _)| state), Some("cancelled".to_string()));
}

#[test]
fn a_control_poll_of_zero_never_asks_while_the_run_goes_on() {
    let world = World::new("created");
    let config = world.config(Duration::ZERO);
    short_run(&world, &config, 300);
    assert!(world.calls_of("run", Some("control")).is_empty(), "{:#?}", world.calls());
    assert_eq!(world.closing().map(|(state, _)| state), Some("done".to_string()), "an unstopped run closes as before");
}

// ----------------------------------------------------------------------- items 1, 10

#[test]
fn a_nika_with_no_run_control_is_said_once_and_never_asked_again_until_a_restart() {
    let world = World::new("created");
    world.set("control-exit4", "");
    let config = world.config(Duration::from_millis(20));
    let (driven, _) = short_run(&world, &config, 600);
    assert_eq!(world.calls_of("run", Some("control")).len(), 1, "asked once: {:#?}", world.calls());
    assert_eq!(driven.log.iter().filter(|l| l.contains("no \"run control\"")).count(), 1, "said once: {:?}", driven.log);
}

#[test]
fn a_question_that_fails_is_not_a_stop_and_is_noted_at_most_once_a_minute() {
    let world = World::new("created");
    world.set("control-refused", "");
    let config = world.config(Duration::from_millis(20));
    let (driven, hold) = short_run(&world, &config, 700);
    assert!(world.calls_of("run", Some("control")).len() >= 3, "it kept asking: {:#?}", world.calls());
    assert_eq!(driven.log.iter().filter(|l| l.contains("could not ask Nanika whether task_1 was asked to stop")).count(), 1, "{:?}", driven.log);
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), None, "a failed question is not a stop");
    assert_eq!(world.closing().map(|(state, _)| state), Some("done".to_string()));
    assert!(world.calls_of("run", Some("stop-seen")).is_empty());
}

// ----------------------------------------------------------------------- item 4

#[test]
fn a_question_the_run_is_waiting_on_ends_with_the_run_and_is_withdrawn_in_nika() {
    let world = World::new("created");
    // The plan is approved with "run"; the run's own question gets no answer.
    let config = world.config(Duration::from_millis(20));
    let ask = HumanAsk { ask_id: "a1".into(), title: "Over budget".into(), detail: "d".into(), options: vec!["go on".into(), "stop".into()] };
    let stopped_at = Mutex::new(None::<Instant>);
    let (_, hold) = stopped_run(
        &world,
        &config,
        |hold| hold.ask = Some(ask.clone()),
        |w, _| {
            // The run is now waiting on its question (a `nika ask --wait` that hangs).
            wait_for("the question was never asked", || w.calls_of("ask", None).iter().any(|c| c.iter().any(|a| a == "--wait") && c.iter().any(|a| a.ends_with("Over budget"))));
            *stopped_at.lock().unwrap() = Some(Instant::now());
            w.stop_for(RUN, Some("task_1"), Some("joan"));
        },
    );
    let ended = hold.seen.question_ended_at.lock().unwrap().expect("the question ended");
    let stopped = stopped_at.lock().unwrap().expect("the stop was asked for");
    assert!(ended.saturating_duration_since(stopped) < Duration::from_secs(5), "the wait ended at once: {:?}", ended.saturating_duration_since(stopped));
    let withdrawn = world.calls_of("approvals", Some("withdraw"));
    assert_eq!(withdrawn.len(), 1, "{:#?}", world.calls());
    assert!(withdrawn[0][2].starts_with("apr_p"), "{:?}", withdrawn[0]);
    assert_eq!(world.closing().map(|(state, _)| state), Some("cancelled".to_string()));
}

#[test]
fn a_withdraw_that_does_not_answer_is_given_up_after_the_short_limit_and_the_stop_closes_the_task() {
    let world = World::new("created");
    world.set("withdraw-hang", "");
    let config = world.config(Duration::from_millis(20)); // its command limit is 10 seconds
    let ask = HumanAsk { ask_id: "a1".into(), title: "Over budget".into(), detail: "d".into(), options: vec!["go on".into(), "stop".into()] };
    let stopped_at = Mutex::new(None::<Instant>);
    let (_, hold) = stopped_run(
        &world,
        &config,
        |hold| hold.ask = Some(ask.clone()),
        |w, _| {
            wait_for("the question was never asked", || w.calls_of("ask", None).iter().any(|c| c.iter().any(|a| a == "--wait") && c.iter().any(|a| a.ends_with("Over budget"))));
            *stopped_at.lock().unwrap() = Some(Instant::now());
            w.stop_for(RUN, Some("task_1"), Some("joan"));
        },
    );
    let stopped = stopped_at.lock().unwrap().expect("the stop was asked for");
    assert!(stopped.elapsed() < Duration::from_secs(9), "the withdraw did not hold the end up for its whole ordinary limit: {:?}", stopped.elapsed());
    assert!(hold.seen.question_ended_at.lock().unwrap().is_some());
    assert_eq!(world.calls_of("approvals", Some("withdraw")).len(), 1, "it was tried");
    assert_eq!(world.closing().map(|(state, _)| state), Some("cancelled".to_string()), "the task is closed though the question stayed open in Nanika");
}

// ----------------------------------------------------------------------- Ctrl-C

#[test]
fn ctrl_c_still_leaves_the_run_to_be_carried_on_and_names_nobody() {
    let world = World::new("created");
    let config = world.config(Duration::from_millis(20));
    let resume: Arc<ResumeFn> = Arc::new(|_, _, _, _, _| Err(nk_core::Fault::internal("not used")));
    let (driven, hold) = drive(
        &world,
        &config,
        Some(resume),
        |_| {},
        |_, hold| {
            std::thread::sleep(Duration::from_millis(100));
            hold.parent.cancel();
        },
        |w| w.calls().iter().any(|c| c.first().is_some_and(|v| v == "state") && c.iter().any(|a| a == "stopped")),
    );
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), Some(None), "a Ctrl-C names nobody");
    assert!(world.closing().is_none(), "nothing was closed: {:#?}", world.calls());
    assert!(world.state().get("task_1").unwrap().is_some_and(|entry| entry.stop.is_none()), "no stop was written down");
    assert!(driven.log.iter().any(|l| l.contains("it carries on at the next start")), "{:?}", driven.log);
}

// ----------------------------------------------------------------------- the restart

/// A resume that behaves as the engine does: the history is given first, then the run ends as
/// cancelled when its token says so. It records what the token said once the log was read.
fn resuming(world: &World, history: Vec<Event>, seen: Arc<Mutex<Option<Option<String>>>>, runs: Arc<AtomicU32>) -> Arc<ResumeFn> {
    let dir = world.dir.path().to_path_buf();
    Arc::new(move |run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, learn: Arc<HistoryFn>, cancel: &CancelToken| {
        runs.fetch_add(1, Ordering::SeqCst);
        learn(&history);
        *seen.lock().unwrap() = Some(cancel.cancelled_by().map(str::to_string));
        let mut events = history.clone();
        let cancelled = cancel.is_cancelled();
        if let Some(by) = cancel.cancelled_by().filter(|_| cancelled && !history.iter().any(|e| matches!(e.kind, EventKind::CancelRequested { .. }))) {
            events.push(event(events.len() as u64 + 1, EventKind::CancelRequested { by: by.to_string() }));
        }
        let outcome = if cancelled { RunOutcome::Cancelled } else { RunOutcome::Accepted };
        events.push(event(events.len() as u64 + 1, EventKind::RunFinished { outcome: outcome.clone() }));
        let log_path = write_log(&dir, &events);
        Ok(RunSummary { run: RunId::from(run), outcome, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path })
    })
}

fn history_with_a_change() -> Vec<Event> {
    vec![
        event(1, EventKind::WorkspaceReady { path: "/wt/run_sim1".into(), branch: "nk/run_sim1".into(), base_commit: "abc1234".into() }),
        event(2, EventKind::ChangeRecorded { commit: "def5678".into(), files_changed: 1, insertions: 2, deletions: 0 }),
    ]
}

fn run_the_restart(world: &World, resume: Arc<ResumeFn>) -> Driven {
    let config = world.config(Duration::from_millis(20));
    drive(world, &config, Some(resume), |_| {}, |_, _| {}, |w| closed_and_idle(&w.calls())).0
}

fn fresh_seen() -> (Arc<Mutex<Option<Option<String>>>>, Arc<AtomicU32>) {
    (Arc::new(Mutex::new(None)), Arc::new(AtomicU32::new(0)))
}

#[test]
fn a_task_whose_entry_has_a_stop_is_not_carried_on_its_run_is_finished_as_cancelled_by_name_and_the_task_closes_with_the_line() {
    // As a loop killed between writing the stop and cancelling the run leaves things.
    let world = World::new("working");
    world.left_by_a_loop_that_went_down(Some(joan_stop(Some(RUN))));
    let (seen, runs) = fresh_seen();
    let driven = run_the_restart(&world, resuming(&world, history_with_a_change(), seen.clone(), runs.clone()));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(*seen.lock().unwrap(), Some(Some("@joan in Nanika".to_string())), "the log did not have the name yet, so the token carries it");
    assert!(!world.sends().iter().any(|text| text.to_lowercase().contains("carrying on")), "a stopped run is not carried on: {:#?}", world.sends());
    assert_eq!(world.closing(), Some(("cancelled".to_string(), "Stopped by @joan. Its finished work is on branch nk/run_sim1.".to_string())), "{:?}", driven.log);
    assert_eq!(world.sends().last().map(String::as_str), Some("Stopped by @joan. Its finished work is on branch nk/run_sim1."));
    assert_eq!(world.state().get("task_1").unwrap(), None);
}

#[test]
fn a_stopped_run_the_start_finishes_is_said_seen_to_nika_even_though_the_old_loop_died_before_saying_it() {
    let world = World::new("working");
    world.left_by_a_loop_that_went_down(Some(joan_stop(Some(RUN))));
    let (seen, runs) = fresh_seen();
    run_the_restart(&world, resuming(&world, history_with_a_change(), seen, runs));
    assert_eq!(world.calls_of("run", Some("stop-seen")), [["run", "stop-seen", RUN]], "once");
    let calls = world.calls();
    let said = calls.iter().position(|c| c.get(1).map(String::as_str) == Some("stop-seen")).expect("said");
    let closed = calls.iter().position(|c| c.first().is_some_and(|v| v == "task") && c.iter().any(|a| a == "cancelled")).expect("closed");
    assert!(said < closed, "Nanika is told before the task is closed");
}

#[test]
fn a_stop_seen_that_fails_at_the_start_is_noted_and_changes_nothing_else() {
    let world = World::new("working");
    world.set("seen-fail", "");
    world.left_by_a_loop_that_went_down(Some(joan_stop(Some(RUN))));
    let (seen, runs) = fresh_seen();
    let driven = run_the_restart(&world, resuming(&world, history_with_a_change(), seen, runs));
    assert!(driven.log.iter().any(|l| l.contains("could not tell Nanika that the stop")), "{:?}", driven.log);
    assert_eq!(world.closing().map(|(state, _)| state), Some("cancelled".to_string()));
}

#[test]
fn a_log_that_already_says_who_asked_is_not_given_the_name_again() {
    let world = World::new("working");
    world.left_by_a_loop_that_went_down(Some(joan_stop(Some(RUN))));
    let mut history = history_with_a_change();
    history.push(event(3, EventKind::CancelRequested { by: "@joan in Nanika".into() }));
    let (seen, runs) = fresh_seen();
    run_the_restart(&world, resuming(&world, history, seen.clone(), runs));
    assert_eq!(*seen.lock().unwrap(), Some(None), "the engine would write the line a second time if the token had the name");
    assert_eq!(world.closing().map(|(state, _)| state), Some("cancelled".to_string()));
}

#[test]
fn a_task_with_no_stop_is_carried_on_as_before() {
    let world = World::new("working");
    world.left_by_a_loop_that_went_down(None);
    let (seen, runs) = fresh_seen();
    run_the_restart(&world, resuming(&world, history_with_a_change(), seen.clone(), runs));
    assert!(world.sends().iter().any(|text| text.to_lowercase().contains("carrying on")), "{:#?}", world.sends());
    assert_eq!(*seen.lock().unwrap(), Some(None));
    assert_eq!(world.closing().map(|(state, _)| state), Some("done".to_string()));
}

#[test]
fn a_stop_the_entry_keeps_for_another_run_does_not_finish_this_one() {
    let world = World::new("working");
    world.left_by_a_loop_that_went_down(Some(joan_stop(Some("run_older"))));
    let (seen, runs) = fresh_seen();
    run_the_restart(&world, resuming(&world, history_with_a_change(), seen.clone(), runs));
    assert!(world.sends().iter().any(|text| text.to_lowercase().contains("carrying on")), "the run is carried on: {:#?}", world.sends());
    assert_eq!(*seen.lock().unwrap(), Some(None), "its token was not cancelled");
    assert_eq!(world.closing().map(|(state, _)| state), Some("done".to_string()));
}

#[test]
fn a_stop_pressed_while_the_loop_was_down_is_found_before_the_run_is_carried_on_and_no_worker_starts() {
    let world = World::new("working");
    world.left_by_a_loop_that_went_down(None);
    world.stop_for(RUN, Some("task_1"), Some("joan"));
    let (seen, runs) = fresh_seen();
    let driven = run_the_restart(&world, resuming(&world, history_with_a_change(), seen.clone(), runs));
    assert_eq!(*seen.lock().unwrap(), Some(Some("@joan in Nanika".to_string())), "the run was handed over already cancelled, before it could do any work");
    assert!(!world.sends().iter().any(|text| text.to_lowercase().contains("carrying on")), "{:#?}", world.sends());
    assert_eq!(world.closing(), Some(("cancelled".to_string(), "Stopped by @joan. Its finished work is on branch nk/run_sim1.".to_string())), "{:?}", driven.log);
    assert_eq!(world.calls_of("run", Some("stop-seen")).len(), 1, "said once");
}

#[test]
fn a_nika_with_no_run_control_at_the_start_carries_the_run_on_as_today() {
    let world = World::new("working");
    world.set("control-exit4", "");
    world.left_by_a_loop_that_went_down(None);
    let (seen, runs) = fresh_seen();
    run_the_restart(&world, resuming(&world, history_with_a_change(), seen.clone(), runs));
    assert_eq!(*seen.lock().unwrap(), Some(None));
    assert_eq!(world.calls_of("run", Some("control")).len(), 1, "asked once and never again");
    assert_eq!(world.closing().map(|(state, _)| state), Some("done".to_string()));
}

#[test]
fn a_question_that_fails_before_the_run_is_carried_on_is_asked_three_times_a_second_apart_and_then_the_run_goes_on_with_one_note() {
    let world = World::new("working");
    // A hold that cannot be read starts nothing (see `hold_tests.rs`), so for the loop to get as far
    // as the question before carrying on, the first answer is a good one (it has no hold in it: an older
    // crew, no gate of its own, kept for the whole control period) and the questions after it fail.
    world.set("control-refused-after-first", "");
    world.left_by_a_loop_that_went_down(None);
    let (seen, runs) = fresh_seen();
    let began = Instant::now();
    let config = world.config(Duration::from_secs(5));
    let driven = drive(&world, &config, Some(resuming(&world, history_with_a_change(), seen.clone(), runs)), |_| {}, |_, _| {}, |w| closed_and_idle(&w.calls())).0;
    assert!(began.elapsed() >= Duration::from_secs(2), "a second apart: {:?}", began.elapsed());
    assert!(world.calls_of("run", Some("control")).len() >= 3, "{:#?}", world.calls());
    assert_eq!(driven.log.iter().filter(|l| l.contains("before carrying it on")).count(), 1, "{:?}", driven.log);
    assert_eq!(*seen.lock().unwrap(), Some(None), "carried on");
    assert_eq!(world.closing().map(|(state, _)| state), Some("done".to_string()));
}

#[test]
fn a_run_whose_log_cannot_be_read_is_closed_with_who_stopped_it_and_not_with_what_it_kept() {
    let world = World::new("working");
    world.left_by_a_loop_that_went_down(Some(joan_stop(Some(RUN))));
    let dir = world.dir.path().to_path_buf();
    let resume: Arc<ResumeFn> = Arc::new(move |run: &str, _r: Arc<dyn Reporter>, _g: Arc<dyn HumanGate>, learn: Arc<HistoryFn>, _cancel: &CancelToken| {
        learn(&history_with_a_change());
        Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Cancelled, duration_ms: 1, cost_usd: None, attempts: 1, log_path: dir.join("no-such-log.jsonl") })
    });
    run_the_restart(&world, resume);
    assert_eq!(world.closing(), Some(("cancelled".to_string(), "Stopped by @joan. What it kept could not be read; see the run's log.".to_string())));
}

#[test]
fn a_log_that_already_ends_and_was_never_sent_is_sent_to_nika_by_the_start() {
    let world = World::new("working");
    world.set("held", "1"); // Nanika has the first event only
    world.left_by_a_loop_that_went_down(None);
    let mut config = world.config(Duration::from_millis(20));
    config.upload = true;
    config.deliver = DeliverSetting::Never;
    let dir = world.dir.path().to_path_buf();
    let resume: Arc<ResumeFn> = Arc::new(move |run: &str, _r: Arc<dyn Reporter>, _g: Arc<dyn HumanGate>, learn: Arc<HistoryFn>, _cancel: &CancelToken| {
        let mut history = history_with_a_change();
        history.push(event(3, EventKind::RunFinished { outcome: RunOutcome::Accepted }));
        learn(&history);
        let log_path = write_log(&dir, &history);
        Ok(RunSummary { run: RunId::from(run), outcome: RunOutcome::Accepted, duration_ms: 1, cost_usd: None, attempts: 1, log_path })
    });
    drive(&world, &config, Some(resume), |_| {}, |_, _| {}, |w| closed_and_idle(&w.calls()));
    let appended = std::fs::read_to_string(world.dir.path().join("appended.log")).unwrap_or_default();
    assert!(appended.contains("\"seq\":2") && appended.contains("\"type\":\"run_finished\""), "the events Nanika lacked, to the end: {appended}");
    assert!(!appended.contains("\"seq\":1,"), "and not the one it held: {appended}");
}

// ------------------------------------------------------------ Ctrl-C and a stop, in both orders

#[test]
fn ctrl_c_and_then_a_stop_while_the_loop_is_down_finishes_the_run_as_stopped_at_the_next_start() {
    let world = World::new("created");
    let config = world.config(Duration::from_millis(20));
    let resume: Arc<ResumeFn> = Arc::new(|_, _, _, _, _| Err(nk_core::Fault::internal("not used in the first life")));
    drive(
        &world,
        &config,
        Some(resume),
        |_| {},
        |_, hold| {
            std::thread::sleep(Duration::from_millis(100));
            hold.parent.cancel();
        },
        |w| w.calls().iter().any(|c| c.first().is_some_and(|v| v == "state") && c.iter().any(|a| a == "stopped")),
    );
    assert!(world.closing().is_none(), "the first life left the run to be carried on");
    let entry = world.state().get("task_1").unwrap().expect("the entry is kept");
    assert!(entry.run.is_some() && entry.stop.is_none());

    // While the loop is down, a person presses Stop. The next start asks before it carries on.
    world.stop_for(RUN, Some("task_1"), Some("joan"));
    let (seen, runs) = fresh_seen();
    run_the_restart(&world, resuming(&world, history_with_a_change(), seen.clone(), runs));
    assert_eq!(*seen.lock().unwrap(), Some(Some("@joan in Nanika".to_string())));
    assert_eq!(world.closing().map(|(state, line)| (state, line.starts_with("Stopped by @joan."))), Some(("cancelled".to_string(), true)));
}

#[test]
fn a_stop_and_then_ctrl_c_leaves_the_stop_in_the_state_and_the_next_start_finishes_the_run_as_stopped() {
    let world = World::new("created");
    let config = world.config(Duration::from_millis(20));
    let resume: Arc<ResumeFn> = Arc::new(|_, _, _, _, _| Err(nk_core::Fault::internal("not used in the first life")));
    drive(
        &world,
        &config,
        Some(resume),
        |_| {},
        |w, hold| {
            w.stop_for(RUN, Some("task_1"), Some("joan"));
            wait_for("the stop was never written down", || w.state().get("task_1").unwrap().is_some_and(|entry| entry.stop.is_some()));
            hold.parent.cancel();
        },
        |w| w.calls().iter().any(|c| c.first().is_some_and(|v| v == "state") && c.iter().any(|a| a == "stopped")),
    );
    assert!(world.closing().is_none(), "Ctrl-C leaves the run for the next start, as ever");
    assert!(world.state().get("task_1").unwrap().is_some_and(|entry| entry.stop.is_some()), "the stop is kept");

    let (seen, runs) = fresh_seen();
    run_the_restart(&world, resuming(&world, history_with_a_change(), seen.clone(), runs.clone()));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(*seen.lock().unwrap(), Some(Some("@joan in Nanika".to_string())));
    assert_eq!(world.closing().map(|(state, line)| (state, line.starts_with("Stopped by @joan."))), Some(("cancelled".to_string(), true)));
}

// ----------------------------------------------------------------------- the other cases

#[test]
fn a_control_answer_for_a_run_this_loop_does_not_hold_is_noted_once_and_never_answered_with_stop_seen() {
    let world = World::new("created");
    world.set("control.json", r#"{"stops":[{"run_id":"run_elsewhere","task_id":"task_other","by":"mem_joan","by_username":"joan","at":5}]}"#);
    let config = world.config(Duration::from_millis(20));
    let (driven, hold) = short_run(&world, &config, 500);
    assert!(world.calls_of("run", Some("stop-seen")).is_empty(), "{:#?}", world.calls());
    assert_eq!(driven.log.iter().filter(|l| l.contains("run_elsewhere") && l.contains("does not hold")).count(), 1, "{:?}", driven.log);
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), None);
    assert_eq!(world.closing().map(|(state, _)| state), Some("done".to_string()));
}

#[test]
fn a_stop_that_names_the_task_but_another_run_is_not_obeyed_once_the_run_is_known() {
    let world = World::new("created");
    world.stop_for("run_other", Some("task_1"), Some("joan"));
    let config = world.config(Duration::from_millis(20));
    let (driven, hold) = short_run(&world, &config, 600);
    assert!(world.calls_of("run", Some("stop-seen")).is_empty(), "{:#?}", world.calls());
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), None, "this run was not cancelled");
    assert_eq!(driven.log.iter().filter(|l| l.contains("run_other") && l.contains("does not hold")).count(), 1, "noted once: {:?}", driven.log);
    assert_eq!(world.closing().map(|(state, _)| state), Some("done".to_string()));
}

#[test]
fn a_stop_that_comes_too_late_changes_nothing_and_stop_seen_is_not_said() {
    let world = World::new("created");
    // The question to Nanika takes a second to answer; the run is over before the answer comes.
    world.set("control-slow", "");
    world.stop_for(RUN, Some("task_1"), Some("joan"));
    let config = world.config(Duration::from_millis(20));
    let (driven, hold) = short_run(&world, &config, 150);
    assert!(world.calls_of("run", Some("stop-seen")).is_empty(), "{:#?}", world.calls());
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), None);
    let (state, result) = world.closing().expect("closed");
    assert_eq!(state, "done", "the usual closing: {result}");
    assert!(!result.starts_with("Stopped"), "{result}");
    assert!(driven.log.iter().any(|l| l.contains("came after its run had ended")), "{:?}", driven.log);
}

#[test]
fn a_stop_written_just_as_the_run_ends_by_itself_wins_no_delivery_is_offered_and_the_closing_says_so() {
    let world = World::new("created");
    let mut config = world.config(Duration::from_millis(20));
    config.deliver = DeliverSetting::Ask;
    // The run has chosen to end accepted and takes a second and a half to return; the stop is seen meanwhile.
    let (_, hold) = drive(
        &world,
        &config,
        None,
        |hold| (hold.finish_after, hold.linger) = (Some(Duration::from_millis(100)), Duration::from_millis(1_500)),
        |w, hold| {
            wait_for("the run never chose its end", || hold.seen.decided.load(Ordering::SeqCst));
            w.stop_for(RUN, Some("task_1"), Some("joan"));
        },
        |w| closed_and_idle(&w.calls()),
    );
    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), None, "the run ended by itself");
    let (state, result) = world.closing().expect("closed");
    assert_eq!(state, "done", "the state its end has: {result}");
    assert!(result.starts_with("Run accepted."), "the usual closing line first: {result}");
    assert!(result.ends_with("@joan asked to stop it as it ended, so nothing is delivered; its work is on branch nk/run_sim1."), "{result}");
    assert!(!world.calls().iter().any(|c| c.first().is_some_and(|v| v == "ask") && !c.iter().any(|a| a == "--wait") && c.get(1).is_some_and(|title| !crate::server::names::is_plan_title(title))), "no delivery question: {:#?}", world.calls());
    assert!(!world.calls().iter().any(|c| c.first().is_some_and(|v| v == "task") && c.iter().any(|a| a == "blocked")), "the task is not parked for a delivery answer");
    assert_eq!(world.calls_of("run", Some("stop-seen")).len(), 1, "Nanika was told once");
}

#[test]
fn a_stop_with_only_a_run_id_stops_the_right_run_the_state_has_no_name_and_the_closing_line_cannot_be_posted_so_it_is_tried_once() {
    let world = World::new("created");
    world.set("refuse-closing", "");
    let mut config = world.config(Duration::from_millis(20));
    config.upload = true;
    let (driven, hold) = stopped_run(&world, &config, |_| {}, |w, _| w.stop_for(RUN, None, None));

    assert_eq!(*hold.seen.cancelled_by.lock().unwrap(), Some(Some("someone in Nanika".to_string())));
    let at_seen = std::fs::read_to_string(world.dir.path().join("state-at-seen.json")).unwrap();
    assert!(at_seen.contains("\"by\": null") && at_seen.contains("\"by_username\": null"), "the state's stop has no name: {at_seen}");
    let line = "Stopped from Nanika. Its finished work is on branch nk/run_sim1.";
    assert_eq!(world.closing(), Some(("cancelled".to_string(), line.to_string())));
    assert_eq!(world.sends().iter().filter(|text| text.starts_with("Stopped from Nanika.")).count(), 1, "tried once: {:#?}", world.sends());
    assert_eq!(driven.log.iter().filter(|l| l.contains("could not post the closing line")).count(), 1, "noted once: {:?}", driven.log);
    // The end of such a run is one batch, and the server is never asked what it holds.
    assert!(world.calls_of("run", Some("show")).is_empty(), "{:#?}", world.calls_of("run", Some("show")));
    let appended = std::fs::read_to_string(world.dir.path().join("appended.log")).unwrap_or_default();
    assert!(appended.contains("\"type\":\"run_finished\""), "{appended}");
}
