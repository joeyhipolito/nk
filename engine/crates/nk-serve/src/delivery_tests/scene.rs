//! The harness for the delivery tests.
//!
//! The fake `nika` keeps each task's state in a file (`state-<task>`) and lists a task only
//! while it is open, answers `ask --wait` from a file (the plan question) and `ask` without
//! `--wait` (the delivery question) with a pending question numbered `apr_d1`, `apr_d2`, ...
//! A test answers a delivery question by writing `approvals.json`, which `nika approvals`
//! prints.
//!
//! The fake writes each call to `calls.log` in one step, and the reader looks only at records
//! that are whole, so a test never sees half of a call. `drive` stops the loop on every way out,
//! a panic of the test's own check included.

use crate::state::StateFile;
use crate::{DeliverSettings, ServeConfig, serve};
use nk_core::{
    CancelToken, Event, EventKind, FailReason, MissionRunner, MissionSpec, Outcome, PhaseKind, PhaseOutcome, PhaseSpec, Reporter, RunId,
    RunOutcome, RunSummary,
};
use nk_plan::Plan;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
# One write per call: the record is built first and appended in one step, so a reader that looks
# while the loop and its other threads call `nika` never sees half of one.
rec=$({ for a in "$@"; do printf '%s\037' "$a"; done; printf 'ENV=x\036'; }); printf '%s' "$rec" >> "$dir/calls.log"
case "$1" in
  tasks)
    out=""
    for f in "$dir"/task_*.json; do
      [ -e "$f" ] || continue
      id=$(basename "$f" .json)
      st=$(cat "$dir/state-$id" 2>/dev/null || echo created)
      case "$st" in done|error|cancelled) continue ;; esac
      item=$(sed "s/__STATE__/$st/" "$f")
      out="${out:+$out,}$item"
    done
    echo "[$out]" ;;
  members) cat "$dir/members.json" ;;
  channels) echo '[]' ;;
  task) if [ "$3" = "--state" ]; then echo "$4" > "$dir/state-$2"; fi; echo '{}' ;;
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  ask)
    wait=no
    for a in "$@"; do [ "$a" = "--wait" ] && wait=yes; done
    plan=no
    case "$2" in "Run this plan?"|"Run the plan for "*) plan=yes ;; esac
    if [ "$wait" = yes ] || [ "$plan" = yes ]; then
      echo apr_plan >&2
      line=$(head -n 1 "$dir/answers" 2>/dev/null)
      if [ -z "$line" ]; then
        echo $$ > "$dir/pid"
        # The plan's question is put and stays open; one from inside a run is waited for.
        if [ "$plan" = yes ]; then echo '{"id":"apr_plan","status":"pending","answer":null,"answered_by":null}'; exit 0; fi
        exec sleep 30
      fi
      tail -n +2 "$dir/answers" > "$dir/answers.rest"; mv "$dir/answers.rest" "$dir/answers"
      printf '{"id":"apr_plan","status":"answered","answer":"%s","answered_by":"mem_joan"}\n' "$line"
    else
      # A nika that refuses the run a question names (not found, not this agent's).
      if [ -f "$dir/refuse-run" ]; then
        for a in "$@"; do [ "$a" = "--run" ] && { echo 'crew: not found: no such run' >&2; exit 1; }; done
      fi
      if [ -f "$dir/ask-fails" ]; then
        n=$(cat "$dir/ask-fails")
        if [ "$n" -gt 0 ]; then echo $((n-1)) > "$dir/ask-fails"; echo "crew is down" >&2; exit 1; fi
      fi
      n=$(cat "$dir/dn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/dn"
      echo "apr_d$n" >&2
      echo "{\"id\":\"apr_d$n\",\"status\":\"pending\",\"answer\":null,\"answered_by\":null}"
    fi ;;
  help) cat "$dir/help.txt" 2>/dev/null ;;
  approvals) if [ "$2" = withdraw ]; then echo '{}'; else cat "$dir/approvals.json" 2>/dev/null || echo '[]'; fi ;;
  run)
    case "$2" in
      append) cat >> "$dir/appended.log" ;;
      delivered)
        if [ -f "$dir/old-crew" ]; then echo 'crew: unknown run command "delivered"; use create, append, show or events' >&2; exit 1; fi ;;
    esac
    echo '{}' ;;
  *) echo '{}' ;;
