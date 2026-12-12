//! The loop obeys the hold on managed work and says so. The loop plays against a
//! fake `nika` (a script that records every call whole and answers from files in its folder) and a
//! simulated run of several steps that rests at a step boundary when its token is asked to, as the
//! engine does. Each test sets the hold by writing `control.json` while the loop runs.

use crate::state::{Carry, Entry, Pause, PauseQuestion, SavedPlan, StateFile};
use crate::{DeliverSetting, HistoryFn, ResumeFn, ServeConfig, serve};
use nk_core::{CancelToken, Event, EventKind, HumanGate, MissionRunner, MissionSpec, Outcome, PhaseKind, Reporter, RunId, RunOutcome, RunSummary};
use nk_plan::Plan;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod answers;
mod names;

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
    if [ "$3" = "Carrying on." ] && [ -f "$dir/carry-line-fails" ]; then
      c=$(cat "$dir/cl" 2>/dev/null || echo 0); c=$((c+1)); echo $c > "$dir/cl"
      if [ "$c" -le 6 ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
    fi
    n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  state) echo '{}' ;;
  ask)
    wait=no
    for a in "$@"; do [ "$a" = "--wait" ] && wait=yes; done
    # The plan's question is put without waiting. It stays open while `plan-open` is there (the test then
    # writes `approval.json` for it); otherwise a person answers it at once.
    planq=no; case "$2" in "Run this plan?"|"Run the plan for "*) planq=yes ;; esac
    if [ "$planq" = yes ] && [ -f "$dir/plan-open" ]; then
      n=$(cat "$dir/qn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/qn"
      echo "apr_q$n" >&2
      echo "{\"id\":\"apr_q$n\",\"status\":\"pending\",\"answer\":null,\"answered_by\":null}"; exit 0
    fi
    [ "$planq" = yes ] && wait=yes
    if [ "$wait" = yes ] && [ -f "$dir/ask-fail-once-then-hold" ] && [ ! -f "$dir/ask-failed" ]; then
      touch "$dir/ask-failed"; cp "$dir/control-on.json" "$dir/control.json"; sleep 0.2; echo 'crew: cannot reach the server' >&2; exit 1
    fi
    if [ "$wait" = yes ]; then
      echo apr_w1 >&2
      printf '{"id":"apr_w1","status":"answered","answer":"run","answered_by":"mem_joan"}\n'
    else
      # A nika that refuses the run a question names (not found, not this agent's).
      if [ -f "$dir/refuse-run" ]; then
        for a in "$@"; do [ "$a" = "--run" ] && { echo 'crew: not found: no such run' >&2; exit 1; }; done
      fi
      n=$(cat "$dir/qn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/qn"
      echo "apr_q$n" >&2
      echo "{\"id\":\"apr_q$n\",\"status\":\"pending\",\"answer\":null,\"answered_by\":null}"
    fi ;;
  help) cat "$dir/help.txt" 2>/dev/null ;;
  approvals)
    if [ "$2" = withdraw ] && [ -f "$dir/withdraw-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1
    elif [ "$2" = withdraw ]; then touch "$dir/withdrawn"; echo "x" >> "$dir/withdraw-calls"; if [ -f "$dir/withdraw-refused" ]; then echo 'crew: forbidden' >&2; exit 5; fi; echo '{}'
    elif [ "$2" = "--id" ] && [ -f "$dir/all-cancelled" ]; then echo "{\"id\":\"$3\",\"status\":\"cancelled\",\"answer\":null,\"answered_by\":null}"
    elif [ "$2" = "--id" ]; then cat "$dir/approval.json" 2>/dev/null || echo '[]'
    elif [ -f "$dir/approvals-fail" ]; then echo 'crew: cannot reach the server' >&2; exit 1
    else cat "$dir/approvals.json" 2>/dev/null || echo '[]'; fi ;;
  hold)
    cp "$dir/serve-state.json" "$dir/state-at-hold-seen.json" 2>/dev/null
    if [ -f "$dir/seen-slow" ]; then sleep 3; fi
    prev=""
    for a in "$@"; do
      if [ "$prev" = "--active" ] && [ "$a" = "1" ] && [ -f "$dir/conflict-when-active" ]; then cp "$dir/control-on.json" "$dir/control.json"; echo 'crew: conflict: the hold is at change 2' >&2; exit 6; fi
      prev="$a"
    done
    if [ -f "$dir/seen-conflict" ]; then echo 'crew: conflict: the hold is at change 9' >&2; exit 6; fi
    echo '{}' ;;
  run)
    case "$2" in
      control)
        if [ -f "$dir/control-refused" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        cat "$dir/control.json" 2>/dev/null || echo '{}' ;;
      pause) if [ -f "$dir/pause-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi; echo '{}' ;;
      resume)
        if [ -f "$dir/resume-fail-once" ] && [ ! -f "$dir/resume-failed" ]; then touch "$dir/resume-failed"; echo 'crew: cannot reach the server' >&2; exit 1; fi
        if [ -f "$dir/resume-refused" ]; then echo 'crew: forbidden' >&2; exit 5; fi
        if [ -f "$dir/resume-conflict" ]; then echo 'crew: conflict: the run is not paused' >&2; exit 6; fi
        echo '{}' ;;
      stop-seen) touch "$dir/stop-seen-called" ;;
      show) if [ -f "$dir/show.json" ]; then cat "$dir/show.json"; else echo '{"event_count":5,"state":"running"}'; fi ;;
      append) cat >> "$dir/appended" ;;
      *) echo '{}' ;;
    esac ;;
  screen) cat > /dev/null ;;
  *) echo '{}' ;;
