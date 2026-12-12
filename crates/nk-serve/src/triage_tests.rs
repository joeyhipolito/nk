//! The loop with triage: a greeting is answered and closed, a question is answered by the
//! answerer and closed, a request about the Nanika app itself is answered with a button and
//! closed (see `app_request_tests`), work is planned as before with its size handed on, a
//! person can insist, and with no triage function the loop is exactly what it was.
//!
//! A fake `nika` script records every call it answers. Triage and the answerer are fake
//! closures, so nothing here starts an agent. Every case that must not run a mission uses a
//! runner that fails the test if a mission is started.

use super::*;
use nk_core::{Fault, FaultKind, MissionSpec, Worker};
use nk_triage::{AppAction, By};
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;
use tempfile::TempDir;

mod app_request_tests;
mod thread_tests;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
# One write per call: the record is built first and appended in one step, so a reader never sees
# half of one, and two calls made at the same time never write between each other's words.
rec=$({ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; }); printf '%s' "$rec" >> "$dir/calls.log"
case "$1" in
  tasks) if [ -f "$dir/closed" ]; then echo '[]'; else cat "$dir/tasks.json"; fi ;;
  members) cat "$dir/members.json" ;;
  channels) echo '[]' ;;
  thread) cat "$dir/thread.json" ;;
  task)
    if [ "$3" = "--state" ]; then case "$4" in done|error|cancelled) touch "$dir/closed" ;; esac; fi
    echo '{}' ;;
  send)
    if [ -f "$dir/fail-send" ]; then echo 'could not connect to the server' >&2; exit 1; fi
    if [ -f "$dir/no-action" ]; then for a in "$@"; do if [ "$a" = "--action" ]; then echo "error: unexpected argument '--action' found" >&2; exit 2; fi; done; fi
    n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  ask)
    echo apr_1 >&2
    line=$(head -n 1 "$dir/answers" 2>/dev/null)
    if [ -z "$line" ]; then
      # The plan's question is put and stays open (it is not waited for).
      echo $$ > "$dir/pid"
      echo '{"id":"apr_1","status":"pending","answer":null,"answered_by":null}'; exit 0
    fi
    tail -n +2 "$dir/answers" > "$dir/answers.rest"; mv "$dir/answers.rest" "$dir/answers"
    printf '{"id":"apr_1","status":"answered","answer":"%s","answered_by":"mem_joan"}\n' "$line" ;;
  *) echo '{}' ;;
esac
"#;

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"},{"id":"mem_ana","username":"ana","owner_id":null}]"#;

/// One recorded call of the fake `nika`.
#[derive(Clone, Debug)]
struct Call {
    args: Vec<String>,
}

impl Call {
    fn verb(&self) -> &str {
        self.args.first().map_or("", String::as_str)
    }
    fn has(&self, word: &str) -> bool {
        self.args.iter().any(|a| a == word)
    }
    fn closes_task(&self) -> bool {
        self.verb() == "task" && matches!(self.args.get(3).map(String::as_str), Some("done" | "error" | "cancelled"))
    }
    /// The button on a `send`, read back as JSON: the argument after `--action`.
    fn action(&self) -> Option<serde_json::Value> {
        let at = self.args.iter().position(|a| a == "--action")?;
        serde_json::from_str(self.args.get(at + 1)?).ok()
    }
}

/// The scene: a fake `nika`, a throwaway repo and a state file.
struct World {
    dir: TempDir,
    repo: PathBuf,
}

impl World {
    /// A scene with one new task from the owner. The task's thread hangs from its own
    /// message, so there is nothing before it.
    fn with_request(request: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, crate::fakenika::script(SCRIPT)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let world = Self { dir, repo };
        world.set("members.json", MEMBERS);
        world.set("answers", "stop\n");
        world.set_task("mem_joan", "msg_root", request);
        world
    }

    fn set(&self, file: &str, contents: &str) {
        std::fs::write(self.dir.path().join(file), contents).unwrap();
    }