esac
"#;

const FAKE_GH: &str = "#!/bin/sh\n\
    printf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/gh-calls.txt\"\n\
    case \"$1\" in\n\
      --version) echo 'gh version 0.0.0 (fake)' ;;\n\
      pr) cat > /dev/null\n\
          echo 'https://example.test/acme/widgets/pull/7' ;;\n\
    esac\n";

pub(crate) const PR_URL: &str = "https://example.test/acme/widgets/pull/7";
pub(crate) const RUN: &str = "run_fake1";

/// One recorded call of the fake `nika`.
#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub args: Vec<String>,
}

impl Call {
    pub fn verb(&self) -> &str {
        self.args.first().map_or("", String::as_str)
    }
    pub fn has(&self, word: &str) -> bool {
        self.args.iter().any(|a| a == word)
    }
    pub fn after(&self, flag: &str) -> Option<&str> {
        self.args.iter().position(|a| a == flag).and_then(|i| self.args.get(i + 1)).map(String::as_str)
    }
    pub fn closes_task(&self) -> bool {
        self.verb() == "task" && matches!(self.after("--state"), Some("done" | "error" | "cancelled"))
    }
}

/// The delivery questions asked so far: `ask` without `--wait` and not the plan's question (which is
/// put without waiting too).
pub(crate) fn delivery_asks(calls: &[Call]) -> Vec<&Call> {
    calls.iter().filter(|c| c.verb() == "ask" && !c.has("--wait") && c.args.get(1).is_some_and(|title| !crate::server::names::is_plan_title(title))).collect()
}

