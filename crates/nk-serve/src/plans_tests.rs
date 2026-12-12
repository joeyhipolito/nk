//! The plan question holds nothing up. A fake `nika` that keeps every question the loop puts
//! (as a file, with its status) and lists them as Nanika does, several tasks at once, a fake planner that
//! counts what it is asked, and a fake runner that notes the order it runs missions in. A person's answer
//! is a file written by the test; nothing here waits for it.

use super::*;
use crate::state::{Carry, Entry, PlanQuestion, SavedPlan, StateFile};
use nk_core::{Event, EventKind, Fault, MissionSpec, RunId, RunOutcome, RunSummary};
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::time::Instant;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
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
  help) cat "$dir/help.txt" 2>/dev/null || echo '{}' ;;
  channels) echo '[]' ;;
  task)
    if [ -f "$dir/task-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
    if [ "$3" = "--state" ]; then echo "$4" > "$dir/state-$2"; fi; echo '{}' ;;
  send)
    if [ -f "$dir/send-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
    n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  state)
    if [ "$2" = blocked ] && [ -f "$dir/state-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
    # What Nanika took: the notes the agent was given while it waited.
    [ "$2" = blocked ] && echo "$4" >> "$dir/state-ok"
    echo '{}' ;;
  mac)
    case "$2" in
      where)
        if [ -f "$dir/where-fail" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        cat "$dir/where.json" ;;
      *) echo '{}' ;;
    esac ;;
  ask)
    if [ -f "$dir/ask-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
    n=$(cat "$dir/qn" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/qn"
    thread=""; prev=""
    for a in "$@"; do [ "$prev" = "--thread" ] && thread="$a"; prev="$a"; done
    # A title now has quotes round the name of the work: written as JSON, as Nanika gives it back.
    title=$(printf '%s' "$2" | sed 's/\\/\\\\/g; s/"/\\"/g')
    printf '{"id":"apr_%s","status":"pending","title":"%s","thread_root":"%s","answer":null,"answered_by":null}\n' "$n" "$title" "$thread" > "$dir/.q.tmp"
    mv "$dir/.q.tmp" "$dir/q-$n.json"
    # The question exists in Nanika, but the answer to `nika ask` never arrives (the loop would have died here).
    if [ -f "$dir/ask-lost" ]; then mv "$dir/ask-lost" "$dir/ask-lost.used"; echo 'crew: cannot reach the server' >&2; exit 1; fi
    echo "apr_$n" >&2
    cat "$dir/q-$n.json" ;;
  approvals)
    case "$2" in
      withdraw)
        if [ -f "$dir/withdraw-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        n="${3#apr_}"
        sed 's/"status":"[a-z]*"/"status":"withdrawn"/' "$dir/q-$n.json" > "$dir/.w.tmp" && mv "$dir/.w.tmp" "$dir/q-$n.json"
        echo '{}' ;;
      --id) n="${3#apr_}"; cat "$dir/q-$n.json" 2>/dev/null || echo '[]' ;;
      *)
        # A hold that arrives while the loop looks in the thread (and the look takes a while).
        if [ -f "$dir/list-flips-hold" ]; then mv "$dir/list-flips-hold" "$dir/list-flips-hold.used"; cp "$dir/control-on.json" "$dir/control.json"; sleep 0.15; fi
        out=""
        for f in "$dir"/q-*.json; do
          [ -e "$f" ] || continue
          item=$(cat "$f")
          out="${out:+$out,}$item"
        done
        echo "[$out]" ;;
    esac ;;
  screen)
    # `screen put`: the picture of the agent's screen, kept whole (the queue's screen reads it).
    cat > "$dir/.screen.tmp"; mv "$dir/.screen.tmp" "$dir/screen.txt"; echo '{}' ;;
  hold)
    # `hold seen`: what Nanika was told, in the order the calls FINISHED (the first one can be made slow).
    if [ "$2" = seen ]; then
      if [ -f "$dir/seen-slow" ]; then mv "$dir/seen-slow" "$dir/seen-slow.used"; sleep 0.4; fi
      echo "$@" >> "$dir/seen.log"
    fi
    echo '{}' ;;
  run)
    case "$2" in
      control)
        if [ -f "$dir/control-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        cat "$dir/control.json" 2>/dev/null || echo '{}' ;;
      append) cat > /dev/null; echo '{}' ;;
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"#;

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"},{"id":"mem_ana","username":"ana","owner_id":null}]"#;

struct World {
    dir: TempDir,
    repo: PathBuf,
}

