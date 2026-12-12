//! A run that rested is carried on, stopped or dropped by the SAME loop process
//! that ran it. The real engine, the real wiring (`wire_with`, `resume_run`), a real git repository and a
//! scripted `claude` all run in this one process; nothing is faked but the agent program. The fakes of the
//! loop's own tests (a runner that is not the engine) are why a run's log that stayed open in the loop's slot
//! was not seen: "another process is still writing its log, so it is still running".

use crate::args::AskMode;
use crate::places::Places;
use crate::sandbox::SandboxSettings;
use crate::serve::resume_run;
use crate::wiring::{Extras, RoomUse, SinkSlot, WireOptions, wire_with};
use nk_core::{CancelToken, CheckSpec, Event, EventKind, MissionSpec, PhaseId, PhaseKind, PhaseSpec, Reporter, RunOutcome, RunSummary, Runtime};
use nk_engine::Baseline;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const CLAUDE: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
# A test that wants a slow agent makes this file; the agent waits while it is there.
dir="$(dirname "$0")"
while [ -f "$dir/hold-claude" ]; do sleep 0.1; done
echo "built" >> built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
"##;

/// Asks the run's token to rest when the phase named finishes: the hold arriving between two phases.
struct RestAfter {
    phase: &'static str,
    token: CancelToken,
}

impl Reporter for RestAfter {
    fn on_event(&self, event: &Event) {
        if matches!(event.kind, EventKind::PhaseFinished { .. }) && event.phase.as_ref().is_some_and(|p| p.as_str() == self.phase) {
            self.token.rest();
        }
    }
}

struct Scene {
    dir: tempfile::TempDir,
    places: Places,
    options: WireOptions,
    slot: SinkSlot,
    stop: CancelToken,
}

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git").current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

impl Scene {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for sub in ["runs", "worktrees", "personas", "repo"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        git(&root.join("repo"), &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("repo/README.md"), "hello\n").unwrap();
        git(&root.join("repo"), &["add", "-A"]);
        git(&root.join("repo"), &["commit", "-q", "-m", "first"]);
        let claude = root.join("claude");
        std::fs::write(&claude, CLAUDE).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let places = Places {
            runs_dir: root.join("runs"),
            worktrees_dir: root.join("worktrees"),
            personas_dir: root.join("personas"),
            skills_dirs: vec![],
            prices_file: None,
            claude_bin: claude,
            codex_bin: root.join("no-codex-here"),
            nika_bin: root.join("no-crew-here"),
            git_bin: PathBuf::from("git"),
            gh_bin: PathBuf::from("gh"),
        };
        let sandbox = SandboxSettings { on: false, baseline: Baseline::Off, ..SandboxSettings::default() };
        let options = WireOptions { runtime: Some(Runtime::Claude), ask: AskMode::None, nika_channel: None, budget_cents: None, sandbox, quiet: true, verbose: false };
        Self { dir, places, options, slot: Arc::new(Mutex::new(None)), stop: CancelToken::new() }
    }

    fn spec(&self) -> MissionSpec {
        let phase = |id: &str, deps: &[&str]| PhaseSpec {
            id: id.into(),
            kind: PhaseKind::Work,
            objective: format!("do {id}"),
            persona: None,
            skills: vec![],
            depends: deps.iter().map(|d| PhaseId::from(*d)).collect(),
            runtime: None,
            tier: None,
            checks: vec![CheckSpec { name: "built".into(), argv: vec!["test".into(), "-f".into(), "built.txt".into()], timeout_secs: 30 }],
            max_attempts: Some(1),
            timeout_secs: Some(60),
        };
        MissionSpec { title: "two phases".into(), repo: Some(self.dir.path().join("repo")), base: Some("main".into()), allow_unchecked: false, phases: vec![phase("one", &[]), phase("two", &["one"])] }
    }