esac
"#;

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;
const RUN: &str = "run_sim1";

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
        world.set("task-state", task_state);
        let task = serde_json::json!({
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Add the parser",
            "request": format!("Add the parser repo:{}", world.repo.display()),
            "state": "__STATE__", "created_at": 1, "updated_at": 1, "result": null
        });
        world.set("task.json", &task.to_string());
        world.hold(false, 1, &[]);
        let on = serde_json::json!({ "seq": 2, "on": true, "by": "mem_joan", "by_username": "joan", "at": 1_700_000_000_000u64, "carry_on": [] });
        world.set("control-on.json", &serde_json::json!({ "stops": [], "hold": on }).to_string());
        world
    }

    /// Writes a file of the fake nika's folder in one step (a temporary file moved into place), so that the
    /// fake never reads half of it: an empty answer would be taken for an older nika.
    fn set(&self, file: &str, contents: &str) {
        let temporary = self.dir.path().join(format!(".{file}.tmp"));
        std::fs::write(&temporary, contents).unwrap();
        std::fs::rename(&temporary, self.dir.path().join(file)).unwrap();
    }

    fn flag(&self, file: &str, on: bool) {
        let path = self.dir.path().join(file);
        if on {
            std::fs::write(path, "").unwrap();
        } else {
            let _ = std::fs::remove_file(path);
        }
    }

    /// What `nika run control --json` answers: the hold, and no stops.
    fn hold(&self, on: bool, seq: u64, carry_on: &[&str]) {
        let hold = serde_json::json!({ "seq": seq, "on": on, "by": "mem_joan", "by_username": "joan", "at": 1_700_000_000_000u64, "carry_on": carry_on });
        self.set("control.json", &serde_json::json!({ "stops": [], "hold": hold }).to_string());
    }

    fn config(&self) -> ServeConfig {
        let mut config = ServeConfig::new(self.dir.path().join("crew"), "nk", self.dir.path().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 3;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        config.control_poll = Duration::from_millis(30);
        config.deliver = DeliverSetting::Never;
        config.machine = Some("Test Mac".into());
        config
    }

    fn state(&self) -> StateFile {
        StateFile::open(&self.dir.path().join("serve-state.json")).unwrap()
    }

    fn entry(&self) -> Option<Entry> {
        self.state().get("task_1").unwrap()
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

    fn sends(&self) -> Vec<String> {
        self.calls_of("send", None).iter().filter_map(|c| c.get(2).cloned()).collect()
    }

    fn marked(&self, state: &str) -> bool {
        self.calls_of("task", None).iter().any(|c| c.get(2).map(String::as_str) == Some("--state") && c.get(3).map(String::as_str) == Some(state))
    }

    fn closing(&self) -> Option<(String, String)> {
        self.calls_of("task", None)
            .iter()
            .find(|c| c.get(2).map(String::as_str) == Some("--state") && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled")))
            .map(|c| (c[3].clone(), c.get(5).cloned().unwrap_or_default()))
    }

    /// The state file as a loop that went down with the task's run going leaves it.
    fn left_working(&self, extra: impl FnOnce(&mut Entry)) {
        self.set("task-state", "working");
        let mut entry = Entry {
            run: Some(RUN.into()),
            carry: Some(Carry { goal: "Add the parser".into(), phase: Some("build".into()), ..Carry::default() }),
            ..Entry::default()
        };
        extra(&mut entry);
        self.set("serve-state.json", &serde_json::json!({ "tasks": { "task_1": entry } }).to_string());
    }

    fn pause_of(&self, seq: u64, changes: u64, question: Option<&str>) -> Pause {
        Pause {
            run: RUN.into(),
            paused: true,
            seq,
            by: Some("joan".into()),
            changes,
            reported: true,
            said: true,
            question: question.map(|approval| PauseQuestion { approval: approval.into() }),
            carry_on: false,
            resuming: false,
            over: false,
            cancelled: 0,
            nobody: false,
            asked: None,
        }
    }
}

fn plan() -> Plan {
    let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    Plan { spec, text: "PHASE: build | OBJECTIVE: x".into(), tries: 1, usage: nk_core::Usage::default(), concerns: vec![] }
}

fn event(seq: u64, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 * seq, run: RunId::from(RUN), phase: None, attempt: None, kind }
}

fn write_log(dir: &std::path::Path, events: &[Event]) -> PathBuf {
    let path = dir.join("events.jsonl");
    let lines: Vec<String> = events.iter().map(|e| serde_json::to_string(e).unwrap()).collect();
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    path
}

/// What the simulated run and the simulated resume saw.
#[derive(Default)]
struct Seen {
    started: AtomicBool,
    runs: AtomicU32,
    /// For each resume: whether its token was cancelled, and by whom.
    resumes: Mutex<Vec<(bool, Option<String>)>>,
    /// The resume refuses, as the real one does when it cannot carry a run on.
    resume_error: AtomicBool,
    /// The run rests (no end in its log) when it finds itself cancelled: a stop that came after it decided to rest.
    rest_on_cancel: AtomicBool,
}

/// A run of `steps` steps of `step` each. At a step boundary a run whose token is asked to rest ends
/// as the engine ends one that rests: `Cancelled`, with no `RunFinished` in its log.
struct Sim {
    dir: PathBuf,
    steps: u32,
    step: Duration,
    seen: Arc<Seen>,
    reporter: Arc<dyn Reporter>,
}

impl MissionRunner for Sim {
    fn run(&self, spec: &MissionSpec, cancel: &CancelToken) -> Outcome<RunSummary> {
        let mut events = vec![
            event(1, EventKind::RunStarted { title: spec.title.clone(), repo: None, phases: vec!["build".into()], spec: spec.clone(), effort_recorded: false }),
            event(2, EventKind::WorkspaceReady { path: "/wt/run_sim1".into(), branch: "nk/run_sim1".into(), base_commit: "abc1234".into() }),
            event(3, EventKind::PhaseStarted { kind: PhaseKind::Work }),
            event(4, EventKind::ChangeRecorded { commit: "def5678".into(), files_changed: 1, insertions: 2, deletions: 0 }),
        ];
        for e in &events {
            self.reporter.on_event(e);
        }
        self.seen.runs.fetch_add(1, Ordering::SeqCst);
        self.seen.started.store(true, Ordering::SeqCst);
        let mut rested = false;
        for step in 0..self.steps {
            if step > 0 && ((cancel.is_rest_asked() && !cancel.is_cancelled()) || (cancel.is_cancelled() && self.seen.rest_on_cancel.load(Ordering::SeqCst))) {
                rested = true;
                break;
            }
            std::thread::sleep(self.step);
        }
        let outcome = if rested { RunOutcome::Cancelled } else { RunOutcome::Accepted };
        if !rested {
            events.push(event(5, EventKind::RunFinished { outcome: outcome.clone() }));
        }
        let log_path = write_log(&self.dir, &events);
        Ok(RunSummary { run: RunId::from(RUN), outcome, duration_ms: 1_000, cost_usd: Some(0.1), attempts: 1, log_path })
    }
}

/// The loop's way of carrying a run on: records whether its token was cancelled, and by whom (the
/// loop cancels it through the history function, as the real resume does when it has read the log).
fn resume_fn(dir: PathBuf, seen: Arc<Seen>) -> Arc<ResumeFn> {
    Arc::new(move |run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, history: Arc<HistoryFn>, cancel: &CancelToken| {
        if seen.resume_error.load(Ordering::SeqCst) {
            return Err(nk_core::Fault::invalid("another process is still writing its log, so it is still running"));
        }
        let started = event(1, EventKind::RunStarted { title: "t".into(), repo: None, phases: vec![], spec: MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] }, effort_recorded: false });
        history(std::slice::from_ref(&started));
        seen.resumes.lock().unwrap().push((cancel.is_cancelled(), cancel.cancelled_by().map(str::to_string)));
        let outcome = if cancel.is_cancelled() { RunOutcome::Cancelled } else { RunOutcome::Accepted };
        let events = vec![started, event(2, EventKind::RunFinished { outcome: outcome.clone() })];
        Ok(RunSummary { run: RunId::from(run), outcome, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path: write_log(&dir, &events) })
    })
}

struct StopLoop<'a>(&'a CancelToken);