pub(crate) fn closed(calls: &[Call]) -> bool {
    calls.iter().any(Call::closes_task)
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub(crate) fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn plan(text: &str) -> Plan {
    let spec = MissionSpec { title: "Add the greeting".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    Plan { spec, text: text.into(), tries: 1, usage: nk_core::Usage::default(), concerns: vec![] }
}

/// What a driven loop left behind.
pub(crate) struct Driven {
    pub result: Outcome<()>,
    pub log: Vec<String>,
}

/// Cancels the loop when it is dropped, so the loop stops on every way out of the block that
/// drives it, a panic included. A scope waits for its threads, so a loop left running would hold
/// the test up for ever.
struct StopLoop<'a>(&'a CancelToken);

impl Drop for StopLoop<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The scene: a fake `nika`, a real repository holding a run's branch, and the run's log.
pub(crate) struct Scene {
    dir: TempDir,
    pub repo: PathBuf,
    pub run_dir: PathBuf,
    pub base: String,
    pub tip: String,
    pub plans: AtomicU32,
    pub runs: Arc<AtomicU32>,
    outcome: Mutex<RunOutcome>,
    /// When set, building the runner fails with this message.
    runner_fails: Mutex<Option<String>>,
}

impl Scene {
    pub fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        script(&root.join("crew"), &crate::fakenika::script(SCRIPT));
        crate::fakenika::ready(&root.join("crew"));
        let repo = root.join("real");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Test Person"]);
        git(&repo, &["config", "user.email", "test@example.test"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        std::fs::write(repo.join("b.txt"), "base\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["checkout", "-q", "-b", &format!("nk/{RUN}")]);
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        std::fs::write(repo.join("c.txt"), "new\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "build step 1"]);
        std::fs::write(repo.join("b.txt"), "base\nmore\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "build step 2"]);
        let tip = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["checkout", "-q", "main"]);
        let run_dir = root.join("runs").join(RUN);
        std::fs::create_dir_all(&run_dir).unwrap();
        let scene = Self {
            dir,
            repo,
            run_dir,
            base,
            tip,
            plans: AtomicU32::new(0),
            runs: Arc::new(AtomicU32::new(0)),
            outcome: Mutex::new(RunOutcome::Accepted),
            runner_fails: Mutex::new(None),
        };
        scene.set(
            "members.json",
            r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"},{"id":"mem_ana","username":"ana","owner_id":null}]"#,
        );
        scene.add_task("task_1", "msg_root");
        scene.set("answers", "run\n");
        scene.write_log(true, &RunOutcome::Accepted);
        scene
    }

    pub fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    pub fn set(&self, file: &str, contents: &str) {
        std::fs::write(self.root().join(file), contents).unwrap();
    }

    pub fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.root().join(file)).unwrap_or_default()
    }

    pub fn add_task(&self, id: &str, thread: &str) {
        let task = serde_json::json!({
            "id": id, "channel_id": "chan_1", "thread_root": thread, "source_message_id": thread,
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Add the greeting",
            "request": format!("Add the greeting repo:{}", self.repo.display()),
            "state": "__STATE__", "created_at": 1, "updated_at": 1, "result": null
        });
        self.set(&format!("{id}.json"), &task.to_string());
    }

    /// Writes the run's `events.jsonl`: a run in the real repository, with or without a
    /// recorded change, ending in `outcome`. The log is what the engine writes: the run's place
    /// (it lands on `main`, which stood at the base commit) right before the workspace is
    /// announced. A delivery that names no branch takes the one the place wrote down.
    pub fn write_log(&self, with_change: bool, outcome: &RunOutcome) {
        let build = PhaseSpec {
            id: "build".into(),
            kind: PhaseKind::Work,
            objective: "Add a greeting".into(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![],
            max_attempts: None,
            timeout_secs: None,
        };
        let spec = MissionSpec {
            title: "Add the greeting".into(),
            repo: Some(self.repo.clone()),
            base: Some("main".into()),
            allow_unchecked: true,
            phases: vec![build],
        };
        let mut kinds: Vec<(Option<&str>, EventKind)> = vec![
            (None, EventKind::RunStarted { title: "Add the greeting".into(), repo: Some(self.repo.clone()), phases: vec!["build".into()], spec, effort_recorded: false }),
            (
                None,
                EventKind::PlaceRecorded {
                    repository: None,
                    machine: None,
                    base_ref: Some("main".into()),
                    target: Some("main".into()),
                    target_commit: Some(self.base.clone()),
                },
            ),
            (
                None,
                EventKind::WorkspaceReady { path: self.root().join("worktrees").join(RUN), branch: format!("nk/{RUN}"), base_commit: self.base.clone() },
            ),
            (Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work }),
        ];
        if with_change {
            kinds.push((Some("build"), EventKind::ChangeRecorded { commit: self.tip.clone(), files_changed: 3, insertions: 3, deletions: 1 }));
        }
        let phase_outcome = match outcome {
            RunOutcome::Accepted => PhaseOutcome::Passed,
            _ => PhaseOutcome::Failed { why: FailReason::CheckFailed { check: "tests".into() } },
        };
        kinds.push((Some("build"), EventKind::PhaseFinished { outcome: phase_outcome }));
        kinds.push((None, EventKind::RunFinished { outcome: outcome.clone() }));
        let lines: Vec<String> = kinds
            .into_iter()
            .enumerate()
            .map(|(i, (phase, kind))| {
                serde_json::to_string(&Event { seq: i as u64 + 1, at_ms: 1_000 + i as u64, run: RUN.into(), phase: phase.map(Into::into), attempt: None, kind })
                    .unwrap()
            })
            .collect();
        std::fs::write(self.run_dir.join("events.jsonl"), format!("{}\n", lines.join("\n"))).unwrap();
        *self.outcome.lock().unwrap() = outcome.clone();
    }

    pub fn log_path(&self) -> PathBuf {
        self.run_dir.join("events.jsonl")
    }

    /// A bare repository as `origin`, holding `main`.
    pub fn add_remote(&self) -> PathBuf {
        let bare = self.root().join("remote.git");
        std::fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&self.repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&self.repo, &["push", "-q", "origin", "main"]);
        git(&self.repo, &["remote", "set-head", "origin", "main"]);
        bare
    }

    pub fn add_gh(&self) {
        script(&self.root().join("gh"), FAKE_GH);
        // The fake gh logs every call it gets, so it is not probed by running it: the loop's own start of it is let wait for the file to be free.
        crate::fakenika::wait_until_free(&self.root().join("gh"));
    }

    pub fn gh_calls(&self) -> Vec<String> {
        self.read("gh-calls.txt").lines().map(str::to_string).collect()
    }

    pub fn config(&self) -> ServeConfig {
        let mut config = ServeConfig::new(self.root().join("crew"), "nk", self.root().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 5;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        config.delivery = DeliverSettings {
            gh: self.root().join("gh"),
            timeout: crate::fakenika::LONG,
            env: vec![("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()), ("GIT_CONFIG_NOSYSTEM".into(), "1".into())],
            ..DeliverSettings::default()
        };
        config
    }

    pub fn state(&self) -> StateFile {
        StateFile::open(&self.root().join("serve-state.json")).unwrap()
    }

    /// Writes what `nika approvals` prints: `(id, status, answer, answered_by)`.
    pub fn set_approvals(&self, rows: &[(&str, &str, &str, &str)]) {
        let list: Vec<serde_json::Value> = rows
            .iter()
            .map(|(id, status, answer, by)| {
                serde_json::json!({
                    "id": id, "status": status,
                    "answer": if answer.is_empty() { serde_json::Value::Null } else { serde_json::json!(answer) },
                    "answered_by": if by.is_empty() { serde_json::Value::Null } else { serde_json::json!(by) }
                })
            })
            .collect();
        self.set("approvals.json", &serde_json::Value::Array(list).to_string());
    }

    /// Every whole call so far. A record whose end has not been written yet (the file does not
    /// end with the record separator) is left out, and so is one that has no words.
    pub fn calls(&self) -> Vec<Call> {
        let raw = crate::fakenika::raw_calls(&self.root());
        raw.rsplit_once('\x1e')
            .map_or("", |(whole, _)| whole)
            .split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut parts: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                parts.pop();
                Call { args: parts }
            })
            .collect()
    }

    pub fn sends(&self) -> Vec<String> {
        self.calls().iter().filter(|c| c.verb() == "send").filter_map(|c| c.args.get(2).cloned()).collect()
    }

    /// The `--result` of the last call that closed a task.
    pub fn result(&self) -> String {
        self.calls().iter().rev().find(|c| c.closes_task()).and_then(|c| c.after("--result").map(str::to_string)).unwrap_or_default()
    }

    pub fn patches(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.run_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "patch"))
            .collect()
    }

    pub fn main_commits_since_base(&self) -> String {
        git(&self.repo, &["rev-list", "--count", &format!("{}..main", self.base)])
    }

    /// From now on, making the runner fails with `message`.
    pub fn fail_runner(&self, message: &str) {
        *self.runner_fails.lock().unwrap() = Some(message.to_string());
    }

    fn build_runner(&self, reporter: Arc<dyn Reporter>) -> Outcome<Arc<dyn MissionRunner>> {
        if let Some(message) = self.runner_fails.lock().unwrap().clone() {
            return Err(nk_core::Fault::internal(message));
        }
        Ok(Arc::new(FakeRunner { reporter, runs: Arc::clone(&self.runs), outcome: self.outcome.lock().unwrap().clone(), log: self.log_path() }))
    }

    /// Runs the loop on a thread until `done` says so (or 30 seconds pass), then stops it.
    /// `done` is looked at every 10 ms with the calls so far and may write files. The loop is
    /// stopped however this block ends: when `done` is true, when the time is up, or when
    /// `done` panics.
    pub fn drive(&self, config: &ServeConfig, done: impl Fn(&Scene, &[Call]) -> bool) -> Driven {
        let cancel = CancelToken::new();
        let log = Mutex::new(Vec::<String>::new());
        let result = std::thread::scope(|scope| {
            let _stop = StopLoop(&cancel);
            let handle = scope.spawn(|| {
                serve(
                    config,
                    &|_request, _cancel| {
                        self.plans.fetch_add(1, Ordering::SeqCst);
                        Ok(plan("PHASE: build | OBJECTIVE: x"))
                    },
                    &|reporter, _gate| self.build_runner(reporter),
                    &|line| log.lock().unwrap().push(line.to_string()),
                    &cancel,
                )
            });
            let started = Instant::now();
            while !done(self, &self.calls()) {
                if started.elapsed() > crate::fakenika::LONG {
                    cancel.cancel();
                    let _ = handle.join();
                    panic!("the loop did not reach the expected point. calls: {:#?}\nlog: {:#?}", self.calls(), log.lock().unwrap());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.cancel();
            handle.join().unwrap()
        });
        Driven { result, log: log.into_inner().unwrap() }
    }

    /// Drives the loop until the first delivery question is asked and its choices are posted
    /// in the thread (which the loop does just after the question exists), then stops it.
    pub fn until_asked(&self, config: &ServeConfig) -> Driven {
        self.drive(config, |scene, calls| !delivery_asks(calls).is_empty() && !scene.waiting_posts().is_empty())
    }

    /// Drives the loop until a task is closed. `answer` is called with the number of delivery
    /// questions asked so far, and writes the answers.
    pub fn until_closed(&self, config: &ServeConfig, answer: impl Fn(&Scene, usize)) -> Driven {
        self.drive(config, |scene, calls| {
            answer(scene, delivery_asks(calls).len());
            closed(calls)
        })
    }

    /// The text of each delivery question as it was put: the card's detail (the card is
    /// the only place the offer is said).
    pub fn card_details(&self) -> Vec<String> {
        delivery_asks(&self.calls()).iter().filter_map(|c| c.after("--detail").map(str::to_string)).collect()
    }

    /// The short lines the loop said in the thread about a delivery question ("Waiting for ...").
    pub fn waiting_posts(&self) -> Vec<String> {
        self.sends().into_iter().filter(|s| s.starts_with("Waiting for ")).collect()
    }

    /// Replaces the run's branch with one that holds one commit for each set of files, from the base
    /// commit, goes back to `main`, and writes the run's log again so that it names the new tip.
    pub fn rebuild_branch(&mut self, commits: &[&[(&str, &str)]]) {
        git(&self.repo, &["checkout", "-q", "-B", &format!("nk/{RUN}"), &self.base]);
        for (n, files) in commits.iter().enumerate() {
            for (path, text) in *files {
                std::fs::write(self.repo.join(path), text).unwrap();
            }
            git(&self.repo, &["add", "-A"]);
            git(&self.repo, &["commit", "-q", "-m", &format!("build step {}", n + 1)]);
        }
        self.tip = git(&self.repo, &["rev-parse", "HEAD"]);
        git(&self.repo, &["checkout", "-q", "main"]);
        self.write_log(true, &RunOutcome::Accepted);
    }
}

/// What the fake runner does: reports a start and an end and returns the summary.
struct FakeRunner {
    reporter: Arc<dyn Reporter>,
    runs: Arc<AtomicU32>,
    outcome: RunOutcome,
    log: PathBuf,
}

impl MissionRunner for FakeRunner {
    fn run(&self, spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let run = RunId::from(RUN);
        let event = |seq: u64, kind: EventKind| Event { seq, at_ms: 1_000 * seq, run: run.clone(), phase: None, attempt: None, kind };
        self.reporter.on_event(&event(
            1,
            EventKind::RunStarted { title: spec.title.clone(), repo: spec.repo.clone(), phases: vec!["build".into()], spec: spec.clone(), effort_recorded: false },
        ));
        self.reporter.on_event(&event(2, EventKind::RunFinished { outcome: self.outcome.clone() }));
        Ok(RunSummary { run, outcome: self.outcome.clone(), duration_ms: 4_000, cost_usd: Some(0.5), attempts: 1, log_path: self.log.clone() })
    }
}