    fn set_task(&self, requested_by: &str, source_message: &str, request: &str) {
        let task = serde_json::json!([{
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": source_message,
            "requested_by": requested_by, "assignee": "mem_nk", "title": "The title", "request": request,
            "state": "created", "created_at": 1, "updated_at": 1, "result": null
        }]);
        self.set("tasks.json", &task.to_string());
    }

    fn config(&self) -> ServeConfig {
        let mut config = ServeConfig::new(self.dir.path().join("crew"), "nk", self.dir.path().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 2;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        config
    }

    /// The calls after the announcement every start makes first (`state idle --note "waiting for
    /// tasks"`); these tests are about what a message does, not about starting. Only whole records
    /// count: the text after the last separator is a call still being written, and is left out.
    fn calls(&self) -> Vec<Call> {
        let raw = crate::fakenika::raw_calls(self.dir.path());
        let mut calls: Vec<Call> = raw
            .rsplit_once('\x1e')
            .map_or("", |(whole, _unfinished)| whole)
            .split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                Call { args }
            })
            .collect();
        if calls.first().is_some_and(|c| c.args == ["state", "idle", "--note", "waiting for tasks"]) {
            calls.remove(0);
        }
        calls
    }

    fn verbs(&self) -> Vec<String> {
        self.calls().iter().map(|c| c.verb().to_string()).collect()
    }

    fn sends(&self) -> Vec<String> {
        self.calls().iter().filter(|c| c.verb() == "send").filter_map(|c| c.args.get(2).cloned()).collect()
    }

    /// The `task <id> --state <state> --result <text>` call that closed the task.
    fn closing(&self) -> Vec<String> {
        self.calls().into_iter().find(Call::closes_task).map(|c| c.args).unwrap_or_default()
    }
}

fn closed_and_idle(calls: &[Call]) -> bool {
    calls.iter().position(Call::closes_task).is_some_and(|i| calls[i..].iter().any(|c| c.verb() == "state" && c.has("idle")))
}

/// A planner that records what it was asked and always plans.
#[derive(Default)]
struct Planner {
    asked: Mutex<Vec<(String, Option<PathBuf>, Option<Size>)>>,
    /// The thread lines each request came with, in the order the planner was asked.
    threads: Mutex<Vec<Vec<String>>>,
    /// Waits until the loop is stopped and ends as cancelled instead of planning (a loop stopped while it plans).
    hang: bool,
}

impl Planner {
    fn hanging() -> Self {
        Self { hang: true, ..Self::default() }
    }
    fn threads(&self) -> Vec<Vec<String>> {
        self.threads.lock().unwrap().clone()
    }
    fn call(&self, ask: &PlanAsk, cancel: &CancelToken) -> Outcome<Plan> {
        self.asked.lock().unwrap().push((ask.goal.clone(), ask.repo.clone(), ask.size));
        self.threads.lock().unwrap().push(ask.thread.clone());
        if self.hang {
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            return Err(Fault::new(FaultKind::Cancelled, "planning was cancelled"));
        }
        let spec = MissionSpec { title: "A plan".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        Ok(Plan { spec, text: "PHASE: build | OBJECTIVE: x".into(), tries: 1, usage: nk_core::Usage::default(), concerns: vec![] })
    }
    fn asked(&self) -> Vec<(String, Option<PathBuf>, Option<Size>)> {
        self.asked.lock().unwrap().clone()
    }
}

/// A worker for the real `nk_triage::triage`: it answers with `text` and counts its calls.
struct ScriptedWorker {
    text: String,
    calls: AtomicU32,
}

impl ScriptedWorker {
    fn new(text: &str) -> Self {
        Self { text: text.into(), calls: AtomicU32::new(0) }
    }
}

impl Worker for ScriptedWorker {
    fn run(&self, _: &nk_core::WorkRequest, _: &dyn nk_core::EventSink, _: &CancelToken) -> Outcome<nk_core::AttemptResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(nk_core::AttemptResult { exit: nk_core::WorkerExit::Completed, usage: nk_core::Usage::default(), session: None, final_text: self.text.clone() })
    }
}

type Seen<T> = Arc<Mutex<Vec<T>>>;