impl World {
    /// `tasks` requests, `task_1` to `task_N`, asked for one after the other, each in a thread of its own
    /// (`msg_t1`, `msg_t2`, ...), each by the agent's owner.
    fn new(tasks: usize) -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, crate::fakenika::script(SCRIPT)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::fakenika::ready(&script);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let world = Self { dir, repo };
        world.set("members.json", MEMBERS);
        for n in 1..=tasks {
            let task = serde_json::json!({
                "id": format!("task_{n}"), "channel_id": "chan_1", "thread_root": format!("msg_t{n}"), "source_message_id": format!("msg_t{n}"),
                "requested_by": "mem_joan", "assignee": "mem_nk", "title": format!("Task {n}"),
                "request": format!("Do {n} repo:{}", world.repo.display()),
                "state": "__STATE__", "created_at": n, "updated_at": n, "result": null
            });
            world.set(&format!("task_{n}.json"), &task.to_string());
        }
        world
    }

    /// Writes a file of the fake `nika`'s folder in one step, so the fake never reads half of it.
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

    fn config(&self) -> ServeConfig {
        let mut config = ServeConfig::new(self.dir.path().join("crew"), "nk", self.dir.path().join("serve-state.json"));
        config.poll_interval = Duration::from_millis(10);
        config.retry_pause = Duration::from_millis(1);
        config.retries = 3;
        config.command_timeout = crate::fakenika::LONG;
        config.upload = false;
        config.deliver = DeliverSetting::Never;
        config
    }

    /// A config that carries tasks over a restart (the resume itself is never used: no run is started here).
    fn carrying(&self) -> ServeConfig {
        let mut config = self.config();
        config.resume = Some(Arc::new(|_run: &str, _reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>, _history: Arc<HistoryFn>, _cancel: &CancelToken| {
            Err(Fault::invalid("no run is carried on in these tests"))
        }));
        config
    }

    fn state(&self) -> StateFile {
        StateFile::open(&self.dir.path().join("serve-state.json")).unwrap()
    }

    fn entry(&self, task: usize) -> Option<Entry> {
        self.state().get(&format!("task_{task}")).unwrap()
    }

    fn carry(&self, task: usize) -> Option<Carry> {
        self.entry(task).and_then(|entry| entry.carry)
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

    fn calls_of(&self, verb: &str) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some(verb)).collect()
    }

    /// The questions about plans that were put, as the threads they went to, in order.
    fn asks(&self) -> Vec<String> {
        self.calls_of("ask").iter().filter(|c| c.get(1).is_some_and(|title| crate::server::names::is_plan_title(title))).filter_map(|c| arg_after(c, "--thread")).collect()
    }


    /// What was said in a task's thread, in order.
    fn said_in(&self, thread: &str) -> Vec<String> {
        self.calls_of("send").iter().filter(|c| arg_after(c, "--thread").as_deref() == Some(thread)).filter_map(|c| c.get(2).cloned()).collect()
    }

    fn plan_posts(&self, thread: &str) -> usize {
        self.said_in(thread).iter().filter(|s| s.starts_with("The plan for ") || s.starts_with("The revised plan for ")).count()
    }

    /// `task <id> --state <state>` calls for one task.
    fn marked(&self, task: usize, state: &str) -> bool {
        self.calls_of("task").iter().any(|c| c.get(1).map(String::as_str) == Some(&format!("task_{task}")) && c.get(3).map(String::as_str) == Some(state))
    }

    fn closed(&self, task: usize) -> Option<(String, String)> {
        self.calls_of("task")
            .iter()
            .find(|c| c.get(1).map(String::as_str) == Some(&format!("task_{task}")) && matches!(c.get(3).map(String::as_str), Some("done" | "error" | "cancelled")))
            .map(|c| (c[3].clone(), c.get(5).cloned().unwrap_or_default()))
    }

    fn agent_notes(&self) -> Vec<String> {
        self.calls_of("state").iter().filter_map(|c| c.get(3).cloned()).collect()
    }

    /// A person's answer to question `n` (`apr_n`): the question as the fake lists it, with its answer.
    fn answer(&self, n: u32, answer: &str, by: &str, at: u64) {
        self.reply(n, "answered", Some(answer), Some(by), at);
    }

    /// Answers the question a task has open, looked up in the task's own entry: the number of a question is whatever
    /// the fake `nika` gave it, never taken for granted from the number of the task.
    fn answer_task(&self, task: usize, answer: &str, by: &str, at: u64) {
        let id = open_question(self, task).unwrap_or_else(|| panic!("task {task} has no open question to answer"));
        let n = id.trim_start_matches("apr_").parse::<u32>().unwrap_or_else(|_| panic!("odd question id {id}"));
        self.answer(n, answer, by, at);
    }

    fn reply(&self, n: u32, status: &str, answer: Option<&str>, by: Option<&str>, at: u64) {
        let path = self.dir.path().join(format!("q-{n}.json"));
        let mut question: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        question["status"] = status.into();
        question["answer"] = answer.map_or(serde_json::Value::Null, Into::into);
        question["answered_by"] = by.map_or(serde_json::Value::Null, Into::into);
        question["answered_at"] = at.into();
        self.set(&format!("q-{n}.json"), &question.to_string());
    }

    /// The status of question `n` in the fake Nanika; `none` before it is asked.
    fn status_of(&self, n: u32) -> String {
        let Ok(text) = std::fs::read_to_string(self.dir.path().join(format!("q-{n}.json"))) else { return "none".to_string() };
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["status"].as_str().unwrap_or_default().to_string()
    }

    /// What `nika run control --json` answers: the hold, and no stops.
    fn hold(&self, on: bool, seq: u64) {
        self.set("control.json", &Self::control(on, seq));
    }

    fn control(on: bool, seq: u64) -> String {
        let hold = serde_json::json!({ "seq": seq, "on": on, "by": "mem_joan", "by_username": "joan", "at": 1_700_000_000_000u64, "carry_on": [] });
        serde_json::json!({ "stops": [], "hold": hold }).to_string()
    }

    /// A config that reads the hold (and carries tasks over a restart, which the hold needs).
    fn holding(&self) -> ServeConfig {
        let mut config = self.carrying();
        config.control_poll = Duration::from_millis(30);
        config
    }

    /// The plan `task_n` would have made, as the state file keeps it.
    fn saved_plan(n: usize, said: bool) -> SavedPlan {
        SavedPlan {
            spec: MissionSpec { title: format!("mission for Do {n}"), repo: None, base: None, allow_unchecked: true, phases: vec![] },
            text: format!("PHASE: Do {n}"),
            concerns: vec![],
            free_text: true,
            said,
        }
    }

    /// What a loop that went down leaves for `task_n`: the task working, and `carry` in its entry.
    fn seed(&self, n: usize, carry: Carry) {
        self.set_task_state(n, "working");
        let carry = Carry { goal: format!("Do {n}"), repo: Some(self.repo.clone()), ..carry };
        self.state().update(&format!("task_{n}"), |entry| entry.carry = Some(carry)).unwrap();
    }

    fn set_task_state(&self, task: usize, state: &str) {
        std::fs::write(self.dir.path().join(format!("state-task_{task}")), state).unwrap();
    }
}

