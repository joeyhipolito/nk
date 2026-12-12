//! With the real `nk` program: one loop for one world, and a start that
//! ends what an engine that was killed hard left running. Nothing reaches a real Nanika server or a
//! real agent: the fake `nika` and a fake `claude` stand in.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Kept, World, fakes, interrupt, ran, wait_for_exit};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;

fn wait_for(what: &str, limit: Duration, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < limit, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

fn gone(pid: &str) -> bool {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

// ------------------------------------------------------------------------- one loop for one world

struct Serving {
    world: World,
}

impl Serving {
    fn new() -> Serving {
        let world = World::new();
        fs::create_dir_all(world.path().join("crew-fake")).unwrap();
        world.write("crew-fake/members.json", MEMBERS);
        world.write("crew-fake/channels.json", r##"[{"channel":{"id":"chan_1","name":"runs"},"unread":0}]"##);
        world.write("crew-fake/tasks.json", "[]");
        Serving { world }
    }

    fn config(&self) -> PathBuf {
        let json = format!(
            r##"{{ "agent": "nk", "crew_program": "{}", "server": "http://crew.test", "token": "tok-agent",
                   "allow": ["joan"], "channels": {{"#runs": "{}"}}, "poll_seconds": 1,
                   "state_file": "{}" }}"##,
            fakes().path("crew-serve").display(),
            self.world.repo().display(),
            self.state_file().display()
        );
        self.world.write("serve.json", &json)
    }

    fn state_file(&self) -> PathBuf {
        self.world.path().join("serve-state.json")
    }

    fn lock(&self) -> PathBuf {
        self.world.path().join("serve-state.json.lock")
    }

    fn calls(&self) -> usize {
        fs::read_to_string(self.world.path().join("crew-fake/calls.log")).unwrap_or_default().matches('\x1e').count()
    }

    fn start(&self) -> Kept {
        Kept(
            self.world
                .command("claude-all", &[])
                .args(["serve", "--config", self.config().to_str().unwrap()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn check(&self) -> common::Ran {
        ran(self.world.command("claude-all", &[]).args(["serve", "check", "--config", self.config().to_str().unwrap()]))
    }
}

#[test]
fn a_second_nk_serve_on_one_state_file_exits_3_saying_who_holds_it_and_the_first_works_on_until_it_is_killed_hard() {
    let serving = Serving::new();
    let first = serving.start();
    wait_for("the first loop to hold its lock", Duration::from_secs(60), || fs::read_to_string(serving.lock()).is_ok_and(|text| text.trim() == first.id().to_string()) && serving.calls() > 0);

    // `nk serve check` says that a loop holds it, and who.
    let check = serving.check();
    assert!(check.stdout.contains(&format!("another loop is serving this world: process id {}", first.id())), "{}\n{}", check.stdout, check.stderr);

    // The second loop is refused: its own exit code, the holder's id, and it touched nothing.
    let state_before = fs::read(serving.state_file()).ok();
    let calls_before = serving.calls();
    let second = ran(serving.world.command("claude-all", &[]).args(["serve", "--config", serving.config().to_str().unwrap()]));
    assert_eq!(second.code, 3, "{}\n{}", second.stdout, second.stderr);
    assert!(second.stderr.contains("another loop is already serving this world") && second.stderr.contains(&format!("process id {}", first.id())), "{}", second.stderr);
    assert!(second.stderr.contains("Nothing was touched"), "{}", second.stderr);
    assert_eq!(fs::read(serving.state_file()).ok(), state_before, "the second loop did not touch the state file");
    // The first loop works on: it makes calls after the refusal (a poll every second).
    wait_for("the first loop's next poll", Duration::from_secs(30), || serving.calls() > calls_before);
    let mut first = first;
    assert!(first.try_wait().unwrap().is_none(), "the first loop is still alive");

    // `nk --help` says the code.
    let help = ran(Command::new(common::NK).arg("--help").env_clear());
    assert!(help.stdout.contains("exits with 3 when another loop is already serving the same world"), "{}", help.stdout);

    // Killed hard: no goodbye, no cleaning. The system drops the lock, so the next loop starts.
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    let free = serving.check();
    assert!(free.stdout.contains("no loop holds") && free.stdout.contains("a loop started now would serve"), "{}\n{}", free.stdout, free.stderr);
    let mut third = serving.start();
    wait_for("the next loop to hold the lock", Duration::from_secs(60), || fs::read_to_string(serving.lock()).is_ok_and(|text| text.trim() == third.id().to_string()));
    assert!(third.try_wait().unwrap().is_none(), "the next loop serves");
    interrupt(&third);
    let status = wait_for_exit(&mut third, Duration::from_secs(30));
    assert_eq!(status.code(), Some(0), "a Ctrl-C is a clean stop");
}

#[test]
fn a_loop_whose_lock_file_was_removed_takes_it_again_and_a_second_loop_is_still_refused() {
    let serving = Serving::new();
    let mut first = serving.start();
    wait_for("the loop to hold its lock", Duration::from_secs(60), || serving.lock().exists() && serving.calls() > 0);
    fs::remove_file(serving.lock()).unwrap();
    // At its next poll (a second at most) the loop takes it again, with its own id in it.
    wait_for("the loop to take the lock again", Duration::from_secs(30), || fs::read_to_string(serving.lock()).is_ok_and(|text| text.trim() == first.id().to_string()));
    let second = ran(serving.world.command("claude-all", &[]).args(["serve", "--config", serving.config().to_str().unwrap()]));
    assert_eq!(second.code, 3, "{}\n{}", second.stdout, second.stderr);
    interrupt(&first);
    assert_eq!(wait_for_exit(&mut first, Duration::from_secs(30)).code(), Some(0));
}

// ------------------------------------------------------------------------- a start ends what was left

/// A fake `claude` whose first attempt starts a command in a session of its own and hangs, and
/// whose later attempts write down what they find alive and do the work. It writes everything in
/// the folder named by `NK_TEST_DIR`.
fn leaving_claude(world: &World) -> PathBuf {
    let script = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
d="$NK_TEST_DIR"
n=$(cat "$d/count" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$d/count"
a=no; l=no
[ -f "$d/agent.pid" ] && kill -0 "$(cat "$d/agent.pid")" 2>/dev/null && a=yes
[ -f "$d/left.pid" ] && kill -0 "$(cat "$d/left.pid")" 2>/dev/null && l=yes
echo "attempt $n started; earlier agent alive: $a; its command alive: $l" >> "$d/times"
if [ "$n" = 1 ]; then
  echo $$ > "$d/agent.pid"
  perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 </dev/null >/dev/null 2>&1 & echo \$! > \"\$NK_TEST_DIR/left.pid\"; wait"' </dev/null >/dev/null 2>&1 &
  sleep 300
else
  echo "built by the second attempt" > built.txt
  printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
fi
"##;
    let path = world.write("claude-leaving", script);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn a_run_killed_hard_with_its_agent_and_the_agents_command_running_has_both_ended_by_the_next_start_before_a_new_attempt_begins() {
    let world = World::new();
    let claude = leaving_claude(&world);
    let dir = world.path().join("test-state");
    fs::create_dir_all(&dir).unwrap();
    let mission = world.write("missions/m.md", "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n");
    let with_env = |world: &World| {
        let mut cmd = world.command("claude-all", &[("NK_TEST_DIR", dir.to_str().unwrap())]);
        cmd.env("NK_CLAUDE_BIN", &claude);
        cmd
    };

    let mut first = Kept(
        with_env(&world)
            .args(["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("the agent to start its command", Duration::from_secs(90), || dir.join("left.pid").exists() && dir.join("agent.pid").exists());
    let agent = fs::read_to_string(dir.join("agent.pid")).unwrap().trim().to_string();
    let left = fs::read_to_string(dir.join("left.pid")).unwrap().trim().to_string();
    let log = world.runs().join(world.run_ids().first().unwrap()).join("events.jsonl");
    assert!(fs::read_to_string(&log).unwrap().contains("\"type\":\"process_started\""), "the program was written down before the engine died");

    // The engine dies without a word. The agent and its command run on.
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    assert!(alive(&agent) && alive(&left), "the agent ({agent}) and its command ({left}) outlive the engine that started them");

    let resumed = ran(with_env(&world).args(["resume", "run_"]));

    assert_eq!(resumed.code, 0, "{}\n{}", resumed.stdout, resumed.stderr);
    let times = fs::read_to_string(dir.join("times")).unwrap();
    let lines: Vec<&str> = times.lines().collect();
    assert_eq!(lines.len(), 2, "two attempts began: {times}");
    assert!(lines[1].contains("earlier agent alive: no; its command alive: no"), "both were gone when the new attempt began: {times}");
    assert!(gone(&agent) && gone(&left), "and they are gone now");
    let text = fs::read_to_string(&log).unwrap();
    assert!(text.contains("earlier start of the engine"), "a note says what was ended: {}", Path::new(&log).display());
}
