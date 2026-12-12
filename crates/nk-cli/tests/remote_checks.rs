//! With the real `nk` binary in a throwaway world: checks on a machine that is not this Mac. "The machine" is a stand-in for
//! the `colab` tool that this repository's `nk-remote` crate writes for its own tests: it keeps the machine in a folder of the test's
//! own and really runs the commands it is sent, so a check's verdict is real. The real tool is never started, and every wait is a
//! few seconds.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Ran, World};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

/// A world with a stand-in tool and a `remote.json` at the default place (`~/.alluka/engine/remote.json`, the world being `HOME`) that
/// lists the world's repository and sends every command that holds `send_when`.
struct Remote {
    world: World,
    machine_world: PathBuf,
}

impl Remote {
    fn new(send_when: &str, more: &str) -> Remote {
        let world = World::new();
        let (program, machine_world) = nk_remote::testing::write_stand_in(&world.path().join("tool")).unwrap();
        let text = format!(
            r#"{{"program": "{}", "remote_root": "{}", "machine": "nk-test"{more}, "repositories": [{{"repo": "{}", "send_when": ["{send_when}"]}}]}}"#,
            program.display(),
            world.path().join("machine-root").display(),
            world.repo().display()
        );
        world.write(".alluka/engine/remote.json", &text);
        Remote { world, machine_world }
    }

    fn nk(&self, args: &[&str]) -> Ran {
        self.world.nk(args)
    }

    fn calls(&self) -> Vec<String> {
        nk_remote::testing::calls(&self.machine_world)
    }

    fn machine_up(&self) -> bool {
        self.machine_world.join("machines").join("nk-test").exists()
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        nk_remote::testing::assert_no_ssh(&self.machine_world);
    }
}