fn arg_after(call: &[String], flag: &str) -> Option<String> {
    call.iter().position(|a| a == flag).and_then(|i| call.get(i + 1)).cloned()
}

/// A planner that makes one plan per request, named for the request's first line, and remembers what it was asked.
#[derive(Default)]
struct Planner {
    goals: Mutex<Vec<String>>,
    /// Something that happens while the planner works (a hold arriving), once.
    during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Planner {
    fn plan(&self, ask: &PlanAsk) -> Outcome<Plan> {
        self.goals.lock().unwrap().push(ask.goal.clone());
        if let Some(during) = self.during.lock().unwrap().take() {
            during();
        }
        let first = ask.goal.lines().next().unwrap_or_default().to_string();
        let spec = MissionSpec { title: format!("mission for {first}"), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        Ok(Plan { spec, text: format!("PHASE: {first}"), tries: 1, usage: nk_core::Usage::default(), concerns: vec![] })
    }

    fn goals(&self) -> Vec<String> {
        self.goals.lock().unwrap().clone()
    }
}

/// A runner that notes which mission it ran and accepts it.
struct Runner {
    reporter: Arc<dyn Reporter>,
    ran: Arc<Mutex<Vec<String>>>,
    dir: PathBuf,
}

impl MissionRunner for Runner {
    fn run(&self, spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
        self.ran.lock().unwrap().push(spec.title.clone());
        let run = RunId::from(format!("run_{}", self.ran.lock().unwrap().len()).as_str());
        self.reporter.on_event(&Event {
            seq: 1,
            at_ms: 1,
            run: run.clone(),
            phase: None,
            attempt: None,
            kind: EventKind::RunStarted { title: spec.title.clone(), repo: None, phases: vec![], spec: spec.clone(), effort_recorded: false },
        });
        let log_path = self.dir.join(format!("{run}.jsonl"));
        std::fs::write(&log_path, "").unwrap();
        Ok(RunSummary { run, outcome: RunOutcome::Accepted, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path })
    }
}

/// Runs the loop until `until` is true of the world (or 30 seconds pass), then stops it. Returns the loop's log.
fn live(world: &World, config: &ServeConfig, planner: &Planner, ran: &Arc<Mutex<Vec<String>>>, until: impl Fn(&World) -> bool) -> Vec<String> {
    let cancel = CancelToken::new();
    let log = Mutex::new(Vec::<String>::new());
    let result = std::thread::scope(|scope| {
        struct Stop<'a>(&'a CancelToken);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _stop = Stop(&cancel);
        let handle = scope.spawn(|| {
            serve(
                config,
                &|ask, _cancel| planner.plan(ask),
                &|reporter, _gate| Ok(Arc::new(Runner { reporter, ran: Arc::clone(ran), dir: world.dir.path().to_path_buf() }) as Arc<dyn MissionRunner>),
                &|line| log.lock().unwrap().push(line.to_string()),
                &cancel,
            )
        });
        let started = Instant::now();
        while !until(world) {
            if started.elapsed() > crate::fakenika::LONG {
                cancel.cancel();
                let _ = handle.join();
                panic!("the loop did not reach the expected point within two minutes.\ncalls: {:#?}\nlog: {:#?}", world.calls(), log.lock().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        handle.join().unwrap()
    });
    assert_eq!(result, Ok(()));
    log.into_inner().unwrap()
}

/// `until` for a negative: true once the loop has gone through `turns` more turns (it asks Nanika for its tasks
/// once a turn) with `ok` true all along. Counted in turns, not in time, so a slow machine proves as much as a
/// fast one.
fn turns(turns: usize, ok: impl Fn(&World) -> bool) -> impl Fn(&World) -> bool {
    let first: Mutex<Option<usize>> = Mutex::new(None);
    move |world| {
        assert!(ok(world), "this was meant to stay true");
        let now = world.calls_of("tasks").len();
        let mut first = first.lock().unwrap();
        now >= *first.get_or_insert(now) + turns
    }
}

fn ran_nothing() -> Arc<Mutex<Vec<String>>> {
    Arc::new(Mutex::new(Vec::new()))
}

/// Whether the first `n` tasks all have a question whose id the loop has written down: the questions are
/// open, and an answer written now is found by looking, never in the reply to the asking.
fn all_asked(world: &World, n: usize) -> bool {
    (1..=n).all(|task| open_question(world, task).is_some())
}

fn open_question(world: &World, task: usize) -> Option<String> {
    world.carry(task).and_then(|carry| carry.asked).map(|question| question.approval).filter(|id| !id.is_empty())
}

mod answers;
mod beside;
mod drain;
mod hold_seen;
mod names;
mod note;
mod skips;
mod queue;
mod rests;
mod round2;
mod runs_in_motion;
mod two_runs_one_repo;

// ------------------------------------------------------------------------------------------ the tests

#[test]
fn the_second_task_is_planned_and_asked_while_the_first_is_unanswered_and_the_note_says_what_waits() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| w.asks().len() == 2 && w.agent_notes().iter().any(|note| note == "2 plans wait for an answer"));

    // Planned and asked in the order they were asked for, each in its own thread, nothing closed or run.
    assert_eq!(planner.goals(), ["Do 1", "Do 2"]);
    assert_eq!(world.asks(), ["msg_t1", "msg_t2"]);
    assert_eq!(world.plan_posts("msg_t1"), 1);
    assert_eq!(world.plan_posts("msg_t2"), 1);
    assert!(world.closed(1).is_none() && world.closed(2).is_none());
    assert!(ran.lock().unwrap().is_empty());
    // Both ids are written down, so a restart finds each task at its stage.
    assert_eq!(open_question(&world, 1).as_deref(), Some("apr_1"));
    assert_eq!(open_question(&world, 2).as_deref(), Some("apr_2"));
    // The agent is `blocked` with how many wait, not `working` on a plan nobody is making.
    assert!(world.calls_of("state").iter().any(|c| c.get(1).map(String::as_str) == Some("blocked") && c.get(3).map(String::as_str) == Some("2 plans wait for an answer")), "{:#?}", world.calls_of("state"));
}

#[test]
fn a_plan_that_waits_costs_nothing_each_turn_asks_nobody_again_and_says_nothing_again() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, turns(20, |w| w.asks().len() <= 1 && w.closed(1).is_none()));
    assert_eq!(world.asks().len(), 1, "one question, however many turns it waits");
    assert_eq!(world.plan_posts("msg_t1"), 1);
    assert_eq!(planner.goals().len(), 1);
    assert!(world.calls_of("approvals").iter().filter(|c| c.get(1).map(String::as_str) == Some("--id")).count() >= 3, "it is looked at every turn: {:#?}", world.calls_of("approvals"));
    assert!(world.agent_notes().iter().any(|note| note == "1 plan waits for an answer"), "{:?}", world.agent_notes());
}

