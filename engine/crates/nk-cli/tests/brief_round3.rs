//! `nk brief`, as the second outside review asked for it: the
//! program a section starts is ended at once on every way out, a section is a timeout only when the
//! deadline passed, store text cannot open a Markdown comment, and the audit file has one name and
//! is made private. The real binary in a made-up world, as in the earlier rounds (see
//! `brief_round2.rs` for why each script is run once with `warm` first).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::Value;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Once;
use std::time::{Duration, Instant};

const NK: &str = env!("CARGO_BIN_EXE_nk");
static WARM: Once = Once::new();

struct World {
    dir: tempfile::TempDir,
}

struct Ran {
    stdout: String,
    took: Duration,
}

impl World {
    fn new() -> World {
        WARM.call_once(|| {
            let _ = Command::new(NK).env_clear().env("NANIKA_NO_INJECT", "1").arg("brief").stdin(Stdio::null()).output();
        });
        let world = World { dir: tempfile::tempdir().unwrap() };
        fs::create_dir_all(world.path("runs")).unwrap();
        fs::create_dir_all(world.path("home")).unwrap();
        world
    }
    fn path(&self, rest: &str) -> PathBuf {
        self.dir.path().join(rest)
    }
    fn audit(&self) -> PathBuf {
        self.path("logs/nk-brief.jsonl")
    }
    fn nk(&self) -> Command {
        let mut command = Command::new(NK);
        command
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.path("home"))
            .env("NK_RUNS_DIR", self.path("runs"))
            .env("SCHEDULER_DB", self.path("scheduler.db"))
            .env("TRACKER_DB", self.path("tracker.db"))
            .env("OBSIDIAN_VAULT_PATH", self.path("vault"))
            .env("KB_SOCKET", self.path("kb.sock"))
            .env("KB_DATA_DIR", self.path("kbdata"))
            .env("NK_BRIEF_AUDIT", self.audit())
            .env("NK_BRIEF_TODAY", "2026-11-15");
        command
    }
    fn run(&self, command: &mut Command) -> Ran {
        command.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
        let start = Instant::now();
        let mut child = command.spawn().unwrap();
        loop {
            if child.try_wait().unwrap().is_some() {
                let mut stdout = String::new();
                child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
                return Ran { stdout, took: start.elapsed() };
            }
            assert!(start.elapsed() < Duration::from_secs(20), "nk brief did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn audit_lines(&self) -> Vec<Value> {
        fs::read_to_string(self.audit()).unwrap_or_default().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
    fn sqlite(&self, db: &Path, sql: &str) {
        let status = Command::new("sqlite3").arg(db).arg(sql).stdin(Stdio::null()).stdout(Stdio::null()).status().unwrap();
        assert!(status.success());
    }
    fn executable(&self, rel: &str, body: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("#!/bin/sh\n[ \"$1\" = warm ] && exit 0\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Command::new(&path).arg("warm").status().unwrap().success());
        path
    }
}

fn alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().unwrap().success()
}

fn gone_within(pid: &str, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Runs a stand-in `sqlite3` that starts `sleep` detached (its output sent away, so nothing holds
/// the pipes) and then ends the way `ending` says; whether the `sleep` is gone afterwards.
fn leaves_nothing_when_it_ends(ending: &str, seconds: u32) -> bool {
    let world = World::new();
    fs::write(world.path("scheduler.db"), "x").unwrap();
    let pidfile = world.path("pid");
    let script = world.executable("bin/sqlite3", &format!("sleep {seconds} >/dev/null 2>&1 &\necho $! > '{}'\n{ending}\n", pidfile.display()));
    let mut command = world.nk();
    command.env("NK_SQLITE_BIN", &script).args(["brief", "--sections", "scheduler"]);
    world.run(&mut command);
    let pid = fs::read_to_string(&pidfile).expect("the script did not run").trim().to_string();
    let gone = gone_within(&pid, Duration::from_secs(3));
    let _ = Command::new("kill").arg(&pid).stderr(Stdio::null()).status();
    gone
}

// ---------------------------------------------------------------- item 1

#[test]
fn a_program_that_ends_with_an_error_leaves_nothing_of_what_it_started() {
    assert!(leaves_nothing_when_it_ends("echo 'Error: it went wrong' >&2\nexit 1", 41), "a detached program the failing script started is still running");
}

#[test]
fn a_program_that_ends_well_leaves_nothing_of_what_it_started() {
    assert!(leaves_nothing_when_it_ends("echo '[]'", 42), "a detached program the script started is still running");
}

#[test]
fn an_error_that_says_timed_out_before_the_deadline_is_a_failure_and_not_a_timeout() {
    let world = World::new();
    fs::write(world.path("scheduler.db"), "x").unwrap();
    let script = world.executable("bin/sqlite3", "echo 'Error: timed out waiting for the lock' >&2\nexit 5");
    let mut command = world.nk();
    command.env("NK_SQLITE_BIN", &script).args(["brief", "--sections", "scheduler"]);
    let ran = world.run(&mut command);
    assert!(ran.took < Duration::from_millis(700), "it was a quick error: {:?}", ran.took);
    let section = &world.audit_lines()[0]["sections"][0];
    assert_eq!(section["result"], "failed", "{section}");
    // The program said "timed out" in its own error text: still an error, and the phrase says nothing it wrote.
    assert_eq!(section["error"].as_str().unwrap(), "Go's table answered with an error", "{section}");
}

// ---------------------------------------------------------------- item 2

#[test]
fn an_issue_title_cannot_open_a_markdown_comment_over_the_parts_that_follow() {
    let world = World::new();
    world.sqlite(
        &world.path("tracker.db"),
        "create table schema_migrations (version integer primary key, applied_at text); insert into schema_migrations values (4, 'x'); \
         create table tracker_issues_v1 (display_id text, title text, priority text, compatibility_status text, deleted_at text, assignee_subject text, created_at text); \
         insert into tracker_issues_v1 values ('ISS-1', 'Hide <!-- the rest', 'P0', 'open', null, 'a-->b', '2026-01-01'), \
           ('ISS-2', 'Close --> it <!--> and <<!-- and --->', 'P0', 'open', null, '', '2026-01-02');",
    );
    let ran = world.run(world.nk().args(["brief", "--sections", "tracker,kb"]));
    assert!(!ran.stdout.contains("<!--") && !ran.stdout.contains("-->"), "a comment marker got through: {}", ran.stdout);
    assert!(ran.stdout.contains("Hide < !-- the rest") && ran.stdout.contains("(@a-- >b)"), "the words are kept, with the markers broken: {}", ran.stdout);
    assert!(ran.stdout.contains("### Knowledge search"), "{}", ran.stdout);
}

// ---------------------------------------------------------------- item 3

#[test]
fn the_audit_file_must_be_called_nk_brief_jsonl_whatever_folder_it_is_in() {
    let world = World::new();
    let run = |target: PathBuf| {
        let mut command = world.nk();
        command.env("NK_BRIEF_AUDIT", target).args(["brief", "--sections", "kb"]);
        world.run(&mut command);
    };
    // A plain file with another name, and a new file with another name: neither is written.
    fs::write(world.path("events.jsonl"), "{\"a\":1}\n").unwrap();
    run(world.path("events.jsonl"));
    run(world.path("other.jsonl"));
    assert_eq!(fs::read_to_string(world.path("events.jsonl")).unwrap(), "{\"a\":1}\n", "another .jsonl file was appended to");
    assert!(!world.path("other.jsonl").exists());
    // The right name, in any folder, is written (the folder is made).
    run(world.path("some/where/nk-brief.jsonl"));
    assert_eq!(fs::read_to_string(world.path("some/where/nk-brief.jsonl")).unwrap().lines().count(), 1);
}

#[test]
fn an_audit_file_that_is_already_there_is_made_private_when_it_is_opened() {
    let world = World::new();
    fs::create_dir_all(world.path("logs")).unwrap();
    fs::write(world.audit(), "{\"old\":1}\n").unwrap();
    fs::set_permissions(world.audit(), fs::Permissions::from_mode(0o644)).unwrap();
    let mut command = world.nk();
    command.args(["brief", "--sections", "kb"]);
    world.run(&mut command);
    assert_eq!(fs::metadata(world.audit()).unwrap().mode() & 0o777, 0o600, "an audit file from round 1 stayed readable by others");
    assert_eq!(fs::read_to_string(world.audit()).unwrap().lines().count(), 2, "and the old line is kept");
}