impl Drop for StopLoop<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < Duration::from_secs(20), "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// For `how_long`, `ok` must stay true.
fn stays(what: &str, how_long: Duration, ok: impl Fn() -> bool) {
    let started = Instant::now();
    while started.elapsed() < how_long {
        assert!(ok(), "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs the loop (with a resume function) while `body` plays the part of Nanika; stops it after.
fn with_loop(world: &World, steps: u32, step: Duration, body: impl FnOnce(&Seen, &Mutex<Vec<String>>)) {
    with_loop_config(world, steps, step, |_| {}, body);
}

fn with_loop_config(world: &World, steps: u32, step: Duration, tweak: impl FnOnce(&mut ServeConfig), body: impl FnOnce(&Seen, &Mutex<Vec<String>>)) {
    let seen = Arc::new(Seen::default());
    let mut config = world.config();
    tweak(&mut config);
    config.resume = Some(resume_fn(world.dir.path().to_path_buf(), Arc::clone(&seen)));
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let dir = world.dir.path().to_path_buf();
    std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            let sim_seen = Arc::clone(&seen);
            serve(
                &config,
                &|_, _| Ok(plan()),
                &|reporter, _gate| Ok(Arc::new(Sim { dir: dir.clone(), steps, step, seen: Arc::clone(&sim_seen), reporter }) as Arc<dyn MissionRunner>),
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        // A failed expectation says what Nanika was asked and what the loop logged, which is what a reader needs.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&seen, &log)));
        if let Err(failure) = outcome {
            eprintln!("calls to nika: {:#?}\nthe loop's log: {:#?}", world.calls(), log.lock().unwrap());
            std::panic::resume_unwind(failure);
        }
        cancel.cancel();
        handle.join().unwrap().unwrap();
    });
}

fn logged(log: &Mutex<Vec<String>>, needle: &str) -> usize {
    log.lock().unwrap().iter().filter(|line| line.contains(needle)).count()
}

/// Whether a call of `nika ask` is the release question: the title the engine made, or that title with the work's name in front.
fn is_release(call: &[String]) -> bool {
    call.get(1).is_some_and(|title| crate::server::names::is_titled(title, "Carry on or drop it?"))
}

fn arg_at(call: &[String], flag: &str) -> Option<String> {
    call.iter().position(|a| a == flag).and_then(|i| call.get(i + 1)).cloned()
}

// ------------------------------------------------------------------------------ read and keep

#[test]
fn the_hold_is_written_into_the_state_file_before_the_runner_says_it_has_it_and_its_name_is_made_once() {
    let world = World::new("done");
    world.hold(true, 3, &["run_z"]);
    with_loop(&world, 1, Duration::from_millis(10), |_, _| {
        wait_for("nika hold seen 3", || !world.calls_of("hold", Some("seen")).is_empty());
    });
    let meta = world.state().meta().unwrap();
    let record = meta.hold.expect("the hold was written down");
    assert_eq!((record.seq, record.on, record.by.as_deref(), record.at, record.carry_on.clone()), (3, true, Some("joan"), Some(1_700_000_000_000), vec!["run_z".to_string()]));
    assert!(record.read_at > 0, "and when it was read");
    let runner = meta.runner.expect("the runner's name was made");
    assert!(runner.starts_with("nk-") && runner.len() > 8, "{runner}");

    let seen = world.calls_of("hold", Some("seen"));
    let first = &seen[0];
    assert_eq!(first[..3], ["hold", "seen", "3"], "{first:?}");
    assert_eq!(arg_at(first, "--runner").as_deref(), Some(runner.as_str()));
    assert_eq!((arg_at(first, "--machine").as_deref(), arg_at(first, "--active").as_deref()), (Some("Test Mac"), Some("0")), "this Mac's name and nothing in progress");
    assert!(seen.iter().all(|call| arg_at(call, "--runner").as_deref() == Some(runner.as_str())), "one name for as long as the file lives");
    let at_seen: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(world.dir.path().join("state-at-hold-seen.json")).unwrap()).unwrap();
    assert_eq!(at_seen["hold"]["seq"], 3, "the state file held the number when Nanika was told");
}

#[test]
fn a_hold_seen_that_conflicts_makes_the_loop_read_the_hold_again_and_say_it_again() {
    let world = World::new("done");
    world.hold(true, 3, &[]);
    world.flag("seen-conflict", true);
    with_loop(&world, 1, Duration::from_millis(10), |_, _| {
        wait_for("nika hold seen called twice", || world.calls_of("hold", Some("seen")).len() >= 2);
        let controls = world.calls_of("run", Some("control")).len();
        wait_for("and the hold read again", || world.calls_of("run", Some("control")).len() > controls);
        world.flag("seen-conflict", false);
        let before = world.calls_of("hold", Some("seen")).len();
        wait_for("then one more that goes through and then no more", || world.calls_of("hold", Some("seen")).len() > before);
        let after = world.calls_of("hold", Some("seen")).len();
        std::thread::sleep(Duration::from_millis(200));
        assert!(world.calls_of("hold", Some("seen")).len() <= after + 1, "once Nanika has taken it, it is not said again");
    });
}

#[test]
fn the_count_of_steps_in_progress_is_said_while_a_run_goes_on_and_again_when_it_ends() {
    let world = World::new("created");
    with_loop(&world, 4, Duration::from_millis(100), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        wait_for("a count of 1", || world.calls_of("hold", Some("seen")).iter().any(|c| arg_at(c, "--active").as_deref() == Some("1")));
        wait_for("task closed", || world.closing().is_some());
        wait_for("a count of 0 after it", || world.calls_of("hold", Some("seen")).last().is_some_and(|c| arg_at(c, "--active").as_deref() == Some("0")));
    });
}

// ----------------------------------------------------------------------------------- the gate

#[test]
fn a_new_task_is_not_sorted_marked_or_planned_while_held_and_goes_on_after_the_release() {
    let world = World::new("created");
    world.hold(true, 3, &[]);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the hold read", || !world.calls_of("run", Some("control")).is_empty());
        stays("nothing of the task starts under the hold", Duration::from_millis(400), || world.calls_of("members", None).is_empty() && !world.marked("working") && world.entry().is_none());
        world.hold(false, 4, &[]);
        wait_for("the task is closed after the release", || world.closing().is_some());
    });
    assert!(world.marked("working"));
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("done"));
}

#[test]
fn a_plan_approved_while_held_runs_after_the_release_without_asking_again() {
    let world = World::new("working");
    world.hold(true, 3, &[]);
    let plan = plan();
    world.left_working(|entry| {
        entry.run = None;
        entry.carry = Some(Carry {
            goal: "Add the parser".into(),
            plan: Some(SavedPlan { spec: plan.spec.clone(), text: plan.text.clone(), concerns: vec![], free_text: false, said: true }),
            approved: true,
            ..Carry::default()
        });
    });
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the hold read", || !world.calls_of("run", Some("control")).is_empty());
        stays("the approved plan does not run under the hold", Duration::from_millis(400), || seen.runs.load(Ordering::SeqCst) == 0);
        assert!(world.entry().unwrap().held, "the task says it waits for the hold");
        world.hold(false, 4, &[]);
        wait_for("it runs and the task closes", || world.closing().is_some());
    });
    assert_eq!(world.calls_of("ask", None).len(), 0, "nobody was asked about the plan again");
    assert!(world.sends().iter().all(|text| !text.contains("Run this plan")), "{:?}", world.sends());
}

// ------------------------------------------------------------------------------- the plan question

#[test]
fn under_a_hold_no_plan_is_made_and_none_is_asked_and_both_go_after_the_release() {
    let world = World::new("created");
    world.flag("plan-open", true);
    world.hold(true, 3, &[]);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the hold read", || !world.calls_of("run", Some("control")).is_empty());
        // Making a plan, saying it and asking about it are steps behind the gate: none is started.
        stays("no plan is made, said or asked about under the hold", Duration::from_millis(400), || {
            world.calls_of("ask", None).is_empty() && world.sends().is_empty() && world.entry().is_none() && !world.marked("working")
        });
        world.hold(false, 4, &[]);
        wait_for("planned, said and asked after the release", || world.entry().and_then(|e| e.carry).and_then(|c| c.asked).is_some_and(|q| !q.approval.is_empty()));
    });
    assert_eq!(world.calls_of("ask", None).len(), 1);
    assert_eq!(world.sends().iter().filter(|text| text.starts_with("The plan for ")).count(), 1);
}

