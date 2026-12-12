//! Round 8 (the seventh outside review). What the loop sends out is cleaned text, whoever made it:
//! its own notes, the picture of the agent's screen, the failure words of `nika` and `nika screen
//! put`, a task's title, the JSON of a button. And the first state a restarted loop sends for a run
//! it carries on already says where the agent works.
//!
//! Each test plays the loop against a fake `nika` that records every call whole.

use crate::state::{Carry, StateFile, WorkSeen};
use crate::{DeliverSetting, HistoryFn, PlanAsk, PlanFn, RunnerFn, ServeConfig, serve};
use nk_core::{CancelToken, Event, EventKind, Fault, HumanGate, MissionRunner, MissionSpec, Named, Outcome, Reporter, RunOutcome, RunSummary, Usage};
use nk_plan::Plan;
use nk_triage::{AppAction, By, Kind, Triage};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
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
    if [ -f "$dir/fail-tasks" ]; then echo "fatal: unable to access 'https://deploy:hunter2@proxy.example:8080/': refused" >&2; exit 1; fi
    st=$(cat "$dir/task-state" 2>/dev/null || echo created)
    case "$st" in
      done|error|cancelled) echo '[]' ;;
      *) printf '['; sed "s/__STATE__/$st/" "$dir/task.json"; printf ']' ;;
    esac ;;
  members) cat "$dir/members.json" ;;
  channels) echo '[]' ;;
  task) if [ "$3" = "--state" ]; then echo "$4" > "$dir/task-state"; fi; echo '{}' ;;
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  ask) echo apr_1 >&2; echo '{"id":"apr_1","status":"answered","answer":"run","answered_by":"mem_joan"}' ;;
  approvals) echo '[]' ;;
  screen)
    if [ -f "$dir/fail-screen" ]; then echo "crew: cannot reach https://deploy:hunter2@proxy.example:8080/" >&2; exit 1; fi
    n=$(cat "$dir/sn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/sn"
    cat > "$dir/screen-$n.txt" ;;
  *) echo '{}' ;;
esac
"#;

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;
const RUN: &str = "run_sim1";

/// A fake `nika` folder and the state file beside it.
struct World {
    dir: TempDir,
}

impl World {
    fn new(title: &str, request: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, crate::fakenika::script(SCRIPT)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let world = Self { dir };
        world.set("members.json", MEMBERS);
        let task = serde_json::json!({
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": title, "request": request,
            "state": "__STATE__", "created_at": 1, "updated_at": 1, "result": null
        });
        world.set("task.json", &task.to_string());
        world
    }

    fn set(&self, file: &str, contents: &str) {
        std::fs::write(self.dir.path().join(file), contents).unwrap();
    }

    fn task_state(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("task-state")).unwrap_or_default().trim().to_string()
    }

    fn state(&self) -> StateFile {
        StateFile::open(&self.dir.path().join("serve-state.json")).unwrap()
    }

    fn config(&self) -> ServeConfig {
        let mut config = ServeConfig::new(self.dir.path().join("crew"), "nk", self.dir.path().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 1;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        config
    }

    /// Every whole call, as its arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        let raw = crate::fakenika::raw_calls(self.dir.path());
        raw.rsplit_once('\x1e')
            .map_or("", |(whole, _)| whole)
            .split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                args
            })
            .collect()
    }

    /// What the agent's screen was given, every time.
    fn screens(&self) -> Vec<String> {
        let mut found = Vec::new();
        for n in 1..100 {
            match std::fs::read_to_string(self.dir.path().join(format!("screen-{n}.txt"))) {
                Ok(text) => found.push(text),
                Err(_) => break,
            }
        }
        found
    }
}

struct StopLoop<'a>(&'a CancelToken);