fn decision(kind: Kind, size: Option<Size>, reply: Option<&str>) -> Triage {
    Triage { kind, size, reply: reply.map(String::from), action: None, by: By::Model, note: None, elapsed: Duration::from_millis(2_100), usage: None }
}

/// A decision that the message is about the Nanika app, with the reply and the button the model gave.
fn app_decision(reply: Option<&str>, action: Option<AppAction>) -> Triage {
    Triage { kind: Kind::App, action, ..decision(Kind::App, None, reply) }
}

/// Triage that always says `decision` and records what it was asked.
fn triage_says(decision: Triage) -> (Arc<TriageFn>, Seen<TriageRequest>) {
    let seen: Seen<TriageRequest> = Arc::default();
    let record = Arc::clone(&seen);
    let function: Arc<TriageFn> = Arc::new(move |request, _cancel| {
        record.lock().unwrap().push(request.clone());
        decision.clone()
    });
    (function, seen)
}

/// Triage for the cases where it must not be asked: it records every call (the test then
/// asserts there were none) and answers chat, which would visibly close the task.
fn triage_must_not_run() -> (Arc<TriageFn>, Seen<TriageRequest>) {
    triage_says(decision(Kind::Chat, None, Some("triage ran when it should not have")))
}

/// An answerer that returns `result` and records what it was asked.
fn answers_with(result: Outcome<String>) -> (Arc<AnswerFn>, Seen<AnswerRequest>) {
    let seen: Seen<AnswerRequest> = Arc::default();
    let record = Arc::clone(&seen);
    let function: Arc<AnswerFn> = Arc::new(move |request, _cancel| {
        record.lock().unwrap().push(request.clone());
        result.clone()
    });
    (function, seen)
}

struct Driven {
    log: Vec<String>,
    missions_started: u32,
}

/// Cancels the loop when it is dropped, so it stops on every way out of the block that drives
/// it, a panic of the test's own check included. A scope waits for its threads, so a loop left
/// running would hold the test up for ever.
struct StopLoop<'a>(&'a CancelToken);

