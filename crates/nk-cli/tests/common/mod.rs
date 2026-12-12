//! A small harness shared by the newer end-to-end test files: a throwaway world (its own
//! runs, worktrees, a git repo, a settings folder) and fake `claude` and `nika` programs.
//! The fake scripts are written once, before any test starts a process, so no script is
//! being written while another test is spawning children; per-test state reaches them
//! through environment variables. The real agents are never started.
//!
//! A worker does not inherit variables whose names start with `NK_` (the engine's own
//! settings), so the harness lets the test's own `NK_TEST_*` variables through by name with
//! `NK_PASS_ENV`, the way a person would.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const NK: &str = env!("CARGO_BIN_EXE_nk");

/// A fake `claude` that plans when it is asked to write a mission and otherwise does the
/// work (creates `built.txt`). The planner's prompt contains the mission format's example line.
const CLAUDE_ALL: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
prompt=$(cat)
case "$prompt" in
  *"PHASE: build | OBJECTIVE:"*)
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Here is the plan.\n```\nPHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n```","total_cost_usd":0.03,"usage":{"input_tokens":2,"output_tokens":3}}'
    ;;
  *)
    echo "built by the fake" > built.txt
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
    ;;
esac
"##;

/// A fake `claude` that records which skills were made available to it (the folder it is
/// given with `--add-dir`) in the file named by `NK_TEST_LISTING`, then does the work.
const CLAUDE_LISTING: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
prev=""
for a in "$@"; do
  if [ "$prev" = "--add-dir" ]; then ls "$a/.claude/skills" > "$NK_TEST_LISTING"; fi
  prev="$a"
done
echo "built by the fake" > built.txt
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01}'
"##;

/// A fake `nika` for the serve loop. Its folder is `CREW_FAKE_DIR`: it records every call
/// (arguments, then the `CREW_SERVER` and `CREW_TOKEN` it saw) and answers from files there.
/// Each call is written in one step, so a reader never sees half of one.
const NIKA_SERVE: &str = r##"#!/bin/sh
dir="$CREW_FAKE_DIR"
rec=$({ for a in "$@"; do printf '%s\037' "$a"; done; printf 'ENV=%s|%s|%s|%s\036' "${NIKA_SERVER-unset}" "${NIKA_TOKEN-unset}" "${CREW_SERVER-unset}" "${CREW_TOKEN-unset}"; }); printf '%s' "$rec" >> "$dir/calls.log"
case "$1" in
  tasks) if [ -f "$dir/closed" ]; then echo '[]'; else cat "$dir/tasks.json"; fi ;;
  members) cat "$dir/members.json" ;;
  channels) cat "$dir/channels.json" ;;
  thread) cat "$dir/thread.json" 2>/dev/null || echo '{}' ;;
  task)
    if [ "$3" = "--state" ]; then case "$4" in done|error|cancelled) touch "$dir/closed" ;; esac; fi
    echo '{}' ;;
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  ask)
    echo apr_1 >&2
    line=$(head -n 1 "$dir/answers" 2>/dev/null)
    if [ -z "$line" ]; then exec sleep 30; fi
    tail -n +2 "$dir/answers" > "$dir/answers.rest"; mv "$dir/answers.rest" "$dir/answers"
    printf '{"id":"apr_1","status":"answered","answer":"%s","answered_by":"mem_joan"}\n' "$line" ;;
  *) echo '{}' ;;
esac
"##;

pub struct Fakes {
    dir: tempfile::TempDir,
}

impl Fakes {
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

pub fn fakes() -> &'static Fakes {
    static FAKES: OnceLock<Fakes> = OnceLock::new();
    FAKES.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in [("claude-all", CLAUDE_ALL), ("claude-listing", CLAUDE_LISTING), ("crew-serve", NIKA_SERVE)] {
            let path = dir.path().join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Fakes { dir }
    })
}