impl Drop for StopLoop<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Runs the loop until `done` says so (it sees the world and the loop's log so far), stops it, and
/// gives the loop's log back. The loop is stopped on every way out, a panic included.
fn drive(world: &World, config: &ServeConfig, plan: &PlanFn, runner: &RunnerFn, done: impl Fn(&World, &[String]) -> bool) -> Vec<String> {
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let started = Instant::now();
    std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| serve(config, plan, runner, &|line| log.lock().unwrap().push(line.to_string()), &cancel));
        while !done(world, &log.lock().unwrap().clone()) {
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

fn no_plan(_ask: &PlanAsk, _cancel: &CancelToken) -> Outcome<Plan> {
    Err(Fault::internal("no plan was made"))
}

fn no_runner(_reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>) -> Outcome<Arc<dyn MissionRunner>> {
    Err(Fault::internal("no runner"))
}

fn summary(world: &World) -> RunSummary {
    RunSummary { run: RUN.into(), outcome: RunOutcome::Accepted, duration_ms: 1_000, cost_usd: Some(0.1), attempts: 1, log_path: world.dir.path().join("none.jsonl") }
}

fn is_state(call: &[String], state: &str) -> bool {
    call.first().map(String::as_str) == Some("state") && call.get(1).map(String::as_str) == Some(state)
}

// ------------------------------------------------------------------- the loop's own notes

#[test]
fn a_nika_failure_with_a_credentialed_address_never_reaches_the_loops_own_notes() {
    let world = World::new("T", "do it");
    world.set("fail-tasks", "x");
    let log = drive(&world, &world.config(), &no_plan, &no_runner, |_, log| log.iter().any(|line| line.contains("nika tasks failed")));
    assert!(!log.iter().any(|line| line.contains("hunter2")), "{log:#?}");
    assert!(log.iter().any(|line| line.contains("nika tasks failed") && line.contains("https://deploy:[redacted]@proxy.example:8080/")), "{log:#?}");
}

#[test]
fn a_task_title_with_a_password_in_it_is_cleaned_in_the_notes_on_the_screen_and_in_what_is_sent() {
    let world = World::new("deploy https://deploy:hunter2@h/x", "do it");
    let mut config = world.config();
    config.screen = Some(Duration::from_millis(20));
    let log = drive(&world, &config, &no_plan, &no_runner, |world, _| world.task_state() == "error");
    assert!(log.iter().any(|line| line == "planning task_1: deploy https://deploy:[redacted]@h/x"), "{log:#?}");
    assert!(!log.iter().any(|line| line.contains("hunter2")), "{log:#?}");
    let screens = world.screens();
    assert!(!screens.is_empty(), "the screen was sent");
    assert!(screens.iter().all(|screen| !screen.contains("hunter2")), "{screens:#?}");
    assert!(screens.iter().any(|screen| screen.contains("https://deploy:[redacted]@h/x")), "{screens:#?}");
    let calls = world.calls();
    assert!(!calls.iter().flatten().any(|arg| arg.contains("hunter2")), "nothing sent to Nanika holds the password: {calls:#?}");
    let note = calls.iter().find(|call| is_state(call, "working")).unwrap();
    assert!(note.contains(&"planning: deploy https://deploy:[redacted]@h/x".to_string()), "{note:?}");
}

#[test]
fn a_failing_screen_put_with_a_credentialed_proxy_address_leaves_no_password_in_the_loops_log() {
    let world = World::new("T", "do it");
    world.set("fail-screen", "x");
    let mut config = world.config();
    config.screen = Some(Duration::from_millis(20));
    let log = drive(&world, &config, &no_plan, &no_runner, |world, log| world.task_state() == "error" && log.iter().any(|line| line.contains("could not update the agent's screen")));
    assert!(!log.iter().any(|line| line.contains("hunter2")), "{log:#?}");
    assert!(log.iter().any(|line| line.contains("could not update the agent's screen") && line.contains("https://deploy:[redacted]@proxy.example:8080/")), "{log:#?}");
}

#[test]
fn the_json_of_a_button_and_the_reply_beside_it_are_words_and_are_cleaned() {
    let world = World::new("T", "make the theme dark");
    let mut config = world.config();
    config.triage = Some(Arc::new(|_request, _cancel| Triage {
        kind: Kind::App,
        size: None,
        reply: Some("Press the button (see https://deploy:hunter2@h/help).".into()),
        action: Some(AppAction { label: "Dark theme".into(), command: "settings.set".into(), args: serde_json::json!({"url": "https://deploy:hunter2@h/x?token=abcd1234"}) }),
        by: By::Rules,
        note: None,
        elapsed: Duration::ZERO,
        usage: None,
    }));
    drive(&world, &config, &no_plan, &no_runner, |world, _| world.task_state() == "done");
    let calls = world.calls();
    let send = calls.iter().find(|call| call.first().map(String::as_str) == Some("send") && call.iter().any(|arg| arg == "--action")).unwrap_or_else(|| panic!("{calls:#?}"));
    let action = &send[send.iter().position(|arg| arg == "--action").unwrap() + 1];
    assert!(!action.contains("hunter2") && !action.contains("abcd1234"), "{action}");
    assert!(action.contains("[redacted]"), "{action}");
    assert!(serde_json::from_str::<serde_json::Value>(action).is_ok(), "the JSON is still JSON: {action}");
    assert!(!send[2].contains("hunter2"), "{send:?}");
    assert!(!calls.iter().flatten().any(|arg| arg.contains("hunter2")), "{calls:#?}");
}

// ----------------------------------------------------------- where the agent works, after a restart

fn leave_run_going(world: &World, work: Option<WorkSeen>) {
    world.set("task-state", "working");
    let carry = Carry { goal: "Add the parser".into(), phase: Some("two".into()), work, ..Carry::default() };
    world
        .state()
        .update("task_1", |entry| {
            entry.run = Some(RUN.to_string());
            entry.carry = Some(carry);
        })
        .unwrap();
}

fn carrying_config(world: &World) -> ServeConfig {
    let mut config = world.config();
    config.deliver = DeliverSetting::Never;
    let done = summary(world);
    config.resume = Some(Arc::new(move |_run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, _history: Arc<HistoryFn>, _cancel: &CancelToken| Ok(done.clone())));
    config
}

#[test]
fn the_first_working_state_after_a_restart_says_where_the_agent_works() {
    let world = World::new("Add the parser", "do it");
    leave_run_going(&world, Some(WorkSeen { folder: "/wt/run_sim1".into(), repo: "crew".into(), branch: "nk/run_sim1".into() }));
    // The loop is told to say where the agent works, so going idle afterwards clears it.
    let mut config = carrying_config(&world);
    config.places = true;
    // The loop is stopped once the idle state after the run has been sent: that is the state this
    // test reads. (The loop's own stop can come first when the task is done and the idle state has
    // not been sent yet; that is what made it fail one run in twelve.)
    drive(&world, &config, &no_plan, &no_runner, |world, _| {
        let calls = world.calls();
        calls.iter().position(|call| is_state(call, "working")).is_some_and(|at| calls[at..].iter().any(|call| is_state(call, "idle")))
    });
    let calls = world.calls();
    let at = calls.iter().position(|call| is_state(call, "working")).unwrap_or_else(|| panic!("no working state: {calls:#?}"));
    let first = &calls[at];
    assert!(first.windows(2).any(|pair| pair == ["--folder", "/wt/run_sim1"]), "{first:?}");
    assert!(first.windows(2).any(|pair| pair == ["--repo", "crew"]), "{first:?}");
    assert!(first.windows(2).any(|pair| pair == ["--branch", "nk/run_sim1"]), "{first:?}");
    assert!(first.windows(2).any(|pair| pair == ["--task", "task_1"]), "{first:?}");
    assert!(first.contains(&"carrying on with run_sim1".to_string()), "it is the first state of the carried-on run: {first:?}");
    // The first idle after that clears them: the agent is not left with a place it no longer has.
    let idle = calls[at..].iter().find(|call| is_state(call, "idle")).unwrap_or_else(|| panic!("no idle state after the run: {calls:#?}"));
    assert!(idle.windows(2).any(|pair| pair == ["--folder", ""]), "the folder is cleared: {idle:?}");
    assert!(idle.windows(2).any(|pair| pair == ["--repo", ""]) && idle.windows(2).any(|pair| pair == ["--branch", ""]), "{idle:?}");
}

/// Whether the agent's state calls end with a place: the last call that names a folder (or clears
/// it) names one. `false` for no state call at all.
fn shows_a_place(calls: &[Vec<String>]) -> bool {
    let named = calls.iter().rev().filter(|call| call.first().map(String::as_str) == Some("state")).find_map(|call| {
        let at = call.iter().position(|arg| arg == "--folder")?;
        Some(call.get(at + 1).is_some_and(|folder| !folder.is_empty()))
    });
    named.unwrap_or(false)
}

#[test]
fn a_loop_that_is_stopped_while_the_agent_shows_a_place_clears_it_in_its_stopped_state() {
    // The run goes on until the loop is stopped, as a long run does, so the
    // stop comes while the agent shows the run's folder: the stopped state must clear it, as the
    // idle state after a run does.
    let world = World::new("Add the parser", "do it");
    leave_run_going(&world, Some(WorkSeen { folder: "/wt/run_sim1".into(), repo: "crew".into(), branch: "nk/run_sim1".into() }));
    let mut config = world.config();
    config.deliver = DeliverSetting::Never;
    config.places = true;
    let cancelled = RunSummary { outcome: RunOutcome::Cancelled, ..summary(&world) };
    config.resume = Some(Arc::new(move |_run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, _history: Arc<HistoryFn>, cancel: &CancelToken| {
        let until = Instant::now() + Duration::from_secs(20);
        while !cancel.is_cancelled() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(cancelled.clone())
    }));

    drive(&world, &config, &no_plan, &no_runner, |world, _| world.calls().iter().any(|call| is_state(call, "working") && call.contains(&"--folder".to_string())));

    let calls = world.calls();
    let last = calls.iter().rev().find(|call| call.first().map(String::as_str) == Some("state")).unwrap_or_else(|| panic!("no state: {calls:#?}"));
    assert!(is_state(last, "idle") && last.contains(&"stopped".to_string()), "the last word is idle, stopped: {last:?}");
    assert!(last.windows(2).any(|pair| pair == ["--folder", ""]), "the stopped state clears the folder: {last:?}");
    assert!(last.windows(2).any(|pair| pair == ["--repo", ""]) && last.windows(2).any(|pair| pair == ["--branch", ""]), "{last:?}");
    assert!(!shows_a_place(&calls), "the agent is not left showing a folder it no longer works in: {calls:#?}");
}

#[test]
fn a_stopped_state_with_no_place_to_clear_stays_plain() {
    // No place was ever shown: the stopped state is the plain command it always was.
    let world = World::new("Add the parser", "do it");
    let mut config = world.config();
    config.places = true;
    drive(&world, &config, &no_plan, &no_runner, |world, _| world.calls().iter().any(|call| is_state(call, "idle")));
    let calls = world.calls();
    let stopped = calls.iter().rev().find(|call| is_state(call, "idle") && call.contains(&"stopped".to_string())).unwrap_or_else(|| panic!("{calls:#?}"));
    assert!(!stopped.contains(&"--folder".to_string()), "nothing to clear, so no flags: {stopped:?}");
}

#[test]
fn a_run_that_had_no_workspace_before_the_restart_sends_the_plain_first_state() {
    let world = World::new("Add the parser", "do it");
    leave_run_going(&world, None);
    drive(&world, &carrying_config(&world), &no_plan, &no_runner, |world, _| world.task_state() == "done");
    let calls = world.calls();
    let first = calls.iter().find(|call| is_state(call, "working")).unwrap_or_else(|| panic!("no working state: {calls:#?}"));
    assert!(!first.contains(&"--folder".to_string()), "nothing is said before a workspace exists: {first:?}");
}

struct PlacingRunner {
    reporter: Arc<dyn Reporter>,
    state_file: PathBuf,
    seen: Arc<Mutex<Option<WorkSeen>>>,
    summary: RunSummary,
}

impl MissionRunner for PlacingRunner {
    fn run(&self, spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
        let emit = |seq: u64, kind: EventKind| self.reporter.on_event(&Event { seq, at_ms: 1_000 * seq, run: "run_r".into(), phase: None, attempt: None, kind });
        emit(1, EventKind::RunStarted { title: spec.title.clone(), repo: Some("/home/example/dev/crew".into()), phases: vec![], spec: spec.clone(), effort_recorded: false });
        emit(2, EventKind::WorkspaceReady { path: "/wt/run_r".into(), branch: "nk/run_r".into(), base_commit: "abc".into() });
        emit(3, EventKind::PlaceRecorded { repository: Some(Named { id: None, name: "Nanika App".into() }), machine: None, base_ref: None, target: None, target_commit: None });
        let state = StateFile::open(&self.state_file)?;
        *self.seen.lock().unwrap() = state.get("task_1")?.and_then(|entry| entry.carry).and_then(|carry| carry.work);
        Ok(self.summary.clone())
    }
}

#[test]
fn while_a_run_goes_on_the_loop_keeps_where_the_agent_works_in_its_state_file_for_a_restart() {
    let world = World::new("Add the parser", "do it");
    let mut config = carrying_config(&world);
    config.deliver = DeliverSetting::Never;
    let seen = Arc::new(Mutex::new(None));
    let spec = MissionSpec { title: "Add the parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    let plan = move |_ask: &PlanAsk, _cancel: &CancelToken| Ok(Plan { spec: spec.clone(), text: "PHASE: one | OBJECTIVE: a".into(), tries: 1, usage: Usage::default(), concerns: vec![] });
    let runner = {
        let seen = Arc::clone(&seen);
        let state_file = world.dir.path().join("serve-state.json");
        let summary = summary(&world);
        move |reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>| -> Outcome<Arc<dyn MissionRunner>> {
            Ok(Arc::new(PlacingRunner { reporter, state_file: state_file.clone(), seen: Arc::clone(&seen), summary: summary.clone() }))
        }
    };
    drive(&world, &config, &plan, &runner, |world, _| world.task_state() == "done");
    assert_eq!(
        *seen.lock().unwrap(),
        Some(WorkSeen { folder: "/wt/run_r".into(), repo: "Nanika App".into(), branch: "nk/run_r".into() }),
        "the state file has the place the run's events gave, with Nanika's name for the repository"
    );
}

// ------------------------------------------------------------------- one loop for one world

use crate::{Holder, holder, is_another_loop, lock_path};

/// Runs one loop on `world` until the test says it is done. `during` runs while the loop serves
/// (once its lock exists) and says when to stop the loop; the loop's result is given back.
fn serving<T>(world: &World, config: &ServeConfig, during: impl FnOnce(&World) -> T) -> (T, Outcome<()>) {
    let cancel = CancelToken::new();
    std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| serve(config, &no_plan, &no_runner, &|_| {}, &cancel));
        let lock = lock_path(&world.dir.path().join("serve-state.json"));
        let started = Instant::now();
        while !lock.exists() || world.calls().is_empty() {
            assert!(started.elapsed() < crate::fakenika::LONG, "the loop never started serving");
            std::thread::sleep(Duration::from_millis(10));
        }
        let seen = during(world);
        cancel.cancel();
        (seen, handle.join().unwrap())
    })
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < crate::fakenika::LONG, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_second_loop_on_one_state_file_is_refused_with_the_holders_id_and_touches_nothing() {
    let world = World::new("Add the parser", "do it");
    let config = world.config();
    let state_file = world.dir.path().join("serve-state.json");

    let ((refused, before, after), first) = serving(&world, &config, |world| {
        // The refusal now takes a second (the second loop tries again), so the first loop's own
        // writes must have settled before the state is looked at.
        wait_for("the first loop's state file", || state_file.exists());
        // Settled: the file has not changed for half a second (a busy machine makes the first loop slow, so a fixed pause is
        // not enough).
        let mut last = std::fs::read(&state_file).ok();
        let mut since = Instant::now();
        while since.elapsed() < Duration::from_millis(500) {
            std::thread::sleep(Duration::from_millis(20));
            let now = std::fs::read(&state_file).ok();
            if now != last {
                last = now;
                since = Instant::now();
            }
        }
        let state_before = last;
        let calls_before = world.calls().len();
        // The second loop is this thread. It must be refused before it asks Nanika anything.
        let refused = serve(&config, &no_plan, &no_runner, &|_| {}, &CancelToken::new());
        let calls_between: Vec<Vec<String>> = world.calls().into_iter().skip(calls_before).collect();
        assert_eq!(std::fs::read(&state_file).ok(), state_before, "the second loop did not touch the state file");
        // The first loop goes on: it makes calls after the refusal.
        let seen = world.calls().len();
        wait_for("the first loop's next poll", || world.calls().len() > seen);
        (refused, calls_between, world.calls().len())
    });

    let fault = refused.expect_err("the second loop is refused");
    assert!(is_another_loop(&fault), "{fault}");
    assert!(fault.message.contains(&format!("process id {}", std::process::id())), "it says who holds the lock: {fault}");
    assert!(fault.message.contains("Nothing was touched"), "{fault}");
    assert!(before.iter().all(|call| call.first().map(String::as_str) == Some("tasks") || call.first().map(String::as_str) == Some("members")), "only the first loop's own polls, none from the second: {before:?}");
    assert!(after > 0);
    assert!(first.is_ok(), "the first loop worked on and stopped when told to: {first:?}");
}

#[test]
fn a_loop_that_ends_lets_the_next_one_start_and_the_lock_says_so() {
    let world = World::new("Add the parser", "do it");
    let state_file = world.dir.path().join("serve-state.json");
    assert_eq!(holder(&state_file), Holder::Free, "no lock file yet");
    let (held, first) = serving(&world, &world.config(), |_| holder(&state_file));
    assert_eq!(held, Holder::Held(Some(std::process::id())), "a loop holds it while it serves");
    assert!(first.is_ok());
    assert_eq!(holder(&state_file), Holder::Free, "the system let go of it when the loop ended; the file stays");
    let (_, second) = serving(&world, &world.config(), |_| ());
    assert!(second.is_ok(), "the next loop starts: {second:?}");
}

#[test]
fn a_loop_whose_lock_file_is_removed_takes_it_again_at_its_next_poll() {
    let world = World::new("Add the parser", "do it");
    let state_file = world.dir.path().join("serve-state.json");
    let lock = lock_path(&state_file);
    let config = world.config();

    let ((back, refused), first) = serving(&world, &config, |_| {
        std::fs::remove_file(&lock).unwrap();
        wait_for("the loop to take the lock again", || lock.exists());
        let back = crate::world::holder_of_file(&lock);
        // A new loop is refused again: the name names the file the first loop holds.
        let refused = serve(&config, &no_plan, &no_runner, &|_| {}, &CancelToken::new());
        (back, refused)
    });

    assert_eq!(back, Some(std::process::id()));
    assert!(is_another_loop(&refused.expect_err("refused")));
    assert!(first.is_ok(), "the first loop was never stopped by it: {first:?}");
}

#[test]
fn a_loop_whose_lock_name_now_belongs_to_another_loop_stops_at_once_without_a_word_to_nika() {
    let world = World::new("Add the parser", "do it");
    let state_file = world.dir.path().join("serve-state.json");
    let lock = lock_path(&state_file);
    let (calls_at_loss, first) = serving(&world, &world.config(), |world| {
        // Another loop holds a lock file of its own and puts it under the name: the first loop's
        // file is now nobody's name.
        let other = world.dir.path().join("other.lock");
        let held = nk_proc::HeldLock::try_take(&other).unwrap().expect("a free lock");
        std::fs::rename(&other, &lock).unwrap();
        let start = Instant::now();
        // The loop ends by itself, at its next poll.
        wait_for("the loop to stop by itself", || {
            let calls = world.calls();
            let stopped = calls.iter().any(|call| is_state(call, "idle") && call.contains(&"stopped".to_string()));
            assert!(!stopped, "a loop that lost its lock must not say a word to Nanika: {calls:#?}");
            start.elapsed() > Duration::from_millis(600)
        });
        (world.calls(), held)
    });
    let (calls, _held) = calls_at_loss;
    let fault = first.expect_err("the loop stopped with a refusal");
    assert!(is_another_loop(&fault), "{fault}");
    assert!(!calls.iter().any(|call| is_state(call, "idle") && call.contains(&"stopped".to_string())), "no goodbye: {calls:#?}");
}

#[test]
fn two_spellings_of_one_state_file_get_one_lock() {
    // Round 3: a link, a `..` and a file that is not there yet all name one state file.
    let world = World::new("Add the parser", "do it");
    let real = world.dir.path().join("serve-state.json");
    let link = world.dir.path().join("link");
    std::os::unix::fs::symlink(world.dir.path(), &link).unwrap();
    let through_link = link.join("serve-state.json");
    let roundabout = world.dir.path().join("sub").join("..").join("serve-state.json");
    std::fs::create_dir_all(world.dir.path().join("sub")).unwrap();
    assert!(!real.exists(), "the state file is not there yet");
    assert_eq!(lock_path(&through_link), lock_path(&real), "through a link, for a file that is not there yet");
    assert_eq!(lock_path(&roundabout), lock_path(&real));
    // And a loop started with one spelling refuses a loop started with the other.
    let mut config = world.config();
    config.state_file = through_link;
    let mut other = world.config();
    other.state_file = real.clone();
    let (refused, first) = serving(&world, &config, |_| serve(&other, &no_plan, &no_runner, &|_| {}, &CancelToken::new()));
    assert!(is_another_loop(&refused.expect_err("the second spelling is refused")));
    assert!(first.is_ok());
    // A file that is there, behind a link of its own, locks beside the real file.
    std::fs::write(&real, "{}").unwrap();
    let file_link = world.dir.path().join("file-link.json");
    std::os::unix::fs::symlink(&real, &file_link).unwrap();
    assert_eq!(lock_path(&file_link), lock_path(&real));
}

#[test]
fn a_loop_that_finds_the_lock_taken_for_an_instant_still_starts_and_one_that_finds_it_taken_for_good_is_refused() {
    // Round 3: `nk serve check` holds the lock for an instant when it asks about it.
    let world = World::new("Add the parser", "do it");
    let state_file = world.dir.path().join("serve-state.json");
    let lock = lock_path(&state_file);
    let held = nk_proc::HeldLock::try_take(&lock).unwrap().expect("a free lock");
    let letting_go = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    let began = Instant::now();
    let taken = crate::world::World::take(&state_file);
    letting_go.join().unwrap();
    assert!(taken.is_ok(), "a lock held for 300 ms does not refuse a start");
    assert!(began.elapsed() >= Duration::from_millis(250) && began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    // Held for good: refused after about a second, with the holder's id.
    let began = Instant::now();
    let refused = crate::world::World::take(&state_file).err().expect("refused");
    assert!(is_another_loop(&refused), "{refused}");
    assert!(began.elapsed() >= Duration::from_millis(900), "it tried again over a second: {:?}", began.elapsed());
    drop(taken);
}