#[test]
fn an_answer_that_stands_is_taken_whatever_the_hold_says_and_what_it_allows_waits_for_the_release() {
    let world = World::new("created");
    world.flag("plan-open", true);
    // Nanika has the question the fake is about to put, and it is pending until the person answers.
    world.set("approval.json", r#"{"id":"apr_q1","status":"pending","answer":null,"answered_by":null}"#);
    world.hold(false, 2, &[]);
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the question is put", || world.entry().and_then(|e| e.carry).and_then(|c| c.asked).is_some_and(|q| !q.approval.is_empty()));
        // The hold is turned on, and then the person answers `run`.
        world.hold(true, 3, &[]);
        wait_for("the hold read", || world.calls_of("hold", Some("seen")).iter().any(|c| c.get(2).map(String::as_str) == Some("3")));
        world.set("approval.json", r#"{"id":"apr_q1","status":"answered","answer":"run","answered_by":"mem_joan","answered_at":1700000000500}"#);
        // The answer is taken (written down, with when)...
        wait_for("the answer is kept", || world.entry().and_then(|e| e.carry).is_some_and(|c| c.approved && c.approved_at == 1_700_000_000_500));
        // ...and the run waits for the release, with the plan not asked about again.
        stays("the approved plan does not run under the hold", Duration::from_millis(400), || seen.runs.load(Ordering::SeqCst) == 0 && !world.marked("done"));
        world.hold(false, 4, &[]);
        wait_for("it runs and the task closes after the release", || world.closing().is_some());
    });
    assert_eq!(world.calls_of("ask", None).len(), 1, "the plan was asked about once");
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("done"));
}

#[test]
fn an_answer_with_no_hold_in_it_is_an_older_nika_not_a_failed_read_and_the_loop_goes_on() {
    let world = World::new("created");
    world.set("control.json", "{}");
    with_loop(&world, 1, Duration::from_millis(10), |_, log| {
        wait_for("the task is closed", || world.closing().is_some());
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(logged(log, "has no hold in it"), 1, "said once: {:?}", log.lock().unwrap());
    });
    assert!(world.calls_of("hold", Some("seen")).is_empty(), "no hold, nothing to say about it");
    assert!(world.state().meta().unwrap().hold.is_none());
}

#[test]
fn a_read_that_fails_starts_nothing_says_so_on_the_agent_and_goes_on_once_one_works() {
    let world = World::new("created");
    world.flag("control-refused", true);
    with_loop(&world, 1, Duration::from_millis(10), |_, log| {
        wait_for("the agent is blocked", || world.calls_of("state", Some("blocked")).len() == 1);
        stays("nothing starts while the hold cannot be read", Duration::from_millis(500), || !world.marked("working") && world.calls_of("members", None).is_empty());
        let blocked = &world.calls_of("state", Some("blocked"))[0];
        let note = arg_at(blocked, "--note").unwrap();
        assert!(note.starts_with("cannot read the hold from Nanika since ") && note.ends_with(" UTC: starting nothing"), "{note}");
        assert!(logged(log, "could not read the hold") <= 1, "at most once a minute: {:?}", log.lock().unwrap());
        world.flag("control-refused", false);
        wait_for("the task is closed after a read works", || world.closing().is_some());
        wait_for("the agent is idle again", || !world.calls_of("state", Some("idle")).is_empty());
    });
}

// ------------------------------------------------------------------------------- a run under a hold

#[test]
fn a_hold_that_arrives_during_a_run_lets_the_step_finish_then_the_run_is_paused_reported_and_said() {
    let world = World::new("created");
    with_loop(&world, 6, Duration::from_millis(150), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.hold(true, 2, &[]);
        wait_for("nika run pause", || !world.calls_of("run", Some("pause")).is_empty());
        wait_for("the thread is told", || world.sends().iter().any(|text| text.starts_with("Paused: managed work is held by @joan.")));
        // The loop writes that it said it after Nanika took the line: the entry is looked at when it has.
        wait_for("the entry says it was said", || world.entry().is_some_and(|entry| entry.pause.is_some_and(|pause| pause.said)));
    });
    let pause = &world.calls_of("run", Some("pause"))[0];
    assert_eq!(pause[..], ["run", "pause", RUN, "--seq", "2", "--change", "1"]);
    assert!(world.sends().contains(&"Paused: managed work is held by @joan. Nothing of this run is running.".to_string()));
    assert!(world.closing().is_none(), "a paused run is not a finished task");
    let own = world.entry().unwrap().pause.expect("the entry keeps it as paused");
    assert_eq!((own.run.as_str(), own.paused, own.seq, own.changes, own.reported, own.said), (RUN, true, 2, 1, true, true));
    assert_eq!(world.sends().iter().filter(|text| text.starts_with("Paused:")).count(), 1, "one line");
}

#[test]
fn a_hold_that_is_released_while_its_step_still_runs_wakes_the_run_and_it_finishes() {
    let world = World::new("created");
    with_loop(&world, 3, Duration::from_millis(500), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.hold(true, 2, &[]);
        let controls = world.calls_of("run", Some("control")).len();
        wait_for("the watcher saw the hold", || world.calls_of("run", Some("control")).len() >= controls + 2);
        world.hold(false, 3, &[]);
        wait_for("the task is closed", || world.closing().is_some());
    });
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("done"), "it was woken before its boundary, so it did not rest");
    assert!(world.calls_of("run", Some("pause")).is_empty());
}

#[test]
fn a_restart_under_a_hold_does_not_carry_the_run_on_and_reports_it_as_paused() {
    let world = World::new("working");
    world.hold(true, 5, &[]);
    world.left_working(|_| {});
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("nika run pause", || !world.calls_of("run", Some("pause")).is_empty());
        wait_for("the thread is told", || world.sends().iter().any(|text| text.starts_with("Paused:")));
        stays("nothing of the run starts", Duration::from_millis(300), || seen.resumes.lock().unwrap().is_empty());
    });
    assert_eq!(world.calls_of("run", Some("pause"))[0][3..], ["--seq", "5", "--change", "1"]);
    assert!(world.entry().unwrap().pause.unwrap().paused);
    assert!(world.calls_of("run", Some("resume")).is_empty());
}

// ----------------------------------------------------------------------------------- the release

// ----------------------------------------------------------------- a question names its run

/// A paused run whose hold is released: the release question is asked. Its call, and the loop's log.
fn release_question(world: &World, wanted: usize) -> (Vec<Vec<String>>, Vec<String>) {
    world.hold(false, 3, &[]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(world, 2, 1, None)));
    let seen_log = Mutex::new(Vec::new());
    with_loop(world, 2, Duration::from_millis(20), |_, log| {
        wait_for("the release question", || world.calls_of("ask", None).iter().filter(|c| is_release(c)).count() >= wanted);
        // The id is written once the question was taken.
        wait_for("its id is kept", || world.entry().and_then(|e| e.pause).and_then(|p| p.question).is_some_and(|q| !q.approval.is_empty()));
        *seen_log.lock().unwrap() = log.lock().unwrap().clone();
    });
    let asks = world.calls_of("ask", None).into_iter().filter(|c| is_release(c)).collect();
    (asks, seen_log.into_inner().unwrap())
}

const HELP_WITH_RUN: &str = "Agents: state, tasks, task, ask (--options and/or --text, --run), run create\n";
const HELP_WITHOUT_RUN: &str = "Agents: state, tasks, task, ask (--options and/or --text), run create\n";

#[test]
fn the_release_question_names_its_run_when_the_nika_takes_the_flag_and_nothing_else_in_it_changes() {
    let with = World::new("working");
    with.set("help.txt", HELP_WITH_RUN);
    let (asked_with, _) = release_question(&with, 1);
    let without = World::new("working");
    without.set("help.txt", HELP_WITHOUT_RUN);
    let (asked_without, _) = release_question(&without, 1);
    assert_eq!(arg_at(&asked_with[0], "--run").as_deref(), Some(RUN));
    assert!(!asked_without[0].contains(&"--run".to_string()), "{:?}", asked_without[0]);
    let mut args = asked_with[0].clone();
    args.truncate(args.len() - 2);
    assert_eq!(args, asked_without[0], "nothing else in the question changes");
}

