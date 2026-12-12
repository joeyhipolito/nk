//! End-to-end tests for triage in `nk serve`. The real `nk serve` loop, the real triage and
//! answering wiring and the real planner run against a fake `nika` program and a fake `claude`
//! that says what kind of message it was shown. Nothing reaches a real Nanika server or agent.
//!
//! The fake `claude` writes one line per call to `$NK_TEST_SEEN/calls.log`: what the call was
//! for (`triage`, `answer` or `plan`), the model it was started with and the folder it ran in.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Kept, World, fakes, interrupt, wait_for_exit};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;

/// A fake `claude` that recognises what it is asked by the prompt. It sorts a message by a
/// phrase in it, answers a question with a fixed sentence and plans with a one-phase mission.
const CLAUDE_TRIAGE: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
prompt=$(cat)
model=""; prev=""
for a in "$@"; do if [ "$prev" = "--model" ]; then model="$a"; fi; prev="$a"; done
log() { printf '%s|%s|%s\n' "$1" "$model" "$(pwd -P)" >> "$NK_TEST_SEEN/calls.log"; }
case "$prompt" in
  *"You sort one chat message"*)
    log triage
    case "$prompt" in
      *"how are you"*)
        printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"{\"kind\":\"chat\",\"reply\":\"Doing well, thanks for asking!\"}","total_cost_usd":0.001}' ;;
      *"what does"*)
        printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"{\"kind\":\"question\"}","total_cost_usd":0.001}' ;;
      *"rewrite everything"*)
        printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"{\"kind\":\"work\",\"size\":\"large\"}","total_cost_usd":0.001}' ;;
      *)
        printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"{\"kind\":\"work\",\"size\":\"small\"}","total_cost_usd":0.001}' ;;
    esac ;;
  *"answering a question from a teammate"*)
    log answer
    printf '%s' "$prompt" > "$NK_TEST_SEEN/answer-prompt.txt"
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"The cache holds parsed pages.","total_cost_usd":0.01}' ;;
  *"PHASE: build | OBJECTIVE:"*)
    log plan
    printf '%s' "$prompt" > "$NK_TEST_SEEN/plan-prompt.txt"
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Here is the plan.\n```\nPHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n```","total_cost_usd":0.03}' ;;
  *)
    log other
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01}' ;;
esac
"##;

/// The fake's path. It is written once, before any test starts a process, so no script is
/// being written while another test is starting children.
fn claude_triage() -> PathBuf {
    static FAKE: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    let (_, path) = FAKE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude-triage");
        fs::write(&path, CLAUDE_TRIAGE).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        (dir, path)
    });
    path.clone()
}

/// One call the fake `nika` recorded.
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
}

impl World {
    fn nika_dir(&self) -> PathBuf {
        self.path().join("crew-fake")
    }

    fn seen_dir(&self) -> PathBuf {
        self.path().join("seen")
    }

    /// The fake Nanika with one task from joan in #runs, and the answer waiting for a question.
    fn nika_with_task(&self, request: &str, answers: &str) {
        fs::create_dir_all(self.nika_dir()).unwrap();
        fs::create_dir_all(self.seen_dir()).unwrap();
        self.write("crew-fake/members.json", MEMBERS);
        self.write("crew-fake/channels.json", r##"[{"channel":{"id":"chan_1","name":"runs"},"unread":0}]"##);
        let task = serde_json::json!([{
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "The title", "request": request,
            "state": "created", "created_at": 1, "updated_at": 1, "result": null
        }]);
        self.write("crew-fake/tasks.json", &task.to_string());
        self.write("crew-fake/answers", answers);
    }

    /// A settings file for #runs and this world's repo; `extra` is more JSON members.
    fn serve_settings(&self, extra: &str) -> PathBuf {
        let json = format!(
            r##"{{ "agent": "nk", "crew_program": "{}", "allow": ["joan"], "channels": {{"#runs": "{}"}}, {extra}
                   "deliver": "never", "poll_seconds": 1, "state_file": "{}" }}"##,
            fakes().path("crew-serve").display(),
            self.repo().display(),
            self.path().join("serve-state.json").display()
        );
        self.write("serve.json", &json)
    }

    fn nika_calls(&self) -> Vec<Call> {
        let raw = fs::read_to_string(self.nika_dir().join("calls.log")).unwrap_or_default();
        raw.split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut parts: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                parts.pop();
                Call { args: parts }
            })
            .collect()
    }

    fn sends(&self) -> Vec<String> {
        self.nika_calls().iter().filter(|c| c.verb() == "send").map(|c| c.args[2].clone()).collect()
    }

    /// What the fake `claude` was called for: `(kind, model, folder)` in order.
    fn claude_calls(&self) -> Vec<(String, String, String)> {
        let raw = fs::read_to_string(self.seen_dir().join("calls.log")).unwrap_or_default();
        raw.lines()
            .map(|line| {
                let mut parts = line.splitn(3, '|');
                (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string())
            })
            .collect()
    }

    fn kinds(&self) -> Vec<String> {
        self.claude_calls().into_iter().map(|(kind, _, _)| kind).collect()
    }

    /// How the task was closed in Nanika: `(state, result)`.
    fn closing(&self) -> Option<(String, String)> {
        self.nika_calls().iter().find(|c| c.verb() == "task" && c.has("--state") && (c.has("done") || c.has("error") || c.has("cancelled"))).map(|c| {
            let state = c.args[3].clone();
            let result = c.args.get(5).cloned().unwrap_or_default();
            (state, result)
        })
    }
}

