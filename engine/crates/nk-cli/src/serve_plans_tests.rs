//! The plan question holds nothing up, with the real engine. The loop (`nk_serve::serve`), the
//! real wiring (`wire_with`, `resume_run`), a real git repository and a scripted `claude` all run in this
//! one process; nothing is faked but the agent program, the planner's words and Nanika itself (a `nika`
//! script that keeps every question as a file). The fakes of `nk-serve`'s own tests (a runner that is not
//! the engine) cannot show what happens to a run's log, its workspace or its slot when a question is left
//! open beside a run: that is what this is for.
//!
//! Two requests: the first is left unanswered, the second is answered. The second runs to its end while the
//! first's question is still open; then the first is answered and runs.

use crate::args::AskMode;
use crate::places::Places;
use crate::sandbox::SandboxSettings;
use crate::serve::resume_run;
use crate::wiring::{Extras, RoomUse, SinkSlot, WireOptions, wire_with};
use nk_core::{CancelToken, CheckSpec, HumanGate, MissionRunner, MissionSpec, Outcome, PhaseId, PhaseKind, PhaseSpec, Reporter, Runtime, Usage};
use nk_engine::Baseline;
use nk_plan::Plan;
use nk_serve::{DeliverSetting, HistoryFn, PlanAsk, ServeConfig, serve};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CLAUDE: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
# A test that wants a slow agent makes this file; the agent waits while it is there.
dir="$(dirname "$0")"
while [ -f "$dir/hold-claude" ]; do sleep 0.1; done
echo "built" >> built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
"##;

/// A `nika` that keeps each question the loop puts as a file (`q-N.json`) and lists them as Nanika does. A
/// person's answer is a file the test rewrites.
const NIKA: &str = r##"#!/bin/sh
dir="$(dirname "$0")"
rec=$({ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; }); printf '%s' "$rec" >> "$dir/calls.log"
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
  state) echo '{}' ;;
  ask)
    n=$(cat "$dir/qn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/qn"
    thread=""; prev=""
    for a in "$@"; do [ "$prev" = "--thread" ] && thread="$a"; prev="$a"; done
    # A title can have quotation marks in it (the question puts the name of the work in them): they are escaped for the JSON.
    title=$(printf '%s' "$2" | sed 's/\\/\\\\/g; s/"/\\"/g')
    printf '{"id":"apr_%s","status":"pending","title":"%s","thread_root":"%s","answer":null,"answered_by":null}\n' "$n" "$title" "$thread" > "$dir/.q.tmp"
    mv "$dir/.q.tmp" "$dir/q-$n.json"
    echo "apr_$n" >&2
    cat "$dir/q-$n.json" ;;
  approvals)
    case "$2" in
      withdraw) echo '{}' ;;
      --id) n="${3#apr_}"; cat "$dir/q-$n.json" 2>/dev/null || echo '[]' ;;
      *)
        out=""
        for f in "$dir"/q-*.json; do
          [ -e "$f" ] || continue
          item=$(cat "$f")
          out="${out:+$out,}$item"
        done
        echo "[$out]" ;;
    esac ;;
  run)
    case "$2" in
      append) cat > /dev/null; echo '{}' ;;
      # What `nika run control --json` answers: a test writes control.json to hold managed work.
      control) cat "$dir/control.json" 2>/dev/null || echo '{}' ;;
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"##;

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git").current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

struct Scene {
    dir: tempfile::TempDir,
    places: Places,
    options: WireOptions,
    /// How often the loop reads the hold and the stops (`ServeConfig::control_poll`): the loop's own default when `None`.
    control_poll: Option<Duration>,
    /// `ServeConfig::rests_ahead`: the loop's own default when `None`.
    rests_ahead: Option<usize>,
}