#[test]
fn the_release_question_says_what_carry_on_and_drop_it_do_when_the_nika_takes_choices_and_not_otherwise() {
    let with = World::new("working");
    with.set("help.txt", "Agents: state, tasks, task, ask (--options and/or --text, --run, --choices, --summary, --about), run create\n");
    let (asked, _) = release_question(&with, 1);
    assert_eq!(arg_at(&asked[0], "--options").as_deref(), Some("carry on,drop it"), "the options' words do not change");
    let carried = crate::fakenika::carried(&asked[0]);
    assert_eq!(carried.about.as_deref(), Some("hold"));
    assert_eq!(
        carried.choices.map(|choices| choices.into_iter().map(|c| (c.label, c.does, c.risky)).collect::<Vec<_>>()),
        Some(vec![
            ("Carry on".to_string(), "The run goes on from where it was paused.".to_string(), false),
            ("Drop it".to_string(), "The run ends as cancelled. Its finished work stays on its branch.".to_string(), false),
        ])
    );
    assert_eq!(carried.summary, None);
    let without = World::new("working");
    without.set("help.txt", HELP_WITH_RUN);
    let (asked, _) = release_question(&without, 1);
    assert!(!asked[0].iter().any(|arg| arg == "--choices" || arg == "--summary" || arg == "--about"), "{:?}", asked[0]);
}

#[test]
fn a_nika_whose_help_cannot_be_read_gets_no_run_in_the_release_question() {
    let world = World::new("working");
    let (asked, _) = release_question(&world, 1);
    assert!(!asked[0].contains(&"--run".to_string()));
    assert_eq!(world.calls_of("help", None).len(), 1, "the program is asked once, when the first question about a run is put");
}

#[test]
fn a_run_that_nika_refuses_for_the_release_question_is_asked_again_without_it_once_and_the_log_says_so() {
    let world = World::new("working");
    world.set("help.txt", HELP_WITH_RUN);
    world.flag("refuse-run", true);
    let (asked, log) = release_question(&world, 2);
    assert_eq!(asked.len(), 2, "{asked:#?}");
    assert!(asked[0].contains(&"--run".to_string()) && !asked[1].contains(&"--run".to_string()));
    let mut first = asked[0].clone();
    first.truncate(first.len() - 2);
    assert_eq!(first, asked[1]);
    assert!(log.iter().any(|line| line.contains("refused") && line.contains(RUN) && line.contains("without")), "{log:#?}");
}

#[test]
fn after_the_release_a_paused_run_asks_carry_on_or_drop_it_and_carry_on_resumes_it_after_telling_nika() {
    let world = World::new("created");
    with_loop(&world, 6, Duration::from_millis(150), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.hold(true, 2, &[]);
        wait_for("nika run pause", || !world.calls_of("run", Some("pause")).is_empty());
        stays("no question while the hold is on", Duration::from_millis(300), || world.calls_of("ask", None).iter().all(|c| !is_release(c)));
        world.hold(false, 3, &[]);
        wait_for("the question", || world.calls_of("ask", None).iter().any(|c| is_release(c)));
        let asked = world.calls_of("ask", None).into_iter().find(|c| is_release(c)).unwrap();
        assert!(!asked.contains(&"--wait".to_string()), "not waited for: {asked:?}");
        assert_eq!((arg_at(&asked, "--options").as_deref(), arg_at(&asked, "--thread").as_deref(), arg_at(&asked, "--channel").as_deref()), (Some("carry on,drop it"), Some("msg_root"), Some("chan_1")));
        wait_for("the question's id is in the entry", || world.entry().and_then(|e| e.pause).and_then(|p| p.question).is_some_and(|q| q.approval == "apr_q1"));
        stays("the run is not resumed before it is answered", Duration::from_millis(200), || seen.resumes.lock().unwrap().is_empty());
        world.set("approval.json", r#"{"id":"apr_q1","status":"answered","answer":"carry on","answered_by":"mem_joan"}"#);
        wait_for("the task is closed", || world.closing().is_some());
        assert_eq!(seen.resumes.lock().unwrap().len(), 1);
    });
    let resume = &world.calls_of("run", Some("resume"))[0];
    assert_eq!(resume[..], ["run", "resume", RUN, "--seq", "3", "--change", "2"], "Nanika is told the run runs again, with a higher count");
    assert_eq!(world.sends().iter().filter(|text| text.as_str() == "Carrying on.").count(), 1);
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("done"));
    let calls = world.calls();
    let told = calls.iter().position(|c| c.get(1).map(String::as_str) == Some("resume")).unwrap();
    assert!(calls[..told].iter().all(|c| c.first().map(String::as_str) != Some("send") || c.get(2).map(String::as_str) != Some("Carrying on.")), "the server is told first");
}

#[test]
fn drop_it_ends_the_run_as_cancelled_by_the_person_who_said_so() {
    let world = World::new("working");
    world.hold(false, 3, &[]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, Some("apr_q9"))));
    world.set("approval.json", r#"{"id":"apr_q9","status":"answered","answer":"drop it","answered_by":"mem_joan"}"#);
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the task is closed", || world.closing().is_some());
        assert_eq!(seen.resumes.lock().unwrap().clone(), [(true, Some("@joan in Nanika".to_string()))], "the run was ended with a cancelled token, by name");
    });
    let (state, result) = world.closing().unwrap();
    assert_eq!(state, "cancelled");
    assert!(result.starts_with("Dropped by @joan."), "a drop says so, not that it was stopped: {result}");
    assert!(world.calls_of("run", Some("resume")).is_empty(), "a dropped run does not run again");
    assert!(!world.dir.path().join("stop-seen-called").exists(), "nobody asked for a stop, so none is reported as seen");
}

#[test]
fn a_run_someone_let_carry_on_while_held_is_resumed_with_no_question_and_the_old_question_is_taken_back() {
    let world = World::new("working");
    world.hold(true, 2, &[RUN]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, Some("apr_q9"))));
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the task is closed", || world.closing().is_some());
        assert_eq!(seen.resumes.lock().unwrap().clone(), [(false, None)]);
    });
    assert!(world.calls_of("ask", None).is_empty(), "no question");
    assert!(world.dir.path().join("withdrawn").exists(), "the question that was open is taken back");
    assert_eq!(world.calls_of("run", Some("resume"))[0][3..], ["--seq", "2", "--change", "2"]);
}

#[test]
fn a_stop_for_a_paused_run_is_seen_before_the_gate_and_ends_it_without_a_worker() {
    let world = World::new("working");
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, None)));
    let hold = serde_json::json!({ "seq": 2, "on": true, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
    let stop = serde_json::json!({ "run_id": RUN, "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 7 });
    world.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the task is closed", || world.closing().is_some());
        assert_eq!(seen.resumes.lock().unwrap().clone(), [(true, Some("@joan in Nanika".to_string()))]);
    });
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("cancelled"));
    assert!(world.calls_of("run", Some("resume")).is_empty(), "Nanika is not told it runs again: it never does");
    assert!(world.dir.path().join("stop-seen-called").exists());
}