fn closed_and_idle(calls: &[Call]) -> bool {
    let closes = |c: &Call| c.verb() == "task" && (c.has("done") || c.has("error") || c.has("cancelled"));
    calls.iter().position(closes).is_some_and(|i| calls[i..].iter().any(|c| c.verb() == "state" && c.has("idle")))
}

/// Runs `nk serve` against the world until its task is closed, stops it with Ctrl-C, checks
/// it stopped cleanly and returns what it logged on stderr.
fn serve_until_closed(world: &World, config: &Path) -> String {
    let stderr_file = world.path().join("serve-stderr.txt");
    let fake = claude_triage();
    let mut child = Kept(
        world
            .command("claude-all", &[("NK_CLAUDE_BIN", fake.to_str().unwrap()), ("NK_TEST_SEEN", world.seen_dir().to_str().unwrap())])
            .args(["serve", "--config", config.to_str().unwrap()])
            .stderr(fs::File::create(&stderr_file).unwrap())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while !closed_and_idle(&world.nika_calls()) {
        assert!(
            started.elapsed() < Duration::from_secs(90),
            "the task was never closed; calls: {:#?}\nstderr:\n{}",
            world.nika_calls(),
            fs::read_to_string(&stderr_file).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    interrupt(&child);
    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    let log = fs::read_to_string(&stderr_file).unwrap_or_default();
    assert_eq!(status.code(), Some(0), "a Ctrl-C is a clean stop; stderr:\n{log}");
    log
}

fn start() {
    // Write the fake before anything starts a process.
    let _ = claude_triage();
}

// --------------------------------------------------------------------------- chat

#[test]
fn a_greeting_is_answered_by_the_rules_without_calling_any_model_or_starting_anything() {
    start();
    let world = World::new();
    world.nika_with_task("@nk yow", "run\n");
    let log = serve_until_closed(&world, &world.serve_settings(""));

    assert_eq!(world.sends(), ["Hey! Tell me what you want done."]);
    assert_eq!(world.closing(), Some(("done".into(), "Answered in the thread.".into())));
    assert!(world.claude_calls().is_empty(), "the rules decided: no model was started");
    let calls = world.nika_calls();
    assert!(!calls.iter().any(|c| c.verb() == "ask"), "no question was asked");
    assert!(!calls.iter().any(|c| c.verb() == "state" && c.has("working")), "the agent was never set to working");
    assert!(world.run_ids().is_empty(), "no run was started");
    assert!(log.contains("serve: task_1 is chat, by the rules in "), "{log}");
}

#[test]
fn a_chat_the_model_recognises_is_answered_with_the_models_reply_after_one_quick_call() {
    start();
    let world = World::new();
    world.nika_with_task("@nk how are you doing today my friend", "run\n");
    let log = serve_until_closed(&world, &world.serve_settings(""));

    assert_eq!(world.sends(), ["Doing well, thanks for asking!"]);
    assert_eq!(world.closing(), Some(("done".into(), "Answered in the thread.".into())));
    let claude = world.claude_calls();
    assert_eq!(claude.len(), 1, "{claude:?}");
    assert_eq!((claude[0].0.as_str(), claude[0].1.as_str()), ("triage", "claude-haiku-5-5"), "the quick tier");
    assert!(world.run_ids().is_empty());
    assert!(log.contains("serve: task_1 is chat, by the model in "), "{log}");
}

// ----------------------------------------------------------------------- question

#[test]
fn a_question_is_answered_in_the_thread_by_one_read_only_work_tier_run_in_the_channels_repo() {
    start();
    let world = World::new();
    world.nika_with_task("@nk what does the cache do?", "run\n");
    let log = serve_until_closed(&world, &world.serve_settings(""));

    assert_eq!(world.sends(), ["The cache holds parsed pages."]);
    assert_eq!(world.closing(), Some(("done".into(), "Answered in the thread.".into())));
    let claude = world.claude_calls();
    assert_eq!(claude.iter().map(|(k, m, _)| (k.as_str(), m.as_str())).collect::<Vec<_>>(), [("triage", "claude-haiku-5-5"), ("answer", "claude-sonnet-5-5")], "{claude:?}");
    assert_eq!(PathBuf::from(&claude[1].2), world.repo().canonicalize().unwrap(), "the answer was worked out in the channel's repo");
    let prompt = fs::read_to_string(world.seen_dir().join("answer-prompt.txt")).unwrap();
    assert!(prompt.contains("what does the cache do?") && prompt.contains("change nothing"), "{prompt}");
    let calls = world.nika_calls();
    assert!(!calls.iter().any(|c| c.verb() == "ask"), "a question needs no approval");
    assert!(calls.iter().any(|c| c.verb() == "state" && c.has("working") && c.has("answering")), "the agent shows it is answering");
    assert!(world.run_ids().is_empty(), "no plan and no run");
    assert!(log.contains("serve: task_1 is question, by the model in "), "{log}");
}

#[test]
fn ask_forces_a_question_with_no_triage_call_at_all() {
    start();
    let world = World::new();
    world.nika_with_task("@nk ask: tell me about the build", "run\n");
    let log = serve_until_closed(&world, &world.serve_settings(""));
    assert_eq!(world.kinds(), ["answer"], "no triage call");
    assert_eq!(world.sends(), ["The cache holds parsed pages."]);
    assert!(log.contains("serve: task_1 is a question, as asked with ask:"), "{log}");
}

// --------------------------------------------------------------------------- work

#[test]
fn small_work_is_planned_on_the_work_tier_and_large_work_on_the_think_tier() {
    start();
    for (request, plan_model, size) in [("Create built.txt", "claude-sonnet-5-5", "small"), ("rewrite everything in the repo", "claude-opus-5-5", "large")] {
        let world = World::new();
        // `stop` at the approval: this test is about which tier plans, not about the run.
        world.nika_with_task(request, "stop\n");
        let log = serve_until_closed(&world, &world.serve_settings(""));
        let claude = world.claude_calls();
        assert_eq!(claude.iter().map(|(k, m, _)| (k.as_str(), m.as_str())).collect::<Vec<_>>(), [("triage", "claude-haiku-5-5"), ("plan", plan_model)], "{request}: {claude:?}");
        assert!(world.sends()[0].contains("PHASE: build | OBJECTIVE: Create built.txt in the repo root"), "{:?}", world.sends());
        assert_eq!(world.closing().map(|(state, _)| state), Some("cancelled".into()), "stop ends the task and nothing runs");
        assert!(world.run_ids().is_empty());
        assert!(log.contains(&format!("serve: task_1 is work ({size}), by the model in ")), "{log}");
    }
}

#[test]
fn do_is_work_with_no_triage_call_and_is_planned_on_the_think_tier_as_before() {
    start();
    let world = World::new();
    world.nika_with_task("@nk do: yow", "stop\n");
    let log = serve_until_closed(&world, &world.serve_settings(""));
    let claude = world.claude_calls();
    assert_eq!(claude.iter().map(|(k, m, _)| (k.as_str(), m.as_str())).collect::<Vec<_>>(), [("plan", "claude-opus-5-5")], "{claude:?}");
    assert!(log.contains("serve: task_1 is work, as asked with do: or plan:"), "{log}");
}

#[test]
fn with_triage_off_a_greeting_is_planned_like_any_other_message() {
    start();
    let world = World::new();
    world.nika_with_task("@nk yow", "stop\n");
    let log = serve_until_closed(&world, &world.serve_settings(r#""triage": "off","#));
    assert_eq!(world.kinds(), ["plan"], "no triage and no answer, only a plan");
    assert!(world.sends()[0].contains("PHASE: build"), "{:?}", world.sends());
    assert!(!log.contains(" is chat") && !log.contains(" is work"), "no triage line: {log}");
}

// ------------------------------------------------------------- a request made inside a thread

/// The thread of the task's channel: joan asked for an app, the agent finished it, joan said something
/// with no mention, and then asked with one (`m_ask`, the message that made the task).
const THREAD: &str = r#"{"root":{"id":"msg_root","author_id":"mem_joan","text":"@nk create the todo app, rust, web","deleted":false},
    "replies":[{"id":"m2","author_id":"mem_nk","text":"Run accepted. Branch nk/run_7 in /work/todo","deleted":false},
               {"id":"m3","author_id":"mem_joan","text":"where is the link to test","deleted":false},
               {"id":"m_ask","author_id":"mem_joan","text":"@nk run it","deleted":false}],"task":null}"#;

impl World {
    /// The fake Nanika with one task from joan that was asked inside a thread: the asking message is a reply.
    fn nika_with_reply(&self, request: &str, answers: &str) {
        self.nika_with_task(request, answers);
        let task = serde_json::json!([{
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "m_ask",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "The title", "request": request,
            "state": "created", "created_at": 1, "updated_at": 1, "result": null
        }]);
        self.write("crew-fake/tasks.json", &task.to_string());
        self.write("crew-fake/thread.json", THREAD);
    }

    fn plan_prompt(&self) -> String {
        fs::read_to_string(self.seen_dir().join("plan-prompt.txt")).unwrap_or_default()
    }
}

#[test]
fn a_mention_inside_a_thread_starts_the_planners_worker_with_a_prompt_that_holds_the_earlier_messages() {
    start();
    let world = World::new();
    world.nika_with_reply("@nk run it", "stop\n");
    serve_until_closed(&world, &world.serve_settings(""));
    let prompt = world.plan_prompt();
    assert!(
        prompt.contains(
            "Earlier messages in this thread, oldest first:\n- joan: @nk create the todo app, rust, web\n- nk: Run accepted. Branch nk/run_7 in /work/todo\n- joan: where is the link to test\n"
        ),
        "{prompt}"
    );
    assert!(prompt.contains("an earlier run in this thread said where its work is (a folder, a branch, a run), use that"), "{prompt}");
    assert!(prompt.contains("run it"), "the request itself is there: {prompt}");
    assert!(!prompt.contains("posted later"), "only what came before the asking message");
    assert_eq!(world.kinds(), ["triage", "plan"]);
    let thread_calls = world.nika_calls().iter().filter(|c| c.verb() == "thread").count();
    assert_eq!(thread_calls, 1, "read once for the sorting and the planner");
}

#[test]
fn a_request_that_starts_a_thread_is_planned_from_a_prompt_with_no_thread_in_it() {
    start();
    let world = World::new();
    world.nika_with_task("Create built.txt", "stop\n");
    serve_until_closed(&world, &world.serve_settings(""));
    let prompt = world.plan_prompt();
    assert!(prompt.contains("Create built.txt") && !prompt.contains("Earlier messages in this thread") && !prompt.contains("Earlier in this thread"), "{prompt}");
    assert!(!world.nika_calls().iter().any(|c| c.verb() == "thread"), "a new thread has nothing before it");
}

#[test]
fn a_mention_that_only_points_is_planned_from_the_askers_own_words_above_it() {
    start();
    let world = World::new();
    world.nika_with_reply("@nk ^", "stop\n");
    // The asking message is the last one, and the words it points at have no mention.
    world.write(
        "crew-fake/thread.json",
        r#"{"root":{"id":"msg_root","author_id":"mem_joan","text":"@nk create the todo app, rust, web","deleted":false},
            "replies":[{"id":"m2","author_id":"mem_nk","text":"Run accepted. Branch nk/run_7 in /work/todo","deleted":false},
                       {"id":"m3","author_id":"mem_joan","text":"where is the link to test","deleted":false},
                       {"id":"m_ask","author_id":"mem_joan","text":"@nk ^","deleted":false}],"task":null}"#,
    );
    serve_until_closed(&world, &world.serve_settings(""));
    let prompt = world.plan_prompt();
    let goal = prompt.split("## The goal, in the person's words\n\n").nth(1).and_then(|rest| rest.split("\n\n").next()).unwrap_or_default();
    assert_eq!(goal, "where is the link to test", "{prompt}");
    assert!(prompt.contains("- nk: Run accepted. Branch nk/run_7 in /work/todo\n- joan: where is the link to test\n"), "{prompt}");
}

// ---------------------------------------------------------------------- serve check

#[test]
fn serve_check_says_whether_triage_is_on() {
    let world = World::new();
    world.nika_with_task("x", "run\n");
    let on = world.nk(&["serve", "check", "--config", world.serve_settings("").to_str().unwrap()]);
    assert_eq!(on.code, 0, "{}", on.stderr);
    assert!(on.stdout.contains("triage:       on; a greeting is answered at once, a question is answered without a plan, only work is planned"), "{}", on.stdout);
    let off = world.nk(&["serve", "check", "--config", world.serve_settings(r#""triage": "off","#).to_str().unwrap()]);
    assert_eq!(off.code, 0, "{}", off.stderr);
    assert!(off.stdout.contains("triage:       off; every message is planned as work"), "{}", off.stdout);
    let bad = world.nk(&["serve", "check", "--config", world.serve_settings(r#""triage": "sometimes","#).to_str().unwrap()]);
    assert_eq!(bad.code, 2, "{}", bad.stderr);
    assert!(bad.stderr.contains("\"triage\" must be on or off, not `sometimes`"), "{}", bad.stderr);
}