impl Scene {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for sub in ["runs", "worktrees", "personas", "repo", "crew-dir"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        git(&root.join("repo"), &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("repo/README.md"), "hello\n").unwrap();
        git(&root.join("repo"), &["add", "-A"]);
        git(&root.join("repo"), &["commit", "-q", "-m", "first"]);
        let claude = root.join("claude");
        std::fs::write(&claude, CLAUDE).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let nika = root.join("crew-dir/crew");
        std::fs::write(&nika, NIKA).unwrap();
        std::fs::set_permissions(&nika, std::fs::Permissions::from_mode(0o755)).unwrap();
        let scene = Self {
            places: Places {
                runs_dir: root.join("runs"),
                worktrees_dir: root.join("worktrees"),
                personas_dir: root.join("personas"),
                skills_dirs: vec![],
                prices_file: None,
                claude_bin: claude,
                codex_bin: root.join("no-codex-here"),
                nika_bin: nika,
                git_bin: PathBuf::from("git"),
                gh_bin: PathBuf::from("gh"),
            },
            options: WireOptions {
                runtime: Some(Runtime::Claude),
                ask: AskMode::None,
                nika_channel: None,
                budget_cents: None,
                sandbox: SandboxSettings { on: false, baseline: Baseline::Off, ..SandboxSettings::default() },
                quiet: true,
                verbose: false,
            },
            control_poll: None,
            rests_ahead: None,
            dir,
        };
        scene.set("members.json", MEMBERS);
        for n in 1..=2 {
            let task = serde_json::json!({
                "id": format!("task_{n}"), "channel_id": "chan_1", "thread_root": format!("msg_t{n}"), "source_message_id": format!("msg_t{n}"),
                "requested_by": "mem_joan", "assignee": "mem_nk", "title": format!("Task {n}"),
                "request": format!("Do {n} repo:{}", scene.dir.path().join("repo").display()),
                "state": "__STATE__", "created_at": n, "updated_at": n, "result": null
            });
            scene.set(&format!("task_{n}.json"), &task.to_string());
        }
        scene
    }

    fn nika_dir(&self) -> PathBuf {
        self.dir.path().join("crew-dir")
    }

    /// Writes a file of the fake `nika`'s folder in one step, so the fake never reads half of it.
    fn set(&self, file: &str, contents: &str) {
        let temporary = self.nika_dir().join(format!(".{file}.tmp"));
        std::fs::write(&temporary, contents).unwrap();
        std::fs::rename(&temporary, self.nika_dir().join(file)).unwrap();
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.nika_dir().join("calls.log")).unwrap_or_default();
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