#[test]
fn a_hold_whose_number_moves_while_the_question_is_open_changes_nothing_and_an_answer_given_meanwhile_acts_after_the_release() {
    let world = World::new("working");
    world.hold(false, 3, &[]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, Some("apr_q9"))));
    world.set("approval.json", r#"{"id":"apr_q9","status":"pending","answer":null,"answered_by":null}"#);
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        let controls = world.calls_of("run", Some("control")).len();
        wait_for("the question is looked at", || world.calls_of("approvals", Some("--id")).len() >= 2 && world.calls_of("run", Some("control")).len() > controls);
        world.hold(true, 4, &[]);
        world.set("approval.json", r#"{"id":"apr_q9","status":"answered","answer":"carry on","answered_by":"mem_joan"}"#);
        stays("answered under the new hold: it waits", Duration::from_millis(400), || seen.resumes.lock().unwrap().is_empty());
        world.hold(false, 5, &[]);
        wait_for("the task is closed after the second release", || world.closing().is_some());
    });
    assert!(world.calls_of("ask", None).is_empty(), "the question that was open stayed the one, nothing was asked again");
    assert_eq!(world.calls_of("run", Some("resume"))[0][3..], ["--seq", "5", "--change", "2"]);
}

#[test]
fn a_delivery_question_does_not_run_out_while_held_and_does_not_the_moment_the_hold_goes() {
    let world = World::new("working");
    // The hold went on two hours ago, and the question was asked half an hour before that: with a limit of an
    // hour it would have run out long ago, if the time under the hold counted.
    let (now, hour) = (nk_core::now_ms(), 3_600_000u64);
    let held = |on: bool, seq: u64| {
        let hold = serde_json::json!({ "seq": seq, "on": on, "by": "mem_joan", "by_username": "joan", "at": now - 2 * hour, "carry_on": [] });
        world.set("control.json", &serde_json::json!({ "stops": [], "hold": hold }).to_string());
    };
    held(true, 2);
    world.left_working(|entry| {
        entry.run = Some(RUN.into());
        entry.delivery = Some(crate::state::PendingDelivery {
            approval: "apr_d9".into(),
            run: RUN.into(),
            log: world.dir.path().join("none.jsonl"),
            branch: "nk/run_sim1".into(),
            summary: "Run accepted.".into(),
            offer: "How?".into(),
            offered: vec![],
            asked_at_ms: now - 2 * hour - hour / 2,
            auto: false,
        });
    });
    world.set("approval.json", r#"{"id":"apr_d9","status":"pending","answer":null,"answered_by":null}"#);
    let mut config = world.config();
    config.deliver_wait = Duration::from_secs(3600);
    config.resume = Some(resume_fn(world.dir.path().to_path_buf(), Arc::default()));
    let cancel = CancelToken::new();
    std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            serve(&config, &|_, _| Ok(plan()), &|_, _| Err(nk_core::Fault::internal("no run")), &|_| {}, &cancel)
        });
        wait_for("the hold read", || !world.calls_of("run", Some("control")).is_empty());
        stays("an ancient question is not withdrawn or closed under the hold", Duration::from_millis(400), || world.closing().is_none() && !world.dir.path().join("withdrawn").exists());
        held(false, 3);
        wait_for("the release is seen", || world.state().meta().unwrap().hold.is_some_and(|h| !h.on));
        stays("and it has not run out the moment the hold goes", Duration::from_millis(400), || {
            let ok = world.closing().is_none() && !world.dir.path().join("withdrawn").exists();
            if !ok {
                eprintln!("closing {:?}; withdrawn {}; delivery {:?}; hold {:?}; calls {:#?}", world.closing(), world.dir.path().join("withdrawn").exists(), world.entry().and_then(|e| e.delivery).map(|d| d.asked_at_ms), world.state().meta().unwrap().hold, world.calls());
            }
            ok
        });
        cancel.cancel();
        handle.join().unwrap().unwrap();
    });
    let asked = world.entry().unwrap().delivery.unwrap().asked_at_ms;
    assert!(now - asked < hour / 2 + 60_000, "only the half hour before the hold counts now: it waited {} ms", now - asked);
}

// ------------------------------------------------------------------- round 2, items 2, 3, 6 and 14

#[test]
fn a_watcher_read_that_fails_rests_the_run_which_then_waits_and_goes_on_by_itself_when_a_read_works_with_no_question() {
    let world = World::new("created");
    with_loop(&world, 8, Duration::from_millis(150), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.flag("control-refused", true);
        wait_for("the run rested and waits", || world.entry().is_some_and(|e| e.held && e.run.is_some()));
        let entry = world.entry().unwrap();
        assert!(entry.pause.is_none_or(|p| !p.paused), "it is waiting, not paused by a hold");
        assert!(world.calls_of("run", Some("pause")).is_empty(), "Nanika is not told it is paused");
        assert!(seen.resumes.lock().unwrap().is_empty());
        world.flag("control-refused", false);
        wait_for("it goes on by itself", || world.closing().is_some());
        assert_eq!(seen.resumes.lock().unwrap().len(), 1);
    });
    assert!(world.calls_of("ask", None).iter().all(|c| !is_release(c)), "no question");
    assert!(world.sends().iter().all(|text| !text.starts_with("I was restarted")), "{:?}", world.sends());
}

#[test]
fn a_hold_seen_that_conflicts_at_the_gate_is_resolved_on_a_fresh_read_before_permission_is_given() {
    let world = World::new("created");
    world.flag("conflict-when-active", true);
    with_loop(&world, 1, Duration::from_millis(10), |_, _| {
        wait_for("nika hold seen was refused", || !world.calls_of("hold", Some("seen")).iter().all(|c| arg_at(c, "--active").as_deref() == Some("0")));
        stays("the task is not started on a number that moved on", Duration::from_millis(400), || !world.marked("working"));
    });
}

#[test]
fn a_slow_hold_seen_never_delays_the_watcher_asking_the_run_to_rest() {
    let world = World::new("created");
    with_loop(&world, 6, Duration::from_millis(300), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.flag("seen-slow", true);
        world.hold(true, 2, &[]);
        // The report to Nanika takes three seconds; the run still rests at its next boundary (300 ms).
        wait_for("the run rested", || world.entry().and_then(|e| e.pause).is_some_and(|p| p.paused) || world.entry().is_some_and(|e| e.held));
        assert!(seen.resumes.lock().unwrap().is_empty());
        assert!(world.closing().is_none(), "it rested well before its sixth step");
        world.flag("seen-slow", false);
    });
}

#[test]
fn the_plan_question_that_fails_and_is_tried_again_asks_the_gate_again_before_the_retry() {
    let world = World::new("created");
    world.flag("ask-fail-once-then-hold", true);
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the first try of the plan question", || !world.calls_of("ask", None).is_empty());
        stays("no second try while the hold is on", Duration::from_millis(500), || world.calls_of("ask", None).len() == 1 && seen.runs.load(Ordering::SeqCst) == 0);
        world.hold(false, 3, &[]);
        wait_for("the task is closed after the release", || world.closing().is_some());
    });
}

// --------------------------------------------------------------------------------- round 2, item 4

#[test]
fn the_patch_a_loop_writes_by_itself_is_a_delivery_step_it_waits_under_the_hold_as_owed_and_is_done_after_the_release() {
    let world = World::new("created");
    with_loop_config(&world, 1, Duration::from_millis(700), |config| config.deliver = DeliverSetting::Patch, |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.hold(true, 2, &[]);
        stays("the run ends accepted, and no patch is written and nothing closes while the hold is on", Duration::from_millis(1500), || world.closing().is_none());
        let owed = world.entry().and_then(|e| e.delivery);
        assert!(owed.is_some(), "what could not be done is kept as owed");
        world.hold(false, 3, &[]);
        wait_for("done after the release", || world.closing().is_some());
    });
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("done"));
}

// --------------------------------------------------------------------------------- round 2, item 7

fn answered_carry_on(world: &World) {
    world.hold(false, 3, &[]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(world, 2, 1, Some("apr_q9"))));
    world.set("approval.json", r#"{"id":"apr_q9","status":"answered","answer":"carry on","answered_by":"mem_joan"}"#);
}

