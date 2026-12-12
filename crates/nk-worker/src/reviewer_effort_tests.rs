//! A reviewer has a reasoning effort of its own. The worker that runs reviews is made from the writers' configuration
//! with `WorkerConfig::for_reviewers`, so the writers' effort never reaches a reviewer.

use crate::command::invocation;
use crate::confine::Plan;
use crate::{ClaudeWriteSandbox, Effort, WorkerConfig};
use nk_core::{Runtime, Tier, WorkRequest};
use std::time::Duration;

fn request(may_write: bool) -> WorkRequest {
    WorkRequest {
        run: nk_core::RunId::from("run_1"),
        phase: "review".into(),
        attempt: 1,
        workdir: "/work/space".into(),
        prompt: "look".into(),
        runtime: Runtime::Claude,
        model: String::new(),
        tier: Tier::Work,
        timeout: Duration::from_secs(5),
        may_write,
        resume_session: None,
        skills: Vec::new(),
    }
}

fn plain() -> WorkerConfig {
    WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Off, unreadable_paths: Vec::new(), discover_tool_caches: false, ..WorkerConfig::default() }
}

fn args(config: &WorkerConfig, may_write: bool) -> Vec<String> {
    invocation(config, &request(may_write), "sonnet", None, &[], &Plan::default()).args
}

fn effort_in(args: &[String]) -> Option<&str> {
    args.iter().position(|a| a == "--effort").map(|at| args[at + 1].as_str())
}

#[test]
fn with_the_writers_effort_low_and_nothing_else_a_reviewers_arguments_hold_no_effort() {
    let writers = WorkerConfig { claude_effort: Some(Effort::Low), ..plain() };
    let reviewers = writers.for_reviewers(None);
    for may_write in [true, false] {
        assert_eq!(effort_in(&args(&writers, may_write)), Some("low"), "the writers' own are untouched");
        let reviewer = args(&reviewers, may_write);
        assert_eq!(effort_in(&reviewer), None, "{reviewer:?}");
        assert_eq!(reviewer, args(&plain(), may_write), "a reviewer at the default is started as it always was");
    }
}

#[test]
fn with_a_review_effort_a_reviewers_arguments_hold_it_and_a_writers_do_not() {
    let writers = plain();
    let reviewers = writers.for_reviewers(Some(Effort::Medium));
    for may_write in [true, false] {
        assert_eq!(effort_in(&args(&reviewers, may_write)), Some("medium"));
        assert_eq!(effort_in(&args(&writers, may_write)), None, "the writers stay at the default");
    }
}

#[test]
fn the_reviewers_configuration_is_the_writers_in_every_other_way() {
    let writers = WorkerConfig { claude_effort: Some(Effort::High), writable_dirs: vec!["/extra".into()], ..plain() };
    let reviewers = writers.for_reviewers(Some(Effort::Low));
    assert_eq!(reviewers.claude_effort, Some(Effort::Low));
    assert_eq!(reviewers.writable_dirs, writers.writable_dirs);
    assert_eq!(reviewers.claude_program, writers.claude_program);
    // W7: the whole configuration, with only the effort and whose it is put back, is the writers'.
    let back = WorkerConfig { claude_effort: writers.claude_effort, effort_for: writers.effort_for, ..reviewers.clone() };
    assert_eq!(format!("{back:?}"), format!("{writers:?}"));
    assert_eq!((writers.effort_for, reviewers.effort_for), ("writers", "reviewers"));
    assert_eq!(writers.claude_effort, Some(Effort::High), "the writers' configuration is not changed");
}

#[test]
#[allow(clippy::unwrap_used)]
fn the_note_a_codex_attempt_writes_names_whose_effort_it_is_and_each_worker_writes_its_own() {
    use nk_core::{CancelToken, EventSink, Fault, Level, Outcome, PhaseId};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;
    struct Seen(Mutex<Vec<String>>);
    impl EventSink for Seen {
        fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: nk_core::EventKind) -> Outcome<nk_core::Event> {
            if let nk_core::EventKind::Note { level: Level::Info, message } = &kind {
                self.0.lock().map_err(|_| Fault::internal("poisoned"))?.push(message.clone());
            }
            Ok(nk_core::Event { seq: 1, at_ms: 1, run: nk_core::RunId::from("run_a"), phase: phase.cloned(), attempt, kind })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("agent");
    std::fs::write(&program, "#!/bin/sh\ncat > /dev/null\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}'\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let writers = WorkerConfig { claude_effort: Some(Effort::Low), codex_program: program.clone(), claude_program: program, ..plain() };
    let reviewers = writers.for_reviewers(Some(Effort::High));
    let seen = Seen(Mutex::new(Vec::new()));
    for config in [writers, reviewers] {
        let worker = crate::ProcessWorker::new(config);
        let mut req = request(false);
        req.runtime = Runtime::Codex;
        req.workdir = dir.path().to_path_buf();
        let _ = nk_core::Worker::run(&worker, &req, &seen, &CancelToken::new());
    }
    let notes: Vec<String> = seen.0.lock().unwrap().iter().filter(|m| m.contains("effort")).cloned().collect();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].contains("for the writers (low)") && notes[1].contains("for the reviewers (high)"), "{notes:?}");
}