impl Drop for StopLoop<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Runs the loop on a thread until `done` is true of the recorded calls (or 30 seconds), then
/// stops it. The runner counts the missions it is asked to start and refuses them. The loop is
/// stopped on every way out, a panic in `done` or in an assertion included.
fn drive(world: &World, config: &ServeConfig, planner: &Planner, done: impl Fn(&[Call]) -> bool) -> Driven {
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let missions = AtomicU32::new(0);
    std::thread::scope(|scope| {
        let _stop = StopLoop(&cancel);
        let handle = scope.spawn(|| {
            serve(
                config,
                &|ask, cancel| planner.call(ask, cancel),
                &|_reporter, _gate| {
                    missions.fetch_add(1, Ordering::SeqCst);
                    Err(Fault::internal("no mission should be started in this test"))
                },
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        let started = Instant::now();
        while !done(&world.calls()) {
            if started.elapsed() > crate::fakenika::LONG {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point. calls: {:#?}\nlog: {:#?}", world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        assert_eq!(handle.join().unwrap(), Ok(()));
    });
    Driven { log: log.into_inner().unwrap(), missions_started: missions.load(Ordering::SeqCst) }
}

/// Drives a task all the way to its close.
fn drive_to_the_close(world: &World, config: &ServeConfig, planner: &Planner) -> Driven {
    drive(world, config, planner, closed_and_idle)
}

// ------------------------------------------------------------------------------ chat

#[test]
fn a_greeting_is_answered_and_closed_with_no_plan_no_question_and_no_working_state() {
    let world = World::with_request("@nk yow");
    let mut config = world.config();
    // The real triage with a worker that is never needed: the rules decide.
    let worker = Arc::new(ScriptedWorker::new("never used"));
    let for_triage = Arc::clone(&worker);
    config.triage = Some(Arc::new(move |request, cancel| nk_triage::triage(request, for_triage.as_ref(), cancel)));
    let (answer, answered) = answers_with(Ok("not used".into()));
    config.answer = Some(answer);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);

    let calls = world.calls();
    let verbs: Vec<&str> = calls.iter().map(Call::verb).take(5).collect();
    assert_eq!(verbs, ["tasks", "members", "send", "task", "state"], "{calls:#?}");
    assert_eq!(calls[2].args, ["send", "chan_1", "Hey! Tell me what you want done.", "--thread", "msg_root"]);
    assert_eq!(calls[3].args, ["task", "task_1", "--state", "done", "--result", "Answered in the thread."]);
    assert_eq!(calls[4].args, ["state", "idle", "--note", "waiting for tasks"]);
    assert!(!calls.iter().any(|c| c.verb() == "ask" || (c.verb() == "state" && c.has("working"))), "{calls:#?}");
    assert_eq!(world.sends().len(), 1, "the thread is told nothing about the triage itself");
    assert!(planner.asked().is_empty() && answered.lock().unwrap().is_empty());
    assert_eq!((driven.missions_started, worker.calls.load(Ordering::SeqCst)), (0, 0), "the rules decided, so no model was asked");
    assert!(driven.log.iter().any(|l| l.starts_with("task_1 is chat, by the rules in ")), "{:?}", driven.log);
}

#[test]
fn a_chat_the_model_decided_is_answered_with_the_models_reply() {
    let world = World::with_request("@nk how's it going over there?");
    let mut config = world.config();
    let (triage, seen) = triage_says(decision(Kind::Chat, None, Some("Going well! What do you need?")));
    config.triage = Some(triage);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);
    assert_eq!(world.sends(), ["Going well! What do you need?"]);
    assert_eq!(world.closing(), ["task", "task_1", "--state", "done", "--result", "Answered in the thread."]);
    assert!(planner.asked().is_empty());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(driven.log.iter().any(|l| l == "task_1 is chat, by the model in 2.1s"), "{:?}", driven.log);
}

#[test]
fn a_chat_with_no_reply_is_not_dropped_it_is_planned_as_work() {
    let world = World::with_request("hmm");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Chat, None, None)).0);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert_eq!(planner.asked(), [("hmm".to_string(), None, Some(Size::Normal))]);
}

#[test]
fn a_greeting_is_answered_even_when_the_repo_word_is_wrong() {
    let world = World::with_request("yow repo:/nowhere/at/all");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Chat, None, Some("Hey!"))).0);
    drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(world.sends(), ["Hey!"]);
    assert_eq!(world.closing()[3], "done");
}

// -------------------------------------------------------------------------- questions

#[test]
fn a_question_is_answered_in_the_thread_and_closed_with_no_plan_and_no_approval() {
    let world = World::with_request("placeholder");
    world.set_task("mem_joan", "msg_root", &format!("@nk why is it slow? repo:{}", world.repo.display()));
    let mut config = world.config();
    let (triage, asked_triage) = triage_says(decision(Kind::Question, None, None));
    let (answer, asked_answer) = answers_with(Ok("Because of the lock in the cache.".into()));
    config.triage = Some(triage);
    config.answer = Some(answer);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);

    let calls = world.calls();
    let verbs: Vec<&str> = calls.iter().map(Call::verb).take(7).collect();
    assert_eq!(verbs, ["tasks", "members", "task", "state", "send", "task", "state"], "{calls:#?}");
    assert_eq!(calls[2].args, ["task", "task_1", "--state", "working"]);
    assert_eq!(calls[3].args, ["state", "working", "--note", "answering", "--task", "task_1"]);
    assert_eq!(calls[4].args, ["send", "chan_1", "Because of the lock in the cache.", "--thread", "msg_root"]);
    assert_eq!(calls[5].args, ["task", "task_1", "--state", "done", "--result", "Answered in the thread."]);
    assert_eq!(calls[6].args, ["state", "idle", "--note", "waiting for tasks"]);
    assert!(!calls.iter().any(|c| c.verb() == "ask"), "a question needs no approval");
    assert!(planner.asked().is_empty());
    assert_eq!(driven.missions_started, 0);
    // The answerer got the question (the repo word taken out) and the repo; triage was told
    // the channel has one.
    let asked = asked_answer.lock().unwrap().clone();
    assert_eq!(asked, [AnswerRequest { text: "@nk why is it slow?".into(), repo: Some(world.repo.clone()), channel: "chan_1".into(), thread: vec![] }]);
    assert!(asked_triage.lock().unwrap()[0].has_repo);
    assert!(driven.log.iter().any(|l| l == "task_1 is question, by the model in 2.1s"), "{:?}", driven.log);
}