    fn extras(&self, reporters: Vec<Arc<dyn Reporter>>) -> Extras {
        // These runs never wait for the real room or read the real memory pressure.
        Extras { reporters, slot: Some(self.slot.clone()), stop: Some(self.stop.clone()), no_upload: true, room: RoomUse::Off, ..Extras::default() }
    }

    /// Runs the mission in this process until it rests after phase `one`, as a run under a hold does.
    fn run_that_rests(&self) -> RunSummary {
        let token = self.stop.child();
        let wired = wire_with(&self.places, &self.options, self.extras(vec![Arc::new(RestAfter { phase: "one", token: token.clone() })])).unwrap();
        let summary = wired.runner.run(&self.spec(), &token).unwrap();
        assert_eq!(summary.outcome, RunOutcome::Cancelled, "it rested");
        assert!(!std::fs::read_to_string(&summary.log_path).unwrap().contains("run_finished"), "a rest writes no end");
        summary
    }

    /// What the loop does for a run it carries on: the same call, the same slot, in the same process.
    fn carry_on(&self, run: &str, token: &CancelToken) -> nk_core::Outcome<RunSummary> {
        resume_run(&self.places, &self.options, self.extras(vec![]), run, &|_: &[Event]| {}, token)
    }
}

#[test]
fn a_run_that_rested_is_carried_on_to_its_end_by_the_loop_that_ran_it() {
    let scene = Scene::new();
    let rested = scene.run_that_rests();
    let carried = scene.carry_on(rested.run.as_str(), &scene.stop.child());
    let summary = carried.unwrap_or_else(|fault| panic!("the loop could not carry its own rested run on: {fault}"));
    assert_eq!(summary.outcome, RunOutcome::Accepted);
}

#[test]
fn a_run_that_rested_and_is_stopped_ends_as_cancelled_by_the_loop_that_ran_it() {
    let scene = Scene::new();
    let rested = scene.run_that_rests();
    let token = scene.stop.child();
    token.cancel_by("@joan in Nanika");
    let summary = scene.carry_on(rested.run.as_str(), &token).unwrap_or_else(|fault| panic!("the loop could not stop its own rested run: {fault}"));
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert!(std::fs::read_to_string(&summary.log_path).unwrap().contains("run_finished"), "a stop is an end");
}

#[test]
fn a_run_that_rested_and_is_dropped_ends_as_cancelled_by_the_person_who_said_so() {
    let scene = Scene::new();
    let rested = scene.run_that_rests();
    let token = scene.stop.child();
    // `drop it` is a stop in the name of the person who answered: the same token, by name.
    token.cancel_by("@ana in Nanika");
    let summary = scene.carry_on(rested.run.as_str(), &token).unwrap_or_else(|fault| panic!("the loop could not drop its own rested run: {fault}"));
    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert!(std::fs::read_to_string(&summary.log_path).unwrap().contains("@ana in Nanika"), "and the log says who");
}

#[test]
fn a_run_that_rested_because_the_hold_could_not_be_read_goes_on_by_itself_and_may_rest_again() {
    let scene = Scene::new();
    let rested = scene.run_that_rests();
    // Carried on, it rests again at once (the hold is still not readable): the log stays open for no one.
    let again = scene.stop.child();
    again.rest();
    let second = scene.carry_on(rested.run.as_str(), &again).unwrap_or_else(|fault| panic!("the first carry-on failed: {fault}"));
    assert_eq!(second.outcome, RunOutcome::Cancelled, "it rested again");
    let last = scene.carry_on(rested.run.as_str(), &scene.stop.child()).unwrap_or_else(|fault| panic!("the second carry-on failed: {fault}"));
    assert_eq!(last.outcome, RunOutcome::Accepted);
}