#[test]
fn the_plan_answered_run_first_runs_first_and_the_one_not_answered_waits_untouched() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    // Task 2 is answered, task 1 is not: the second runs to its end while the first's question stays open.
    let mut answered = false;
    let answered_flag = Mutex::new(&mut answered);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        if all_asked(w, 2) && !std::mem::replace(&mut **answered_flag.lock().unwrap(), true) {
            w.answer_task(2, "run", "mem_joan", 100);
        }
        w.closed(2).is_some()
    });
    assert_eq!(*ran.lock().unwrap(), ["mission for Do 2"]);
    assert_eq!(world.closed(2).map(|c| c.0).as_deref(), Some("done"));
    assert!(world.closed(1).is_none(), "the first is still waiting");
    assert_eq!(world.status_of(1), "pending", "and its question is still open");
    assert_eq!(open_question(&world, 1).as_deref(), Some("apr_1"));

    // Now the first is answered, and it runs.
    world.answer_task(1, "run", "mem_joan", 200);
    live(&world, &world.carrying(), &planner, &ran, |w| w.closed(1).is_some());
    assert_eq!(*ran.lock().unwrap(), ["mission for Do 2", "mission for Do 1"]);
}

#[test]
fn two_plans_answered_run_in_the_order_they_were_answered_not_the_order_they_were_asked() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    // Both questions are written into the entries (the count of calls alone can be reached before the second one is).
    live(&world, &world.carrying(), &planner, &ran, |w| all_asked(w, 2));
    // Both answers are there when the loop next looks (it was stopped): Nanika says the second came first. Each task's own
    // question is looked up; its number is not taken for granted.
    world.answer_task(1, "run", "mem_joan", 2_000);
    world.answer_task(2, "run", "mem_joan", 1_000);
    live(&world, &world.carrying(), &planner, &ran, |w| w.closed(1).is_some() && w.closed(2).is_some());
    assert_eq!(*ran.lock().unwrap(), ["mission for Do 2", "mission for Do 1"]);
    assert_eq!(world.asks().len(), 2, "nobody was asked again");
}