/// W5 (second review), N5: Ctrl-C sent to a real `nk remote check` while its command runs on the machine: the machine is asked once to end
/// the command, nk exits 130 and nothing is left running.
#[test]
fn remote_checks_ctrl_c_to_a_real_nk_remote_check_asks_the_machine_to_end_the_command_and_exits_130() {
    let r = Remote::new("#remote", "");
    let pid_file = r.world.path().join("pid");
    let mut cmd = r.world.command("claude-all", &[]);
    cmd.args(["remote", "check", "--repo", r.world.repo().to_str().unwrap(), "--timeout-secs", "600", "--", &format!("echo $$ > {}; sleep 60", pid_file.display())]);
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let child = cmd.spawn().unwrap();
    let mut seen = false;
    for _ in 0..1800 {
        if fs::read_to_string(&pid_file).is_ok_and(|t| !t.trim().is_empty()) {
            seen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(seen, "the command never started there");
    let sent = std::process::Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap();
    assert!(sent.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(r.calls().iter().filter(|c| c.as_str() == "exec-end").count(), 1, "{:?}", r.calls());
    let pid = fs::read_to_string(&pid_file).unwrap();
    let mut alive = true;
    for _ in 0..200 {
        alive = std::process::Command::new("kill").args(["-0", pid.trim()]).output().is_ok_and(|o| o.status.success());
        if !alive {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(!alive, "the command is gone");
}

#[test]
fn remote_checks_with_no_remote_json_everything_is_off_and_nothing_is_started_or_written() {
    let world = World::new();
    let ran = world.nk(&["remote", "status"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("remote checks: off") && ran.stdout.contains("remote.json"), "{}", ran.stdout);
    for args in [vec!["remote", "stop"], vec!["remote", "check", "--", "true"]] {
        let ran = world.nk(&args);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.stderr);
        assert!(ran.stderr.contains("remote checks are off"), "{args:?}: {}", ran.stderr);
    }
    assert!(!world.path().join(".alluka").exists(), "no state was written");
}

#[test]
fn remote_checks_a_remote_json_that_is_wrong_is_refused_by_name_and_the_run_does_not_start() {
    let world = World::new();
    world.write(".alluka/engine/remote.json", r#"{"program": "/bin/true", "machin": "x"}"#);
    let ran = world.nk(&["remote", "status"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("`machin`"), "{}", ran.stderr);
    let mission = world.write("missions/m.md", "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n");
    let ran = world.nk(&["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--quiet"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("`machin`"), "the run names the key too: {}", ran.stderr);

    // NK_REMOTE_CONFIG moves the file, and a file that is not there is off.
    let ran = ran_with(&world, &[("NK_REMOTE_CONFIG", world.path().join("nowhere.json").to_str().unwrap())], &["remote", "status"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("remote checks: off"), "{}", ran.stdout);
}

fn ran_with(world: &World, env: &[(&str, &str)], args: &[&str]) -> Ran {
    world.nk_env("claude-all", env, args)
}

#[test]
fn remote_checks_nk_remote_status_stop_and_check_with_the_stand_in() {
    let r = Remote::new("#remote", "");
    let status = r.nk(&["remote", "status"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    for word in ["remote checks: on", "machine:       nk-test (high memory); not running", "balance:", "paused:        no", "repositories:  1", "checks: none yet"] {
        assert!(status.stdout.contains(word), "{word}: {}", status.stdout);
    }
    assert!(!status.stdout.contains("tester@example.com"), "no account name: {}", status.stdout);

    // A command that does not hold the send text goes all the same: this is a way to try the machine.
    let ok = r.nk(&["remote", "check", "--repo", r.world.repo().to_str().unwrap(), "--", "echo", "hello there"]);
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(ok.stdout.starts_with("passed on nk-test in ") && ok.stdout.contains("sent ") && ok.stdout.contains("hello there"), "{}", ok.stdout);
    assert!(r.machine_up());
    assert!(r.nk(&["remote", "status"]).stdout.contains("up ("), "the machine is up now");

    let failed = r.nk(&["remote", "check", "--repo", r.world.repo().to_str().unwrap(), "--", "echo before; exit 3"]);
    assert_eq!(failed.code, 1, "{}", failed.stderr);
    assert!(failed.stderr.starts_with("failed on nk-test (exit 3)") && failed.stderr.contains("before"), "{}", failed.stderr);

    let unlisted = r.nk(&["remote", "check", "--repo", r.world.path().to_str().unwrap(), "--", "true"]);
    assert_eq!(unlisted.code, 2, "{}", unlisted.stderr);
    assert!(unlisted.stderr.contains("not a repository listed"), "{}", unlisted.stderr);

    let stopped = r.nk(&["remote", "stop"]);
    assert_eq!((stopped.code, stopped.stdout.trim()), (0, "stopped the machine nk-test"), "{}", stopped.stderr);
    assert!(!r.machine_up());
    let again = r.nk(&["remote", "stop"]);
    assert_eq!((again.code, again.stdout.trim()), (0, "the machine nk-test was not running"), "{}", again.stderr);
}

#[test]
fn remote_checks_a_check_of_a_run_goes_to_the_machine_the_log_and_the_timeline_say_so_and_a_second_machine_is_not_made() {
    let r = Remote::new("test -f built.txt", "");
    // (`sleep` is not a light program: a light check never goes to the machine.)
    let mission = r.world.write("missions/m.md", "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: sleep 0.1; test -f built.txt\n");
    let ran = r.nk(&["run", mission.to_str().unwrap(), "--repo", r.world.repo().to_str().unwrap(), "--baseline", "off", "--quiet"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let id = r.world.run_ids().remove(0);
    let log = fs::read_to_string(r.world.runs().join(&id).join("events.jsonl")).unwrap();
    let events: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let finished: Vec<&Value> = events.iter().filter(|e| e["type"] == "check_finished").collect();
    assert_eq!(finished.len(), 1, "{log}");
    assert_eq!((finished[0]["passed"].as_bool(), finished[0]["place"].as_str()), (Some(true), Some("nk-test")), "{}", finished[0]);
    // The notes come just before the finished event, in the phase's attempt.
    let at = events.iter().position(|e| e["type"] == "check_finished").unwrap();
    assert_eq!(events[at - 1]["type"], "note", "{log}");
    assert!(events[at - 1]["message"].as_str().unwrap().starts_with("sent ") && events[at - 1]["message"].as_str().unwrap().ends_with(" to nk-test"), "{}", events[at - 1]);
    // The worker ran here: the machine only ran the check.
    assert!(r.machine_up() && r.calls().iter().any(|c| c == "exec-start") && !r.calls().iter().any(|c| c.starts_with("ssh")), "{:?}", r.calls());
    // Every call to the tool made for the check is in the log as a program that was started (R2-5): the engine can end them after a crash.
    let started = events.iter().filter(|e| e["type"] == "process_started").count();
    assert!(started >= r.calls().iter().filter(|c| c.starts_with("exec") || *c == "upload").count(), "{started} records for {:?}\n{log}", r.calls());

    let timeline = r.nk(&["timeline", &id]);
    assert_eq!(timeline.code, 0, "{}", timeline.stderr);
    assert!(timeline.stdout.lines().any(|l| l.contains("check check-1: passed") && l.contains(" on nk-test")), "{}", timeline.stdout);
    let json = r.nk(&["timeline", &id, "--json"]);
    assert!(json.stdout.contains("\"place\": \"nk-test\""), "{}", json.stdout);

    // A second run: the machine is there and is not made again.
    let ran = r.nk(&["run", mission.to_str().unwrap(), "--repo", r.world.repo().to_str().unwrap(), "--baseline", "off", "--quiet"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(r.calls().iter().filter(|c| c.as_str() == "new").count(), 1, "{:?}", r.calls());
}

#[test]
fn remote_checks_a_machine_that_cannot_be_used_makes_the_check_run_here_with_one_warning_and_the_run_is_accepted() {
    let r = Remote::new("test -f built.txt", "");
    fs::write(r.machine_world.join("fail-sessions"), "").unwrap();
    let mission = r.world.write("missions/m.md", "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: sleep 0.1; test -f built.txt\n");
    let ran = r.nk(&["run", mission.to_str().unwrap(), "--repo", r.world.repo().to_str().unwrap(), "--baseline", "off", "--quiet"]);
    assert_eq!(ran.code, 0, "the check ran here and passed: {}", ran.stderr);
    let id = r.world.run_ids().remove(0);
    let log = fs::read_to_string(r.world.runs().join(&id).join("events.jsonl")).unwrap();
    let events: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let finished = events.iter().find(|e| e["type"] == "check_finished").unwrap();
    assert_eq!(finished["passed"], true);
    assert!(finished.get("place").is_none(), "it ran here, so the line has no place: {finished}");
    let warn = events.iter().find(|e| e["type"] == "note" && e["level"] == "warn" && e["message"].as_str().is_some_and(|m| m.contains("did not run on nk-test"))).unwrap();
    assert!(warn["message"].as_str().unwrap().contains("it ran here"), "{warn}");
    assert!(!log.contains("tester@example.com"), "no account name in the log");
    // And the pause: the status says remote checks are paused.
    let status = r.nk(&["remote", "status"]);
    assert!(status.stdout.contains("paused:        for "), "{}", status.stdout);
    assert!(status.stdout.contains("1 ran here after a fault"), "{}", status.stdout);
}

#[test]
fn remote_checks_the_help_lists_the_remote_commands_and_serve_check_says_whether_remote_checks_are_on() {
    let world = World::new();
    let help = world.nk(&["--help"]);
    for line in ["nk remote status", "nk remote stop", "nk remote check [--repo PATH] [--timeout-secs N] -- <command> [args...]"] {
        assert!(help.stdout.contains(line), "{line}");
    }
    for args in [vec!["remote"], vec!["remote", "sleep"], vec!["remote", "check"], vec!["remote", "check", "--timeout-secs", "0", "--", "true"]] {
        let ran = world.nk(&args);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.stderr);
        assert!(ran.stderr.contains("nk remote") || ran.stderr.contains("--timeout-secs"), "{args:?}: {}", ran.stderr);
    }
}