#[test]
fn a_long_answer_is_cut_with_a_line_saying_so() {
    let world = World::with_request("why?");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Question, None, None)).0);
    config.answer = Some(answers_with(Ok("word ".repeat(10_000))).0);
    drive_to_the_close(&world, &config, &Planner::default());
    let posted = &world.sends()[0];
    assert!(posted.ends_with("(The answer was cut here because it is longer than one message.)"), "{}", &posted[posted.len() - 100..]);
    assert!(posted.chars().count() < crate::text::MESSAGE_MAX);
    assert_eq!(world.closing()[3], "done");
}

#[test]
fn an_answer_that_fails_says_so_in_the_thread_and_closes_the_task_as_an_error() {
    let world = World::with_request("why?");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Question, None, None)).0);
    config.answer = Some(answers_with(Err(Fault::io("the program crashed"))).0);
    drive_to_the_close(&world, &config, &Planner::default());
    assert_eq!(world.sends(), ["I could not answer that: the program crashed"]);
    assert_eq!(world.closing(), ["task", "task_1", "--state", "error", "--result", "I could not answer that: the program crashed"]);
}

#[test]
fn an_answer_with_no_text_is_an_error_not_an_empty_message() {
    let world = World::with_request("why?");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Question, None, None)).0);
    config.answer = Some(answers_with(Ok("  \n".into())).0);
    drive_to_the_close(&world, &config, &Planner::default());
    assert!(world.sends()[0].starts_with("I tried to answer, but the answer came back empty"), "{:?}", world.sends());
    assert_eq!(world.closing()[3], "error");
}

#[test]
fn stopping_the_loop_while_a_question_is_being_answered_cancels_the_task() {
    let world = World::with_request("why?");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Question, None, None)).0);
    config.answer = Some(Arc::new(|_request, cancel| {
        while !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(Fault::new(FaultKind::Cancelled, "cancelled"))
    }));
    drive(&world, &config, &Planner::default(), |calls| calls.iter().any(|c| c.verb() == "state" && c.has("answering")));
    assert_eq!(world.sends(), ["I was stopped before I could answer."]);
    assert_eq!(world.closing()[3], "cancelled");
}

#[test]
fn a_question_about_a_repo_that_is_not_a_repo_is_an_error_and_is_not_answered() {
    let world = World::with_request("why is it slow? repo:/nowhere/at/all");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Question, None, None)).0);
    let (answer, asked) = answers_with(Ok("never".into()));
    config.answer = Some(answer);
    drive_to_the_close(&world, &config, &Planner::default());
    assert!(world.sends()[0].contains("it is not the top folder of a git repository"), "{:?}", world.sends());
    assert_eq!(world.closing()[3], "error");
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn a_question_with_nothing_to_answer_it_is_planned_as_work() {
    let world = World::with_request("why is it slow?");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Question, None, None)).0);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);
    assert_eq!(planner.asked(), [("why is it slow?".to_string(), None, None)]);
    assert!(driven.log.iter().any(|l| l.contains("nothing to answer with")), "{:?}", driven.log);
}

// ------------------------------------------------------------------------------- work