#[test]
fn feedback_on_one_plan_makes_only_that_one_be_planned_again_and_asked_again() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let mut told = false;
    let told_flag = Mutex::new(&mut told);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        if all_asked(w, 2) && !std::mem::replace(&mut **told_flag.lock().unwrap(), true) {
            w.answer(1, "make it smaller", "mem_joan", 10);
        }
        w.asks().len() == 3 && open_question(w, 1).as_deref() == Some("apr_3")
    });
    // One more plan, for task 1 only, with its feedback in the goal; one more question, in task 1's thread.
    assert_eq!(planner.goals().len(), 3);
    assert_eq!(planner.goals()[2], "Do 1\n\nChanges asked for after earlier plans, oldest first:\n- make it smaller");
    assert_eq!(world.asks(), ["msg_t1", "msg_t2", "msg_t1"]);
    assert!(world.said_in("msg_t1").iter().any(|s| s.starts_with("The revised plan for ")));
    assert_eq!(world.plan_posts("msg_t2"), 1, "the other task is untouched");
    assert_eq!(open_question(&world, 2).as_deref(), Some("apr_2"));
    assert_eq!(world.carry(1).map(|c| c.feedback), Some(vec!["make it smaller".to_string()]));
    assert_eq!(world.carry(1).map(|c| c.spent), Some(vec!["apr_1".to_string()]), "the answered question is spent");
}

#[test]
fn a_restart_with_two_open_questions_asks_nothing_twice_says_no_plan_twice_and_plans_nothing_twice() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| all_asked(w, 2));
    // The loop is started again twice, in the middle of nothing, with both questions still open.
    for _ in 0..2 {
        live(&world, &world.carrying(), &planner, &ran, turns(15, |w| w.asks().len() == 2));
    }
    assert_eq!(world.asks().len(), 2, "nothing was asked twice");
    assert_eq!(world.plan_posts("msg_t1") + world.plan_posts("msg_t2"), 2, "no plan was said twice");
    assert_eq!(planner.goals().len(), 2, "nothing was planned twice");
    assert!(world.closed(1).is_none() && world.closed(2).is_none(), "and nobody closed anything: {:#?}", world.calls_of("task"));
    // After the restarts the answers are still taken: both run.
    world.answer_task(1, "run", "mem_joan", 5);
    world.answer_task(2, "run", "mem_joan", 6);
    live(&world, &world.carrying(), &planner, &ran, |w| w.closed(1).is_some() && w.closed(2).is_some());
    assert_eq!(world.asks().len(), 2);
}