#[test]
fn the_count_of_a_resume_report_is_written_before_the_call_and_a_failed_call_is_tried_again_with_the_same_number() {
    let world = World::new("working");
    answered_carry_on(&world);
    world.flag("resume-fail-once", true);
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the first resume report, which fails", || !world.calls_of("run", Some("resume")).is_empty());
        assert_eq!(world.entry().unwrap().pause.unwrap().changes, 2, "the number was reserved in the state file before the call");
        assert!(seen.resumes.lock().unwrap().is_empty(), "the run is not started before the report was taken");
        wait_for("the task is closed", || world.closing().is_some());
    });
    let counts: Vec<String> = world.calls_of("run", Some("resume")).iter().filter_map(|c| arg_at(c, "--change")).collect();
    assert_eq!(counts, ["2", "2"], "the same number again, never another report's");
}

#[test]
fn a_run_is_started_after_a_resume_that_nika_refused_never_and_after_one_it_says_has_nothing_to_resume() {
    let world = World::new("working");
    answered_carry_on(&world);
    world.flag("resume-refused", true);
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the report", || !world.calls_of("run", Some("resume")).is_empty());
        stays("a refusal is not a taken report: the run waits", Duration::from_millis(400), || seen.resumes.lock().unwrap().is_empty());
        world.flag("resume-refused", false);
        world.flag("resume-conflict", true);
        // Round 3, item E: Nanika answers a resume with a conflict only when the run is not running there any more.
        wait_for("so it is given up, not started", || world.closing().is_some());
        assert!(seen.resumes.lock().unwrap().is_empty());
    });
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("error"));
    assert!(world.sends().iter().any(|t| t == "Nanika says this run is over, so nothing more of it is started."), "{:?}", world.sends());
}

#[test]
fn the_lines_written_because_of_the_hold_carry_an_identity_made_from_the_run_and_the_count() {
    let world = World::new("created");
    with_loop(&world, 6, Duration::from_millis(150), |seen, _| {
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        world.hold(true, 2, &[]);
        wait_for("paused and said", || world.sends().iter().any(|t| t.starts_with("Paused:")));
        world.hold(false, 3, &[]);
        wait_for("the question", || world.calls_of("ask", None).iter().any(|c| is_release(c)));
        world.set("approval.json", r#"{"id":"apr_q1","status":"answered","answer":"carry on","answered_by":"mem_joan"}"#);
        wait_for("done", || world.closing().is_some());
    });
    let id_of = |text: &str| world.calls_of("send", None).iter().find(|c| c.get(2).is_some_and(|t| t.starts_with(text))).and_then(|c| arg_at(c, "--client-id"));
    assert_eq!(id_of("Paused:").as_deref(), Some("hold-pause-run_sim1-1"));
    assert_eq!(id_of("Carrying on.").as_deref(), Some("hold-resume-run_sim1-2"));
}

#[test]
fn a_carrying_on_line_that_did_not_go_through_is_owed_and_the_run_is_not_started_without_it() {
    let world = World::new("working");
    answered_carry_on(&world);
    world.flag("carry-line-fails", true);
    let tries = || std::fs::read_to_string(world.dir.path().join("cl")).ok().and_then(|n| n.trim().parse::<u32>().ok()).unwrap_or(0);
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("the line fails", || tries() >= 2);
        stays("not started without its line", Duration::from_millis(200), || tries() > 6 || seen.resumes.lock().unwrap().is_empty());
        wait_for("the task is closed", || world.closing().is_some());
    });
    assert!(tries() >= 7, "tried again until it went through: {}", tries());
    assert_eq!(world.calls_of("run", Some("resume")).len(), 1, "and Nanika was told once");
}

// -------------------------------------------------------------------------------- round 2, item 15

#[test]
fn the_count_of_steps_is_of_steps_so_waiting_for_a_person_is_none_and_asking_the_release_question_is_one() {
    let world = World::new("created");
    world.flag("plan-open", true);
    // Nanika has the question the fake is about to put, and it is pending.
    world.set("approval.json", r#"{"id":"apr_q1","status":"pending","answer":null,"answered_by":null}"#);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the plan question is put and waits for a person", || world.entry().and_then(|e| e.carry).and_then(|c| c.asked).is_some_and(|q| !q.approval.is_empty()));
        // Asking was one step; looking for the answer each turn is none. The count says 0 and stays there.
        wait_for("the count says 0, not a task in the middle of its steps", || world.calls_of("hold", Some("seen")).last().is_some_and(|c| arg_at(c, "--active").as_deref() == Some("0")));
        stays("looking for the answer is not a step", Duration::from_millis(300), || world.calls_of("hold", Some("seen")).last().is_some_and(|c| arg_at(c, "--active").as_deref() == Some("0")));
        world.set("approval.json", r#"{"id":"apr_q1","status":"answered","answer":"run","answered_by":"mem_joan"}"#);
        wait_for("done", || world.closing().is_some());
    });
}

#[test]
fn the_release_question_is_asked_inside_a_counted_step() {
    let world = World::new("working");
    world.hold(false, 3, &[]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, None)));
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the question", || world.calls_of("ask", None).iter().any(|c| is_release(c)));
        // The call to Nanika is recorded when the fake starts, then the loop writes the id; the count is said around it.
        wait_for("a count of 1 was said for it", || world.calls_of("hold", Some("seen")).iter().any(|c| arg_at(c, "--active").as_deref() == Some("1")));
    });
}

// ------------------------------------------------------------------------- round 2, items 8 and 9

#[test]
fn a_release_question_this_run_already_has_in_its_thread_is_taken_up_not_asked_again() {
    let world = World::new("working");
    world.hold(false, 3, &[]);
    // The entry has the placeholder (written before asking) and no id: an ask that made the question then failed.
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, Some(""))));
    world.set("approvals.json", r#"[{"id":"apr_old","status":"pending","title":"Carry on or drop it?","thread_root":"msg_root"}]"#);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the question is taken up", || world.entry().and_then(|e| e.pause).and_then(|p| p.question).is_some_and(|q| q.approval == "apr_old"));
        std::thread::sleep(Duration::from_millis(200));
    });
    assert!(world.calls_of("ask", None).is_empty(), "a second question was not made");
}

#[test]
fn a_question_cancelled_because_nobody_can_answer_is_asked_once_more_then_said_once_and_not_asked_every_turn() {
    let world = World::new("working");
    world.hold(false, 3, &[]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, None)));
    world.flag("all-cancelled", true);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the thread is told", || world.sends().iter().any(|t| t.starts_with("This run stays paused: nobody who may answer can be asked.")));
        std::thread::sleep(Duration::from_millis(500));
    });
    let asks = world.calls_of("ask", None).iter().filter(|c| is_release(c)).count();
    assert_eq!(asks, 2, "once, and once more");
    let said = world.sends().iter().filter(|t| t.starts_with("This run stays paused")).count();
    assert_eq!(said, 1, "said once");
    assert_eq!(world.calls_of("send", None).iter().find(|c| c.get(2).is_some_and(|t| t.starts_with("This run stays paused"))).and_then(|c| arg_at(c, "--client-id")).as_deref(), Some("hold-nobody-run_sim1-1"));
}

// ------------------------------------------------------------------------- round 3, items B and C