#[test]
fn work_is_planned_as_before_with_the_size_passed_to_the_planner() {
    for size in [Size::Small, Size::Normal, Size::Large] {
        let world = World::with_request("Add the parser");
        let mut config = world.config();
        config.triage = Some(triage_says(decision(Kind::Work, Some(size), None)).0);
        config.answer = Some(answers_with(Ok("not used".into())).0);
        let planner = Planner::default();
        let driven = drive_to_the_close(&world, &config, &planner);
        assert_eq!(planner.asked(), [("Add the parser".to_string(), None, Some(size))], "{size:?}");
        // The ordinary path: working, the plan, the approval, and stop closes it.
        let verbs = world.verbs();
        assert_eq!(&verbs[..7], ["tasks", "members", "task", "state", "send", "help", "ask"], "{verbs:?}");
        assert_eq!(world.closing()[3], "cancelled");
        assert!(driven.log.iter().any(|l| l == &format!("task_1 is work ({}), by the model in 2.1s", size.as_str())), "{:?}", driven.log);
    }
}

#[test]
fn a_greeting_with_a_request_goes_to_the_model_not_the_rules_and_is_planned_as_work() {
    let world = World::with_request("@nk hi, can you fix the build?");
    let mut config = world.config();
    let worker = Arc::new(ScriptedWorker::new(r#"{"kind":"work","size":"small"}"#));
    let for_triage = Arc::clone(&worker);
    config.triage = Some(Arc::new(move |request, cancel| nk_triage::triage(request, for_triage.as_ref(), cancel)));
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert_eq!(worker.calls.load(Ordering::SeqCst), 1);
    assert_eq!(planner.asked(), [("@nk hi, can you fix the build?".to_string(), None, Some(Size::Small))]);
}

// ------------------------------------------------------------------------- insisting

#[test]
fn do_and_plan_are_work_without_any_triage_and_the_word_is_not_in_the_goal() {
    for (request, goal) in [("@nk do: yow", "yow"), ("plan: say hi", "say hi"), ("@nk Plan:   hello there", "hello there")] {
        let world = World::with_request(request);
        let mut config = world.config();
        let (triage, asked) = triage_must_not_run();
        config.triage = Some(triage);
        let planner = Planner::default();
        let driven = drive_to_the_close(&world, &config, &planner);
        assert!(asked.lock().unwrap().is_empty(), "{request:?}: triage must not run");
        assert_eq!(planner.asked(), [(goal.to_string(), None, None)], "{request:?}");
        assert!(driven.log.iter().any(|l| l == "task_1 is work, as asked with do: or plan:"), "{:?}", driven.log);
    }
}

#[test]
fn ask_is_a_question_without_any_triage() {
    let world = World::with_request("@nk ask: what does the cache do?");
    let mut config = world.config();
    let (triage, asked_triage) = triage_must_not_run();
    let (answer, asked_answer) = answers_with(Ok("It caches.".into()));
    config.triage = Some(triage);
    config.answer = Some(answer);
    let planner = Planner::default();
    let driven = drive_to_the_close(&world, &config, &planner);
    assert!(asked_triage.lock().unwrap().is_empty());
    assert_eq!(asked_answer.lock().unwrap()[0].text, "what does the cache do?");
    assert_eq!(world.sends(), ["It caches."]);
    assert!(planner.asked().is_empty());
    assert!(driven.log.iter().any(|l| l == "task_1 is a question, as asked with ask:"), "{:?}", driven.log);
}

#[test]
fn ask_with_no_answerer_is_planned_as_work() {
    let world = World::with_request("ask: what does the cache do?");
    let mut config = world.config();
    config.triage = Some(triage_must_not_run().0);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert_eq!(planner.asked(), [("what does the cache do?".to_string(), None, None)]);
}

// -------------------------------------------------------------------------- triage off

#[test]
fn with_no_triage_every_message_is_planned_exactly_as_before() {
    for request in ["@nk yow", "do: yow", "ask: why?"] {
        let world = World::with_request(request);
        let mut config = world.config();
        config.answer = Some(answers_with(Ok("never".into())).0);
        let planner = Planner::default();
        let driven = drive_to_the_close(&world, &config, &planner);
        assert_eq!(planner.asked(), [(request.to_string(), None, None)], "{request:?}: the words stay in the goal and there is no size");
        assert!(!driven.log.iter().any(|l| l.contains(" is ")), "no triage line: {:?}", driven.log);
        let verbs = world.verbs();
        assert_eq!(&verbs[..7], ["tasks", "members", "task", "state", "send", "help", "ask"], "{verbs:?}");
    }
}

#[test]
fn someone_who_may_not_ask_is_never_triaged() {
    let world = World::with_request("@nk yow");
    world.set_task("mem_ana", "msg_root", "@nk yow");
    let mut config = world.config();
    let (triage, asked) = triage_must_not_run();
    config.triage = Some(triage);
    let planner = Planner::default();
    drive_to_the_close(&world, &config, &planner);
    assert!(asked.lock().unwrap().is_empty(), "triage must not run for someone who may not ask");
    assert_eq!(world.closing()[3], "cancelled");
    assert!(world.sends()[0].contains("Only @joan can ask me"), "{:?}", world.sends());
}

// -------------------------------------------------------------------- thread context

const THREAD: &str = r#"{"root":{"id":"msg_root","author_id":"mem_joan","text":"the cache is slow","deleted":false},
    "replies":[{"id":"m2","author_id":"mem_nk","text":"which part?","deleted":false},
               {"id":"m3","author_id":"mem_joan","text":"the lookups","deleted":false},
               {"id":"m_ask","author_id":"mem_joan","text":"@nk and why?","deleted":false},
               {"id":"m_after","author_id":"mem_joan","text":"posted later","deleted":false}],"task":null}"#;

#[test]
fn a_mention_inside_a_thread_gives_triage_and_the_answerer_the_messages_before_it_with_one_lookup() {
    let world = World::with_request("and why?");
    world.set_task("mem_joan", "m_ask", "and why?");
    world.set("thread.json", THREAD);
    let mut config = world.config();
    let (triage, asked_triage) = triage_says(decision(Kind::Question, None, None));
    let (answer, asked_answer) = answers_with(Ok("Because.".into()));
    config.triage = Some(triage);
    config.answer = Some(answer);
    drive_to_the_close(&world, &config, &Planner::default());

    let earlier = ["joan: the cache is slow", "nk: which part?", "joan: the lookups"].map(String::from).to_vec();
    assert_eq!(asked_triage.lock().unwrap()[0].thread, earlier);
    assert_eq!(asked_answer.lock().unwrap()[0].thread, earlier);
    let lookups: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "thread").collect();
    assert_eq!(lookups.len(), 1, "looked up once and kept");
    assert_eq!(lookups[0].args, ["thread", "msg_root"]);
}