#[test]
fn a_restart_finds_each_task_at_its_stage_and_goes_on_from_there_without_waiting_for_anyone() {
    let world = World::new(4);
    let planner = Planner::default();
    let ran = ran_nothing();
    let spec = MissionSpec { title: "mission for Do 1".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    let saved = |n: usize, said: bool| SavedPlan { spec: MissionSpec { title: format!("mission for Do {n}"), ..spec.clone() }, text: format!("PHASE: Do {n}"), concerns: vec![], free_text: true, said };
    let seed = |n: usize, carry: Carry| {
        world.set_task_state(n, "working");
        let carry = Carry { goal: format!("Do {n}"), repo: Some(world.repo.clone()), ..carry };
        world.state().update(&format!("task_{n}"), |entry| entry.carry = Some(carry)).unwrap();
    };
    // 1: its question is open. 2: planned, not said yet. 3: said, and `nika ask` was started but its id was
    // never written (the question exists in Nanika). 4: the person said run, and the plan waits for its turn.
    world.set("q-1.json", r#"{"id":"apr_1","status":"pending","title":"Run this plan?","thread_root":"msg_t1","answer":null,"answered_by":null}"#);
    seed(1, Carry { plan: Some(saved(1, true)), asked: Some(PlanQuestion { approval: "apr_1".into(), put: true, cancelled: 0 }), ..Carry::default() });
    seed(2, Carry { plan: Some(saved(2, false)), ..Carry::default() });
    world.set("q-2.json", r#"{"id":"apr_2","status":"pending","title":"Run this plan?","thread_root":"msg_t3","answer":null,"answered_by":null}"#);
    world.set("qn", "2");
    seed(3, Carry { plan: Some(saved(3, true)), asked: Some(PlanQuestion { approval: String::new(), put: true, cancelled: 0 }), ..Carry::default() });
    seed(4, Carry { plan: Some(saved(4, true)), approved: true, approved_at: 7, ..Carry::default() });

    live(&world, &world.carrying(), &planner, &ran, |w| w.closed(4).is_some() && w.plan_posts("msg_t2") == 1 && open_question(w, 2).is_some() && open_question(w, 3).is_some());
    assert!(planner.goals().is_empty(), "nothing is planned again");
    assert_eq!(*ran.lock().unwrap(), ["mission for Do 4"], "the approved plan runs, and only it");
    // Task 2 says its plan (once) and asks. Task 3 finds the question that exists: no second question for it.
    assert_eq!(world.plan_posts("msg_t1"), 0, "task 1's plan was said before");
    assert_eq!(world.plan_posts("msg_t3"), 0, "and so was task 3's");
    assert_eq!(world.plan_posts("msg_t4"), 0, "and task 4's");
    assert_eq!(world.asks(), ["msg_t2"], "only the task that had not been asked is asked");
    assert_eq!(open_question(&world, 3).as_deref(), Some("apr_2"), "task 3 took up the question that was already in its thread");
    assert_eq!(open_question(&world, 1).as_deref(), Some("apr_1"));
}

#[test]
fn a_question_that_was_put_and_whose_id_was_not_written_is_found_in_the_thread_before_another_is_asked() {
    let world = World::new(1);
    // The question reaches Nanika, but `nika ask` fails (the loop could as well have died there).
    world.flag("ask-lost", true);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let log = live(&world, &world.carrying(), &planner, &ran, |w| open_question(w, 1).is_some());
    assert_eq!(world.asks(), ["msg_t1"], "one question, however it was found: {log:#?}");
    assert_eq!(open_question(&world, 1).as_deref(), Some("apr_1"));
    assert!(log.iter().any(|line| line.contains("has an open question (apr_1)")), "{log:#?}");
    assert!(log.iter().any(|line| line.contains("nika ask failed")), "{log:#?}");
}

#[test]
fn a_search_of_the_thread_that_fails_asks_nothing_until_one_works() {
    let world = World::new(1);
    // The loop was killed after saying the plan and starting the question: its marker says it may exist.
    world.set_task_state(1, "working");
    let saved = SavedPlan {
        spec: MissionSpec { title: "mission for Do 1".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] },
        text: "PHASE: Do 1".into(),
        concerns: vec![],
        free_text: true,
        said: true,
    };
    let carry = Carry { goal: "Do 1".into(), repo: Some(world.repo.clone()), plan: Some(saved), asked: Some(PlanQuestion { approval: String::new(), put: true, cancelled: 0 }), ..Carry::default() };
    world.state().update("task_1", |entry| entry.carry = Some(carry)).unwrap();
    world.set("q-1.json", r#"{"id":"apr_1","status":"pending","title":"Run this plan?","thread_root":"msg_t1","answer":null,"answered_by":null}"#);
    world.set("qn", "1");
    // `nika approvals` answers nothing readable.
    let script = std::fs::read_to_string(world.dir.path().join("crew")).unwrap().replace("      *)\n        out=\"\"", "      *)\n        [ -f \"$dir/list-down\" ] && { echo 'crew: cannot reach the server' >&2; exit 1; }\n        out=\"\"");
    std::fs::write(world.dir.path().join("crew"), script).unwrap();
    world.flag("list-down", true);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, turns(25, |w| w.asks().is_empty()));
    assert!(world.asks().is_empty(), "a listing that failed never leads to another question");
    world.flag("list-down", false);
    live(&world, &world.carrying(), &planner, &ran, |w| open_question(w, 1).is_some());
    assert!(world.asks().is_empty(), "and when one works, the question that is there is taken up");
}

#[test]
fn an_answer_from_the_owner_is_used_and_the_words_name_who_gave_it() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let mut answered = false;
    let flag = Mutex::new(&mut answered);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        if all_asked(w, 1) && !std::mem::replace(&mut **flag.lock().unwrap(), true) {
            w.answer(1, "stop", "mem_joan", 1);
        }
        w.closed(1).is_some()
    });
    assert_eq!(world.closed(1), Some(("cancelled".to_string(), "Stopped by joan. Nothing was run.".to_string())));
    assert!(ran.lock().unwrap().is_empty());
}