#[test]
fn a_run_the_loop_cannot_carry_on_is_ended_in_nika_as_failed_and_the_thread_does_not_say_it_was_restarted() {
    let world = World::new("working");
    answered_carry_on(&world);
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        seen.resume_error.store(true, Ordering::SeqCst);
        wait_for("the task is closed", || world.closing().is_some());
    });
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("error"));
    let appended = std::fs::read_to_string(world.dir.path().join("appended")).expect("the run was ended in Nanika");
    assert!(appended.contains("run_finished") && appended.contains("\"failed\"") && appended.contains("another process is still writing its log"), "{appended}");
    assert!(appended.contains("\"seq\":6"), "right after the five events Nanika holds: {appended}");
    let said = world.sends().join("\n");
    assert!(said.contains("cannot carry on with run run_sim1"), "{said}");
    assert!(!said.contains("I was restarted"), "the loop was not restarted: {said}");
}

#[test]
fn a_question_that_was_answered_is_not_taken_back() {
    let world = World::new("working");
    answered_carry_on(&world);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the task is closed", || world.closing().is_some());
    });
    assert!(!world.dir.path().join("withdrawn").exists(), "an answered question is nobody's to withdraw");
}

#[test]
fn a_refusal_by_nika_is_an_answer_and_is_never_tried_again() {
    let world = World::new("working");
    world.hold(true, 2, &[RUN]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, Some("apr_q9"))));
    world.flag("withdraw-refused", true);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the task is closed", || world.closing().is_some());
    });
    let tries = std::fs::read_to_string(world.dir.path().join("withdraw-calls")).unwrap_or_default().lines().count();
    assert_eq!(tries, 1, "taking the question back was refused once: that is the answer");
}

// ------------------------------------------------------------------------- round 3, items I and J

#[test]
fn a_task_a_stop_closed_before_recovery_is_not_closed_again_by_recovery() {
    let world = World::new("working");
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, None)));
    let hold = serde_json::json!({ "seq": 2, "on": true, "by": "mem_joan", "by_username": "joan", "at": 5, "carry_on": [] });
    let stop = serde_json::json!({ "run_id": RUN, "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 7 });
    world.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the task is closed", || world.closing().is_some());
        std::thread::sleep(Duration::from_millis(300));
    });
    let closes = world.calls_of("task", None).iter().filter(|c| c.get(2).map(String::as_str) == Some("--state") && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled"))).count();
    assert_eq!(closes, 1, "closed once by the stop, not again as interrupted: {:?}", world.calls_of("task", None));
}

#[test]
fn a_listing_of_questions_that_failed_never_leads_to_a_second_release_question() {
    let world = World::new("working");
    world.hold(false, 3, &[]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, Some(""))));
    world.flag("approvals-fail", true);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the listing was tried", || world.calls_of("approvals", None).len() >= 2);
        stays("no question is asked on a failed search", Duration::from_millis(300), || world.calls_of("ask", None).is_empty());
        world.flag("approvals-fail", false);
        wait_for("asked once the search worked and found none", || !world.calls_of("ask", None).is_empty());
    });
}

// -------------------------------------------------------------------------------- round 4, W1 to W3

#[test]
fn a_task_that_waits_because_the_hold_cannot_be_read_says_that_not_that_work_is_held() {
    let world = World::new("working");
    world.flag("control-refused", true);
    let plan = plan();
    world.left_working(|entry| {
        entry.run = None;
        entry.carry = Some(Carry {
            goal: "Add the parser".into(),
            plan: Some(SavedPlan { spec: plan.spec.clone(), text: plan.text.clone(), concerns: vec![], free_text: false, said: true }),
            approved: true,
            ..Carry::default()
        });
    });
    with_loop(&world, 2, Duration::from_millis(20), |_, log| {
        wait_for("it waits", || world.entry().is_some_and(|e| e.held));
        let lines = log.lock().unwrap().clone();
        assert!(lines.iter().any(|l| l.contains("task_1 waits: the hold cannot be read")), "{lines:?}");
        assert!(lines.iter().all(|l| !l.contains("managed work is held")), "the hold is not known to be on: {lines:?}");
    });
}

#[test]
fn a_withdrawal_that_could_not_be_made_because_nika_was_not_reached_is_kept_and_made_when_it_is_back() {
    let world = World::new("working");
    world.hold(true, 2, &[RUN]);
    world.left_working(|entry| entry.pause = Some(World::pause_of(&world, 2, 1, Some("apr_q9"))));
    world.flag("withdraw-down", true);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the task is closed (its entry is gone)", || world.closing().is_some());
        wait_for("the withdrawal was tried", || !world.calls_of("approvals", Some("withdraw")).is_empty());
        assert!(!world.dir.path().join("withdrawn").exists());
        world.flag("withdraw-down", false);
        wait_for("it is made once Nanika is back, with no entry left to carry it", || world.dir.path().join("withdrawn").exists());
    });
}

#[test]
fn a_stop_recorded_for_a_run_whose_log_ends_with_the_rest_is_finished_as_a_stop_for_a_paused_run_is() {
    let world = World::new("created");
    with_loop(&world, 6, Duration::from_millis(150), |seen, _| {
        seen.rest_on_cancel.store(true, Ordering::SeqCst);
        wait_for("the run", || seen.started.load(Ordering::SeqCst));
        let hold = serde_json::json!({ "seq": 1, "on": false, "carry_on": [] });
        let stop = serde_json::json!({ "run_id": RUN, "task_id": "task_1", "by": "mem_joan", "by_username": "joan", "at": 7 });
        world.set("control.json", &serde_json::json!({ "stops": [stop], "hold": hold }).to_string());
        wait_for("the task is closed", || world.closing().is_some());
        assert_eq!(seen.resumes.lock().unwrap().clone(), [(true, Some("@joan in Nanika".to_string()))], "the run was finished, with no worker, not only its task closed");
    });
    assert_eq!(world.closing().map(|c| c.0).as_deref(), Some("cancelled"));
}

// ------------------------------------------------------------------------------------ round 4, H

#[test]
fn a_pause_is_finished_before_anything_else_is_done_about_its_run() {
    let world = World::new("working");
    world.hold(false, 3, &[]);
    world.left_working(|entry| {
        let mut pause = World::pause_of(&world, 2, 1, None);
        pause.reported = false;
        pause.said = false;
        entry.pause = Some(pause);
    });
    world.flag("pause-down", true);
    with_loop(&world, 2, Duration::from_millis(20), |_, _| {
        wait_for("the pause report was tried", || !world.calls_of("run", Some("pause")).is_empty());
        stays("no question while the pause is not told", Duration::from_millis(400), || world.calls_of("ask", None).iter().all(|c| !is_release(c)));
        world.flag("pause-down", false);
        wait_for("the question once the pause was told and said", || world.calls_of("ask", None).iter().any(|c| is_release(c)));
    });
    assert!(world.sends().iter().any(|t| t.starts_with("Paused:")), "the line went through first");
}

#[test]
fn a_resume_that_was_reserved_and_then_met_a_hold_again_goes_back_to_paused_under_a_new_count() {
    let world = World::new("working");
    world.hold(true, 3, &[]);
    world.left_working(|entry| {
        let mut pause = World::pause_of(&world, 2, 2, None);
        pause.resuming = true; // the count 2 was reserved for a resume report that was never taken
        pause.reported = false;
        pause.said = false;
        entry.pause = Some(pause);
    });
    with_loop(&world, 2, Duration::from_millis(20), |seen, _| {
        wait_for("it is told paused again", || !world.calls_of("run", Some("pause")).is_empty());
        wait_for("and the thread", || world.sends().iter().any(|t| t.starts_with("Paused:")));
        assert!(seen.resumes.lock().unwrap().is_empty());
    });
    assert_eq!(world.calls_of("run", Some("pause"))[0][3..], ["--seq", "3", "--change", "3"], "under a new count and the current number");
    assert!(world.calls_of("run", Some("resume")).is_empty());
    let own = world.entry().unwrap().pause.unwrap();
    assert!(own.paused && !own.resuming);
}