#[test]
fn a_new_thread_has_nothing_before_it_so_nika_is_not_asked() {
    let world = World::with_request("why?");
    let mut config = world.config();
    config.triage = Some(triage_says(decision(Kind::Chat, None, Some("hi"))).0);
    drive_to_the_close(&world, &config, &Planner::default());
    assert!(!world.verbs().contains(&"thread".to_string()), "{:?}", world.verbs());
}

#[test]
fn a_thread_nika_cannot_read_just_means_no_context() {
    let world = World::with_request("and why?");
    world.set_task("mem_joan", "m_ask", "and why?");
    world.set("thread.json", "this is not json");
    let mut config = world.config();
    let (triage, asked) = triage_says(decision(Kind::Chat, None, Some("hi")));
    config.triage = Some(triage);
    let driven = drive_to_the_close(&world, &config, &Planner::default());
    assert!(asked.lock().unwrap()[0].thread.is_empty());
    assert!(driven.log.iter().any(|l| l.contains("could not read the thread of task_1")), "{:?}", driven.log);
    assert_eq!(world.sends(), ["hi"], "the task is still handled");
}

#[test]
fn the_config_debug_output_names_triage_and_answer_without_showing_them() {
    let world = World::with_request("x");
    let mut config = world.config();
    assert!(format!("{config:?}").contains("triage: None"));
    config.triage = Some(triage_says(decision(Kind::Work, Some(Size::Normal), None)).0);
    config.answer = Some(answers_with(Ok(String::new())).0);
    let shown = format!("{config:?}");
    assert!(shown.contains("triage: Some(\"given\")") && shown.contains("answer: Some(\"given\")"), "{shown}");
}