#[test]
fn a_task_closed_in_nika_while_its_question_is_open_has_the_question_withdrawn_and_its_entry_removed() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let mut closed = false;
    let flag = Mutex::new(&mut closed);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        if all_asked(w, 2) && !std::mem::replace(&mut **flag.lock().unwrap(), true) {
            // Somebody cancels the first task from Nanika.
            w.set_task_state(1, "cancelled");
        }
        w.status_of(1) == "withdrawn" && w.entry(1).is_none()
    });
    assert!(world.calls_of("approvals").iter().any(|c| c.get(1).map(String::as_str) == Some("withdraw") && c.get(2).map(String::as_str) == Some("apr_1")));
    assert_eq!(world.status_of(2), "pending", "the other question is not touched");
    assert!(world.entry(2).is_some());
    assert!(world.closed(1).is_none(), "it was closed in Nanika, not by the loop");
}

#[test]
fn plans_ahead_holds_the_fourth_task_back_untouched_and_lets_it_through_when_a_question_is_settled() {
    let world = World::new(4);
    let (planner, ran) = (Planner::default(), ran_nothing());
    // Three wait; the fourth stays as Nanika has it.
    live(&world, &world.carrying(), &planner, &ran, turns(25, |w| w.asks().len() <= 3));
    assert_eq!(world.asks(), ["msg_t1", "msg_t2", "msg_t3"]);
    assert_eq!(planner.goals().len(), 3);
    // Left as Nanika has it (`created`, never marked working, no plan); only what the sorting found is kept.
    assert!(!world.marked(4, "working") && world.carry(4).is_none(), "the fourth was not touched: {:#?}", world.calls());
    assert!(world.entry(4).is_some_and(|entry| entry.sorted.is_some()), "what it is was written down");
    // A question is settled (task 2 is stopped); the fourth is taken up.
    world.answer_task(2, "stop", "mem_joan", 1);
    live(&world, &world.carrying(), &planner, &ran, |w| w.asks().len() == 4);
    assert_eq!(world.asks()[3], "msg_t4");
    assert_eq!(planner.goals(), ["Do 1", "Do 2", "Do 3", "Do 4"]);
    assert_eq!(world.closed(2).map(|c| c.0).as_deref(), Some("cancelled"));
}

#[test]
fn a_setting_of_one_plan_ahead_plans_one_at_a_time() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let mut config = world.carrying();
    config.plans_ahead = 1;
    live(&world, &config, &planner, &ran, turns(15, |w| w.asks().len() <= 1));
    assert_eq!(world.asks(), ["msg_t1"]);
    assert_eq!(planner.goals(), ["Do 1"]);
}

#[test]
fn a_question_cancelled_by_nika_is_asked_once_more_and_cancelled_twice_closes_the_task_with_words_that_say_so() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let mut first = false;
    let mut second = false;
    let flags = Mutex::new((&mut first, &mut second));
    live(&world, &world.carrying(), &planner, &ran, |w| {
        let mut flags = flags.lock().unwrap();
        if all_asked(w, 1) && !std::mem::replace(&mut *flags.0, true) {
            w.reply(1, "cancelled", None, None, 1);
        }
        if open_question(w, 1).as_deref() == Some("apr_2") && !std::mem::replace(&mut *flags.1, true) {
            assert!(w.closed(1).is_none(), "asked once more before anything is closed");
            w.reply(2, "cancelled", None, None, 2);
        }
        w.closed(1).is_some()
    });
    assert_eq!(world.asks(), ["msg_t1", "msg_t1"], "one more question, and no third");
    let (state, said) = world.closed(1).unwrap();
    assert_eq!(state, "error");
    assert!(said.starts_with("Nobody who may answer could be asked") && said.ends_with("Nothing was run."), "{said}");
    assert!(world.said_in("msg_t1").contains(&said));
    assert!(ran.lock().unwrap().is_empty());
}