    fn closed(&self, task: usize) -> Option<String> {
        self.calls().iter().find(|c| c.first().map(String::as_str) == Some("task") && c.get(1).map(String::as_str) == Some(&format!("task_{task}")) && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled"))).map(|c| c[3].clone())
    }

    fn noted(&self, note: &str) -> bool {
        self.calls().iter().any(|c| c.first().map(String::as_str) == Some("state") && c.get(3).map(String::as_str) == Some(note))
    }

    fn answer(&self, n: u32, answer: &str) {
        let path = self.nika_dir().join(format!("q-{n}.json"));
        let mut question: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        question["status"] = "answered".into();
        question["answer"] = answer.into();
        question["answered_by"] = "mem_joan".into();
        question["answered_at"] = (1_000 + u64::from(n)).into();
        self.set(&format!("q-{n}.json"), &question.to_string());
    }

    fn status_of(&self, n: u32) -> String {
        let text = std::fs::read_to_string(self.nika_dir().join(format!("q-{n}.json"))).unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["status"].as_str().unwrap_or_default().to_string()
    }

    /// The logs of the runs the real engine wrote, and whether each ended accepted.
    fn runs_accepted(&self) -> Vec<bool> {
        let mut found = Vec::new();
        for run in std::fs::read_dir(&self.places.runs_dir).unwrap().filter_map(Result::ok) {
            let log = run.path().join("events.jsonl");
            if let Ok(text) = std::fs::read_to_string(&log) {
                found.push(text.contains("run_finished") && text.contains("\"outcome\":\"accepted\""));
            }
        }
        found
    }

    fn phase(id: &str) -> PhaseSpec {
        PhaseSpec {
            id: PhaseId::from(id),
            kind: PhaseKind::Work,
            objective: format!("do {id}"),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![CheckSpec { name: "built".into(), argv: vec!["test".into(), "-f".into(), "built.txt".into()], timeout_secs: 30 }],
            max_attempts: Some(1),
            timeout_secs: Some(60),
        }
    }
}

mod beside;
mod rests;

/// Runs the loop (the real engine behind it) until `until` is true of the scene (or a minute passes), then
/// stops it. Returns the loop's own log.
fn live(scene: &Scene, until: impl Fn(&Scene) -> bool) -> Vec<String> {
    live_with(scene, |_| vec![Scene::phase("one")], until)
}

/// [`live`], with the phases of each plan chosen from the request's words.
fn live_with(scene: &Scene, phases_of: impl Fn(&str) -> Vec<PhaseSpec> + Send + Sync, until: impl Fn(&Scene) -> bool) -> Vec<String> {
    let mut config = ServeConfig::new(scene.places.nika_bin.clone(), "nk", scene.dir.path().join("serve-state.json"));
    config.poll_interval = Duration::from_millis(20);
    config.retry_pause = Duration::from_millis(1);
    config.retries = 3;
    config.command_timeout = Duration::from_secs(20);
    config.upload = false;
    config.deliver = DeliverSetting::Never;
    if let Some(every) = scene.control_poll {
        config.control_poll = every;
    }
    if let Some(ahead) = scene.rests_ahead {
        config.rests_ahead = ahead;
    }
    // The same question `nk serve` asks of the runs folder: has the run a log with an event in it?
    let runs = scene.places.runs_dir.clone();
    config.run_logged = Some(Arc::new(move |run: &str| crate::serve::run_has_log(&runs, run)));
    let cancel = CancelToken::new();
    let slot: SinkSlot = Arc::new(Mutex::new(None));
    // A run that is carried on goes through the same wiring, as `nk serve` does it.
    let (places, options, resume_slot, resume_stop) = (scene.places.clone(), scene.options.clone(), slot.clone(), cancel.clone());
    config.resume = Some(Arc::new(move |run: &str, reporter: Arc<dyn Reporter>, gate: Arc<dyn HumanGate>, history: Arc<HistoryFn>, token: &CancelToken| {
        let extras = Extras { gate: Some(gate), reporters: vec![reporter], slot: Some(resume_slot.clone()), no_upload: true, stop: Some(resume_stop.clone()), room: RoomUse::Off, ..Extras::default() };
        resume_run(&places, &options, extras, run, history.as_ref(), token)
    }));
    let repo = scene.dir.path().join("repo");
    let plan = move |ask: &PlanAsk, _cancel: &CancelToken| -> Outcome<Plan> {
        let spec = MissionSpec { title: format!("mission for {}", ask.goal), repo: Some(repo.clone()), base: Some("main".into()), allow_unchecked: false, phases: phases_of(&ask.goal) };
        Ok(Plan { spec, text: format!("PHASE: one | OBJECTIVE: {}", ask.goal), tries: 1, usage: Usage::default(), concerns: vec![] })
    };
    let (build_places, build_options, build_stop) = (scene.places.clone(), scene.options.clone(), cancel.clone());
    let runner = move |reporter: Arc<dyn Reporter>, gate: Arc<dyn HumanGate>| -> Outcome<Arc<dyn MissionRunner>> {
        let extras = Extras { gate: Some(gate), reporters: vec![reporter], slot: Some(slot.clone()), no_upload: true, stop: Some(build_stop.clone()), room: RoomUse::Off, ..Extras::default() };
        Ok(wire_with(&build_places, &build_options, extras)?.runner)
    };
    let log = Mutex::new(Vec::<String>::new());
    let result = std::thread::scope(|scope| {
        struct Stop<'a>(&'a CancelToken);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _stop = Stop(&cancel);
        let handle = scope.spawn(|| serve(&config, &plan, &runner, &|line| log.lock().unwrap().push(line.to_string()), &cancel));
        let started = Instant::now();
        while !until(scene) {
            if started.elapsed() > Duration::from_secs(60) {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point within a minute.\ncalls: {:#?}\nlog: {:#?}", scene.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        cancel.cancel();
        handle.join().unwrap()
    });
    assert_eq!(result, Ok(()));
    log.into_inner().unwrap()
}

#[test]
fn the_second_request_runs_to_its_end_while_the_first_questions_stays_open_and_then_the_first_is_answered_and_runs() {
    let scene = Scene::new();
    // One loop, in this process, for the whole of it: two requests, both planned and both asked about; the
    // first is never answered here, the second is.
    let answered_second = Mutex::new(false);
    let log = live(&scene, |scene| {
        if scene.noted("2 plans wait for an answer") && !std::mem::replace(&mut *answered_second.lock().unwrap(), true) {
            scene.answer(2, "run");
        }
        scene.closed(2).is_some()
    });

    // The second request ran to its end: accepted by the real engine, its task done.
    assert_eq!(scene.closed(2).as_deref(), Some("done"), "{log:#?}");
    assert_eq!(scene.runs_accepted(), [true], "one run, accepted");
    // The first was planned and asked about first, and its question is still open: nothing was closed, run or
    // asked twice for it.
    assert!(scene.closed(1).is_none(), "the first request is still waiting for its answer");
    assert_eq!(scene.status_of(1), "pending");
    let asks = scene.calls().iter().filter(|c| c.first().map(String::as_str) == Some("ask")).count();
    assert_eq!(asks, 2, "each plan was asked about once");

    // Now the first is answered, in a loop started again over the same state, and it runs.
    scene.answer(1, "run");
    let log = live(&scene, |scene| scene.closed(1).is_some());
    assert_eq!(scene.closed(1).as_deref(), Some("done"), "{log:#?}");
    assert_eq!(scene.runs_accepted(), [true, true], "both runs were accepted by the engine");
    let asks_after = scene.calls().iter().filter(|c| c.first().map(String::as_str) == Some("ask")).count();
    assert_eq!(asks_after, 2, "nobody was asked about a plan again");
}