pub struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn ran(cmd: &mut Command) -> Ran {
    let out = cmd.output().unwrap();
    Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The records of a fake `nika`'s `calls.log` that are whole. A call whose end has not been
/// written yet (the text does not end with the record separator) is left out.
pub fn whole_records(raw: &str) -> impl Iterator<Item = &str> {
    raw.rsplit_once('\x1e').map_or("", |(whole, _)| whole).split('\x1e').filter(|r| !r.is_empty())
}

/// Runs git in `dir` with a fixed identity and no user configuration; panics when it fails.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The names of the test's own variables (`NK_TEST_*`) in `extra_env`, joined by `:` for
/// `NK_PASS_ENV`. Empty when there are none.
pub fn pass_env_for(extra_env: &[(&str, &str)]) -> String {
    extra_env.iter().map(|(name, _)| *name).filter(|name| name.starts_with("NK_TEST_")).collect::<Vec<_>>().join(":")
}

/// A private world for one test. `HOME` is the world's own folder, so nothing outside it is
/// ever read or written.
pub struct World {
    pub dir: tempfile::TempDir,
}

impl World {
    pub fn new() -> World {
        let world = World { dir: tempfile::tempdir().unwrap() };
        for sub in ["runs", "worktrees", "personas", "missions", "repo", "room"] {
            fs::create_dir_all(world.dir.path().join(sub)).unwrap();
        }
        // The world's own room: plenty of slots and a calm Mac, so that no check waits and no test reads the memory pressure of the
        // machine it runs on.
        fs::write(world.dir.path().join("room").join("room.json"), r#"{"heavy_slots": 64, "wait_secs": 5}"#).unwrap();
        git(&world.repo(), &["init", "-q", "-b", "main"]);
        fs::write(world.repo().join("README.md"), "hello\n").unwrap();
        git(&world.repo(), &["add", "-A"]);
        git(&world.repo(), &["commit", "-q", "-m", "first"]);
        world
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn repo(&self) -> PathBuf {
        self.path().join("repo")
    }

    pub fn runs(&self) -> PathBuf {
        self.path().join("runs")
    }

    pub fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    pub fn run_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = fs::read_dir(self.runs()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        ids.sort();
        ids
    }

    /// A command for `nk` with every place inside this world and `extra_env` added. The
    /// fake `claude` is `claude`, the fake `nika` is `crew-serve`. The test's own `NK_TEST_*`
    /// variables are let through to the workers by name (`NK_PASS_ENV`).
    pub fn command(&self, claude: &str, extra_env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(NK);
        // In the world's own folder, so that nothing a fake program or `nk` writes with no folder of its own lands in the source tree
        // (the crate's folder is where cargo starts an integration test).
        cmd.current_dir(self.path())
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.path())
            .env("NK_RUNS_DIR", self.runs())
            .env("NK_WORKTREES_DIR", self.path().join("worktrees"))
            .env("NK_PERSONAS_DIR", self.path().join("personas"))
            .env("NK_CLAUDE_BIN", fakes().path(claude))
            .env("NK_CODEX_BIN", self.path().join("no-codex-here"))
            .env("NK_CREW_BIN", fakes().path("crew-serve"))
            .env("CREW_FAKE_DIR", self.path().join("crew-fake"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            // The checks of these runs take room in this world's own room (64 slots, see `World::new`) on a calm Mac, so
            // none waits and none reads the memory pressure of the machine the tests run on (a test of the room says `NK_ROOM`,
            // `NK_ROOM_DIR` and the rest itself, through `extra_env`, which is set after these).
            .env("NK_ROOM_DIR", self.path().join("room"))
            .env("NK_ROOM_SIGNALS", "fixed")
            .stdin(Stdio::null());
        let passed = pass_env_for(extra_env);
        if !passed.is_empty() {
            cmd.env("NK_PASS_ENV", passed);
        }
        for (name, value) in extra_env {
            cmd.env(name, value);
        }
        cmd
    }

    pub fn nk(&self, args: &[&str]) -> Ran {
        ran(self.command("claude-all", &[]).args(args))
    }

    pub fn nk_env(&self, claude: &str, extra_env: &[(&str, &str)], args: &[&str]) -> Ran {
        ran(self.command(claude, extra_env).args(args))
    }
}

pub fn wait_for_exit(child: &mut Child, limit: Duration) -> std::process::ExitStatus {
    let waited = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(waited.elapsed() < limit, "nk did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A child process that is killed when the test lets go of it, so a failed assertion never
/// leaves a `nk serve` running (it would keep the test's output pipe open for ever).
pub struct Kept(pub Child);

impl std::ops::Deref for Kept {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Kept {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Sends SIGINT to a child process, as Ctrl-C would.
pub fn interrupt(child: &Child) {
    let status = Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap();
    assert!(status.success());
}