#[test]
fn a_question_that_nika_refuses_is_not_asked_again_and_the_task_is_closed_with_the_reason_as_before() {
    let world = World::new(1);
    let script = std::fs::read_to_string(world.dir.path().join("crew")).unwrap().replace("echo 'crew: cannot reach the server' >&2; exit 1; fi\n    nextnum qn", "echo 'crew: forbidden: not yours to ask' >&2; exit 5; fi\n    nextnum qn");
    std::fs::write(world.dir.path().join("crew"), script).unwrap();
    world.flag("ask-down", true);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.config(), &planner, &ran, |w| w.closed(1).is_some());
    let (state, said) = world.closed(1).unwrap();
    assert_eq!(state, "error");
    assert!(said.starts_with("I could not ask whether to run the plan:") && said.ends_with("Nothing was run."), "{said}");
    assert_eq!(world.asks().len(), 1);
}

#[test]
fn a_nika_that_cannot_be_reached_for_the_question_is_tried_again_on_the_next_turn_and_waits_for_no_one() {
    let world = World::new(2);
    world.flag("ask-down", true);
    let (planner, ran) = (Planner::default(), ran_nothing());
    // Task 1's question cannot be put; the loop is not stuck on it: it keeps its turns (the second task is
    // planned too, since planning does not need the question). When Nanika is back both are asked.
    let mut up = false;
    let flag = Mutex::new(&mut up);
    live(&world, &world.config(), &planner, &ran, |w| {
        if planner.goals().len() == 2 && w.calls_of("ask").len() >= 4 && !std::mem::replace(&mut **flag.lock().unwrap(), true) {
            w.flag("ask-down", false);
        }
        open_question(w, 1).is_some() && open_question(w, 2).is_some()
    });
    assert_eq!(world.plan_posts("msg_t1"), 1, "said once, however many times the question was tried");
    assert_eq!(world.plan_posts("msg_t2"), 1);
    assert_eq!(planner.goals().len(), 2);
}

#[test]
fn a_loop_without_a_way_to_resume_takes_its_questions_back_and_closes_the_tasks_when_it_is_stopped() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.config(), &planner, &ran, |w| all_asked(w, 2));
    // `live` stopped it: nothing is left open for a loop that will not look again.
    assert_eq!(world.status_of(1), "withdrawn");
    assert_eq!(world.status_of(2), "withdrawn");
    assert_eq!(world.closed(1).map(|c| c.0).as_deref(), Some("cancelled"));
    assert_eq!(world.closed(2).map(|c| c.0).as_deref(), Some("cancelled"));
    assert!(world.said_in("msg_t1").iter().any(|s| s == "I was stopped before the run started. Nothing was run."));
    assert!(world.entry(1).is_none() && world.entry(2).is_none());
}

#[test]
fn a_loop_that_carries_tasks_over_leaves_its_questions_open_when_it_is_stopped() {
    let world = World::new(2);
    let (planner, ran) = (Planner::default(), ran_nothing());
    live(&world, &world.carrying(), &planner, &ran, |w| w.asks().len() == 2);
    assert_eq!(world.status_of(1), "pending");
    assert_eq!(world.status_of(2), "pending");
    assert!(world.closed(1).is_none() && world.closed(2).is_none());
    assert!(world.entry(1).is_some() && world.entry(2).is_some());
}

#[test]
fn the_note_goes_back_to_waiting_for_tasks_when_the_last_question_is_settled() {
    let world = World::new(1);
    let (planner, ran) = (Planner::default(), ran_nothing());
    let mut answered = false;
    let flag = Mutex::new(&mut answered);
    live(&world, &world.carrying(), &planner, &ran, |w| {
        if all_asked(w, 1) && w.agent_notes().iter().any(|note| note == "1 plan waits for an answer") && !std::mem::replace(&mut **flag.lock().unwrap(), true) {
            w.answer(1, "stop", "mem_joan", 1);
        }
        w.closed(1).is_some() && w.agent_notes().last().map(String::as_str) == Some("waiting for tasks")
    });
    let notes = world.agent_notes();
    let blocked = notes.iter().position(|note| note == "1 plan waits for an answer").expect("blocked while it waited");
    assert!(notes[blocked..].iter().any(|note| note == "waiting for tasks"), "{notes:?}");
}