/// A stop or a drop for a run that is paused or waits is finished on the loop's thread
/// while another run may be in motion. It must not take the shared sink slot from that run.
#[test]
fn a_stop_finished_beside_a_slow_run_does_not_take_the_slot_from_it_and_the_slow_run_is_accepted() {
    let scene = Scene::new();
    let rested = scene.run_that_rests();
    let hold = scene.dir.path().join("hold-claude");
    std::fs::write(&hold, "").unwrap();
    // The agent is let go however this ends (a failed assertion must not leave it waiting for a minute).
    struct LetGo(PathBuf);
    impl Drop for LetGo {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _let_go = LetGo(hold.clone());
    std::thread::scope(|scope| {
        // The slow run: its agent waits while the file is there.
        let slow = scope.spawn(|| {
            let wired = wire_with(&scene.places, &scene.options, scene.extras(vec![])).unwrap();
            wired.runner.run(&scene.spec(), &scene.stop.child())
        });
        let started = std::time::Instant::now();
        let mine = loop {
            if let Some(sink) = scene.slot.lock().unwrap().clone() {
                break sink;
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(30), "the slow run never filled the slot");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        // The stop of the paused run is finished beside it, with the same slot.
        let token = scene.stop.child();
        token.cancel_by("@joan in Nanika");
        let stopped = scene.carry_on(rested.run.as_str(), &token).unwrap_or_else(|fault| panic!("the stop could not be finished: {fault}"));
        assert_eq!(stopped.outcome, RunOutcome::Cancelled);
        let held = scene.slot.lock().unwrap().clone();
        assert!(held.is_some_and(|held| Arc::ptr_eq(&held, &mine)), "the slot still holds the slow run's sink");
        std::fs::remove_file(&hold).unwrap();
        let summary = slow.join().unwrap().unwrap_or_else(|fault| panic!("the slow run failed: {fault}"));
        assert_eq!(summary.outcome, RunOutcome::Accepted, "the slow run was accepted");
    });
    let stopped_log = std::fs::read_to_string(crate::runs::resolve_run(&scene.places.runs_dir, rested.run.as_str()).unwrap()).unwrap();
    assert!(stopped_log.contains("run_finished") && stopped_log.contains("@joan in Nanika"), "the stopped run's log ends as stopped");
}

/// `nk eval` runs the engine directly, trial after trial, with one slot. Whoever fills the
/// slot empties it when the run returns, or the first trial's sink (and its writer lock) stays in it for the whole eval.
#[test]
fn two_eval_trials_one_after_the_other_each_have_their_own_sink_in_the_slot_and_it_is_empty_after_them() {
    use nk_core::MissionRunner;
    let scene = Scene::new();
    let wired = wire_with(&scene.places, &scene.options, scene.extras(vec![])).unwrap();
    let runner = crate::commands::EvalRunner { engine: wired.engine.clone(), cancel: scene.stop.child(), slot: wired.slot.clone() };
    let hold = scene.dir.path().join("hold-claude");
    struct LetGo(PathBuf);
    impl Drop for LetGo {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _let_go = LetGo(hold.clone());
    let wait_for_sink = || {
        let started = std::time::Instant::now();
        loop {
            if let Some(sink) = scene.slot.lock().unwrap().clone() {
                return sink;
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(30), "no trial filled the slot");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let first = {
        std::fs::write(&hold, "").unwrap();
        std::thread::scope(|scope| {
            let trial = scope.spawn(|| runner.run(&scene.spec(), &CancelToken::new()));
            let sink = wait_for_sink();
            std::fs::remove_file(&hold).unwrap();
            assert_eq!(trial.join().unwrap().unwrap().outcome, RunOutcome::Accepted);
            sink
        })
    };
    assert!(scene.slot.lock().unwrap().is_none(), "after the first trial the slot is empty");
    std::fs::write(&hold, "").unwrap();
    std::thread::scope(|scope| {
        let trial = scope.spawn(|| runner.run(&scene.spec(), &CancelToken::new()));
        let second = wait_for_sink();
        assert!(!Arc::ptr_eq(&first, &second), "during the second trial the slot holds the second's sink, not the first's");
        std::fs::remove_file(&hold).unwrap();
        assert_eq!(trial.join().unwrap().unwrap().outcome, RunOutcome::Accepted);
    });
    assert!(scene.slot.lock().unwrap().is_none(), "after the second trial the slot is empty");
}

/// The order round 2 did not test. A stop is being finished (its engine call is still
/// going) when a run starts on the run's thread: the stop must not have taken the slot, so the run's own sink is
/// in it while it goes, and after the stop returns.
#[test]
fn a_stop_that_is_being_finished_when_a_run_starts_never_takes_the_slot_and_the_runs_own_sink_is_in_it_while_it_goes() {
    use std::sync::Condvar;
    /// Blocks the first event it is given until it is let go: the stop's engine call stays in progress.
    struct Block {
        reached: Arc<std::sync::atomic::AtomicBool>,
        open: Arc<(Mutex<bool>, Condvar)>,
    }
    impl Reporter for Block {
        fn on_event(&self, _event: &Event) {
            self.reached.store(true, std::sync::atomic::Ordering::SeqCst);
            let (lock, cv) = &*self.open;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
        }
    }
    let scene = Scene::new();
    let rested = scene.run_that_rests();
    let hold = scene.dir.path().join("hold-claude");
    std::fs::write(&hold, "").unwrap();
    struct LetGo(PathBuf);
    impl Drop for LetGo {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _let_go = LetGo(hold.clone());
    let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let open = Arc::new((Mutex::new(false), Condvar::new()));
    let release = |open: &Arc<(Mutex<bool>, Condvar)>| {
        *open.0.lock().unwrap() = true;
        open.1.notify_all();
    };
    let wired = wire_with(&scene.places, &scene.options, scene.extras(vec![])).unwrap();
    // Let the stop go however the scope is left (a failed assertion must not leave it blocked for ever).
    struct Open(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for Open {
        fn drop(&mut self) {
            *self.0 .0.lock().unwrap() = true;
            self.0 .1.notify_all();
        }
    }
    std::thread::scope(|scope| {
        let _open = Open(Arc::clone(&open));
        // The stop of the paused run, being finished: its token is already cancelled when it is entered.
        let stop = scope.spawn(|| {
            let token = scene.stop.child();
            token.cancel_by("@joan in Nanika");
            let block: Arc<dyn Reporter> = Arc::new(Block { reached: Arc::clone(&reached), open: Arc::clone(&open) });
            resume_run(&scene.places, &scene.options, scene.extras(vec![block]), rested.run.as_str(), &|_: &[Event]| {}, &token)
        });
        let started = std::time::Instant::now();
        while !reached.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(started.elapsed() < std::time::Duration::from_secs(30), "the stop never reached its engine call");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // A run starts on the run's thread while the stop is in progress.
        let run = scope.spawn(|| wired.runner.run(&scene.spec(), &scene.stop.child()));
        let began = |scene: &Scene| {
            std::fs::read_dir(&scene.places.runs_dir).unwrap().filter_map(Result::ok).any(|dir| {
                dir.file_name().to_string_lossy() != rested.run.as_str() && std::fs::read_to_string(dir.path().join("events.jsonl")).is_ok_and(|text| text.contains("attempt_started"))
            })
        };
        while !began(&scene) {
            assert!(started.elapsed() < std::time::Duration::from_secs(30), "the run never began");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        release(&open);
        let stopped = stop.join().unwrap().unwrap_or_else(|fault| panic!("the stop could not be finished: {fault}"));
        assert_eq!(stopped.outcome, RunOutcome::Cancelled);
        assert!(scene.slot.lock().unwrap().is_some(), "the run's own sink is in the slot while it goes, after the stop returned");
        std::fs::remove_file(&hold).unwrap();
        assert_eq!(run.join().unwrap().unwrap().outcome, RunOutcome::Accepted);
    });
}
