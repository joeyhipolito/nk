//! `nk brief`, the session's brief without the Go program. The real `nk` binary,
//! a made-up world in a temporary folder (runs, scheduler and tracker databases built with the
//! `sqlite3` program, a vault, a stand-in for the `kb` socket) and nothing of the person's own:
//! `HOME` and every place the brief reads are pointed into the temporary folder.
//!
//! The first time this test process starts `nk` the computer takes most of a second to let it
//! run (measured: 0.7 s for a freshly built binary), before the program's own clock starts. It
//! is not the brief's time, so the binary is started once, doing nothing, before any test times it.
//! Bounds that are not the rule itself (how cheap hundreds of runs are, how soon parallel
//! sections finish) have room for a busy Mac; the rule's own bounds (the deadline and a margin)
//! are tight on purpose.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use nk_core::{Event, EventKind, HumanAsk, Level, MissionSpec, RunOutcome, now_ms};
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Once;
use std::time::{Duration, Instant};

const NK: &str = env!("CARGO_BIN_EXE_nk");
const HEADER: &str = "## Operational Pre-flight";
/// The deadline of the brief, and the margin allowed for starting the program, printing and
/// ending a program that was late.
const DEADLINE: Duration = Duration::from_millis(800);
const MARGIN: Duration = Duration::from_millis(600);

static WARM: Once = Once::new();

/// A made-up machine for one test.
struct World {
    dir: tempfile::TempDir,
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
    took: Duration,
}

impl World {
    fn new() -> World {
        WARM.call_once(|| {
            let _ = Command::new(NK).env_clear().env("NANIKA_NO_INJECT", "1").arg("brief").stdin(Stdio::null()).output();
        });
        let world = World { dir: tempfile::tempdir().unwrap() };
        fs::create_dir_all(world.runs()).unwrap();
        fs::create_dir_all(world.path("home")).unwrap();
        world
    }
    fn path(&self, rest: &str) -> PathBuf {
        self.dir.path().join(rest)
    }
    fn runs(&self) -> PathBuf {
        self.path("runs")
    }
    fn sched_db(&self) -> PathBuf {
        self.path("scheduler.db")
    }
    fn tracker_db(&self) -> PathBuf {
        self.path("tracker.db")
    }
    fn vault(&self) -> PathBuf {
        self.path("vault")
    }
    fn audit(&self) -> PathBuf {
        self.path("logs/nk-brief.jsonl")
    }
    fn socket(&self) -> PathBuf {
        self.path("kb.sock")
    }

    /// `nk` with its environment cleared and every place pointed into this world.
    fn nk(&self) -> Command {
        let mut command = Command::new(NK);
        command
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.path("home"))
            .env("NK_RUNS_DIR", self.runs())
            .env("SCHEDULER_DB", self.sched_db())
            .env("TRACKER_DB", self.tracker_db())
            .env("OBSIDIAN_VAULT_PATH", self.vault())
            .env("KB_SOCKET", self.socket())
            .env("KB_DATA_DIR", self.path("kbdata"))
            .env("NK_BRIEF_AUDIT", self.audit())
            .env("NK_BRIEF_TODAY", "2026-11-15");
        command
    }

    /// Runs `nk brief <args>` with `stdin` as its standard input (`None`: nothing there).
    fn brief(&self, args: &[&str], stdin: Option<&str>) -> Ran {
        self.run(self.nk().arg("brief").args(args), stdin)
    }

    fn run(&self, command: &mut Command, stdin: Option<&str>) -> Ran {
        command.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        let start = Instant::now();
        let mut child = command.spawn().unwrap();
        if let Some(text) = stdin {
            child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        Ran {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            took: start.elapsed(),
        }
    }

    /// The audit lines written so far, each as JSON.
    fn audit_lines(&self) -> Vec<Value> {
        fs::read_to_string(self.audit())
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("audit line is not JSON ({e}): {line}")))
            .collect()
    }

    /// Writes a run whose events are `(minutes ago, kind)`, oldest first.
    fn write_run(&self, id: &str, events: Vec<(u64, EventKind)>) {
        let now = now_ms();
        let mut text = String::new();
        for (index, (minutes_ago, kind)) in events.into_iter().enumerate() {
            let event = Event { seq: index as u64 + 1, at_ms: now - minutes_ago * 60_000, run: id.into(), phase: None, attempt: None, kind };
            text.push_str(&serde_json::to_string(&event).unwrap());
            text.push('\n');
        }
        fs::create_dir_all(self.runs().join(id)).unwrap();
        fs::write(self.runs().join(id).join("events.jsonl"), text).unwrap();
    }

    fn sqlite(&self, db: &Path, sql: &str) {
        let status = Command::new("sqlite3").arg(db).arg(sql).stdin(Stdio::null()).status().unwrap();
        assert!(status.success(), "sqlite3 could not build the test database");
    }

    fn write_note(&self, rel: &str, text: &str) {
        let path = self.vault().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A `sqlite3` that takes far longer than the deadline, as a program in a folder of its own.
    fn slow_sqlite(&self) -> PathBuf {
        let slow = self.path("slowbin/sqlite3");
        fs::create_dir_all(slow.parent().unwrap()).unwrap();
        fs::write(&slow, "#!/bin/sh\nsleep 20\n").unwrap();
        fs::set_permissions(&slow, fs::Permissions::from_mode(0o755)).unwrap();
        slow
    }
}

fn started(title: &str) -> EventKind {
    let spec = MissionSpec { title: title.into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    EventKind::RunStarted { title: title.into(), repo: None, phases: vec![], spec, effort_recorded: false }
}

fn finished(outcome: RunOutcome) -> EventKind {
    EventKind::RunFinished { outcome }
}

fn asked(title: &str) -> EventKind {
    EventKind::HumanAsked { ask: HumanAsk { ask_id: "a1".into(), title: title.into(), detail: String::new(), options: vec!["yes".into()] } }
}

fn note() -> EventKind {
    EventKind::Note { level: Level::Info, message: "x".into() }
}

const SCHED_SCHEMA: &str = "
    create table jobs (id integer primary key autoincrement, name text not null unique, command text not null default 'true',
      schedule text not null default '', enabled integer not null default 1, schedule_type text not null default 'cron',
      next_run_at text);
    create table runs (id integer primary key autoincrement, job_id integer not null, status text not null default 'pending',
      exit_code integer, started_at text not null, duration_ms integer);";

/// One job and its runs: `(status, exit_code, minutes ago)`, oldest first.
fn job(name: &str, enabled: u8, kind: &str, runs: &[(&str, i32, u32)]) -> String {
    let mut sql = format!("insert into jobs (name, enabled, schedule_type) values ('{name}', {enabled}, '{kind}');");
    for (status, code, minutes_ago) in runs {
        sql.push_str(&format!(
            "insert into runs (job_id, status, exit_code, started_at, duration_ms) values ((select id from jobs where name = '{name}'), '{status}', {code}, strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-{minutes_ago} minutes'), 10);"
        ));
    }
    sql
}

const TRACKER_V4: &str = "
    create table schema_migrations (version integer primary key, applied_at text not null);
    insert into schema_migrations values (3, 'x'), (4, 'y');
    create table tracker_issues_v1 (display_id text, title text, priority text, compatibility_status text,
      deleted_at text, assignee_subject text, created_at text);";

const TRACKER_V3: &str = "
    create table schema_migrations (version integer primary key, applied_at text not null);
    insert into schema_migrations values (3, 'x');
    create table issues (id text, seq_id integer, title text, priority text, status text, assignee text, created_at text);";

/// A listener on the kb socket that answers `GET /health` the way the daemon does.
fn answer_health(socket: &Path) {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.0 200 OK\r\ncontent-type: text/plain\r\n\r\nok");
        }
    });
}

/// The text of one `### <title>` part.
fn part<'a>(brief: &'a str, title: &str) -> Option<&'a str> {
    let marker = format!("### {title}\n");
    let start = brief.find(&marker)? + marker.len();
    let rest = &brief[start..];
    let end = rest.find("\n### ").unwrap_or(rest.len());
    Some(rest[..end].trim())
}

fn section_result(line: &Value, name: &str) -> String {
    let sections = line["sections"].as_array().unwrap_or_else(|| panic!("no sections in {line}"));
    let found = sections.iter().find(|s| s["name"] == name).unwrap_or_else(|| panic!("no section {name} in {line}"));
    found["result"].as_str().unwrap().to_string()
}

#[test]
fn the_brief_has_the_header_and_one_part_per_section_in_the_order_runs_scheduler_tracker_notes_kb() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(30, started("Port the brief")), (29, asked("Merge it?"))]);
    world.sqlite(&world.sched_db(), &format!("{SCHED_SCHEMA}{}", job("docs-ingest", 1, "cron", &[("failure", 1, 90)])));
    world.sqlite(&world.tracker_db(), &format!("{TRACKER_V4}insert into tracker_issues_v1 values ('ISS-1', 'Fix the thing', 'P0', 'open', null, '', '2026-01-01');"));
    world.write_note("daily/2026-11-15.md", "---\ntags: [daily]\n---\n# Sunday plan\nbody\n");
    answer_health(&world.socket());

    let ran = world.brief(&[], Some(r#"{"cwd":"/work/x","hook_event_name":"SessionStart","source":"startup"}"#));
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.starts_with(&format!("{HEADER}\n\nWhat follows was read from this Mac's stores.")), "{}", ran.stdout);
    let order: Vec<&str> = ran.stdout.lines().filter(|l| l.starts_with("### ")).collect();
    assert_eq!(order, ["### Runs", "### Scheduled jobs that failed", "### Open P0/P1 issues", "### Today's note", "### Knowledge search"], "{}", ran.stdout);
    assert!(part(&ran.stdout, "Runs").unwrap().contains("Merge it?"), "{}", ran.stdout);
    assert!(part(&ran.stdout, "Scheduled jobs that failed").unwrap().contains("docs-ingest"), "{}", ran.stdout);
    assert!(part(&ran.stdout, "Open P0/P1 issues").unwrap().contains("[ISS-1] Fix the thing"), "{}", ran.stdout);
    assert!(part(&ran.stdout, "Today's note").unwrap().contains("daily/2026-11-15.md"), "{}", ran.stdout);
    assert!(part(&ran.stdout, "Knowledge search").unwrap().starts_with("kb: answering"), "{}", ran.stdout);
    assert!(ran.took < DEADLINE + MARGIN, "{:?}", ran.took);
}

#[test]
fn no_input_text_that_is_not_json_and_a_json_that_is_not_an_object_are_all_taken_calmly() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    for stdin in [None, Some(""), Some("this is not json"), Some("[1,2,3]"), Some("{\"cwd\": ")] {
        let ran = world.brief(&["--sections", "runs"], stdin);
        assert_eq!(ran.code, 0, "{stdin:?}: {}", ran.stderr);
        assert!(ran.stdout.contains("### Runs") && ran.stdout.contains("Quiet"), "{stdin:?}: {}", ran.stdout);
    }
    let lines = world.audit_lines();
    assert_eq!(lines.len(), 5, "every start leaves one audit line");
    assert_eq!(lines[0]["folder"], Value::Null, "no input names no folder");
    // How the input was read depends on the reader thread being on time on a busy Mac: it is
    // the kind it should be, or `not_read`, and never a kind that is wrong.
    let kinds: Vec<&str> = lines.iter().map(|l| l["input"].as_str().unwrap()).collect();
    for (kind, expected) in kinds.iter().zip(["none", "none", "not_json", "not_json", "not_json"]) {
        assert!(*kind == expected || *kind == "not_read", "{kinds:?}");
    }
}

#[test]
fn the_audit_line_says_when_the_folder_the_total_time_the_bytes_and_each_section() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    let ran = world.brief(&["--sections", "runs,kb"], Some(r#"{"cwd":"/work/nanika","source":"resume"}"#));
    let lines = world.audit_lines();
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    if line["input"] == "json" {
        assert_eq!(line["folder"], "/work/nanika");
        assert_eq!(line["source"], "resume");
    } else {
        assert_eq!(line["input"], "not_read", "a reader that was late on a busy Mac: {line}");
    }
    assert!(line["at_ms"].as_u64().unwrap() > 1_700_000_000_000, "{line}");
    assert!(line["at"].as_str().unwrap().ends_with('Z'), "{line}");
    assert!(line["total_ms"].is_u64(), "{line}");
    assert_eq!(line["bytes"].as_u64().unwrap() as usize, ran.stdout.len(), "{line}");
    let sections = line["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 2);
    assert!(sections.iter().all(|s| s["ms"].is_u64()), "{line}");
    assert_eq!(section_result(line, "runs"), "printed");
    assert_eq!(section_result(line, "kb"), "printed");
}

#[test]
fn a_failure_to_write_the_audit_line_is_ignored() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    // The audit file's folder cannot be made: a loose file is where it should be.
    fs::write(world.path("blocker"), "x").unwrap();
    let mut command = world.nk();
    command.env("NK_BRIEF_AUDIT", world.path("blocker/sub/audit.jsonl")).args(["brief", "--sections", "runs"]);
    let ran = world.run(&mut command, None);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("Quiet"), "{}", ran.stdout);
}

#[test]
fn nanika_no_inject_prints_nothing_writes_no_audit_line_and_exits_zero() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    let ran = world.run(world.nk().env("NANIKA_NO_INJECT", "1").arg("brief"), None);
    assert_eq!((ran.code, ran.stdout.as_str()), (0, ""), "{}", ran.stderr);
    assert!(!world.audit().exists(), "the switch means nothing happens");
    let ran = world.run(world.nk().env("NANIKA_NO_INJECT", "0").arg("brief"), None);
    assert!(ran.stdout.contains("Quiet"), "only a value of 1 switches it off: {}", ran.stdout);
}

#[test]
fn sections_chooses_which_parts_are_printed_and_the_order_stays_the_same() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    answer_health(&world.socket());
    let ran = world.brief(&["--sections", "kb,runs"], None);
    let order: Vec<&str> = ran.stdout.lines().filter(|l| l.starts_with("### ")).collect();
    assert_eq!(order, ["### Runs", "### Knowledge search"], "{}", ran.stdout);
    let lines = world.audit_lines();
    let names: Vec<&str> = lines[0]["sections"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["runs", "kb"], "a section that was not asked for is not run: {}", lines[0]);
}

#[test]
fn max_bytes_leaves_whole_sections_out_from_the_end_and_never_cuts_a_line() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    world.sqlite(&world.sched_db(), &format!("{SCHED_SCHEMA}{}", job("nightly", 1, "cron", &[("failure", 1, 90)])));
    answer_health(&world.socket());
    let full = world.brief(&[], None).stdout;
    assert!(full.contains("### Knowledge search") && full.contains("### Scheduled jobs that failed"), "{full}");

    let without_kb = full.find("### Knowledge search").unwrap();
    let limit = without_kb.to_string();
    let ran = world.brief(&["--max-bytes", &limit], None);
    assert!(ran.stdout.len() <= without_kb, "{} bytes over {without_kb}", ran.stdout.len());
    assert!(ran.stdout.contains("### Scheduled jobs that failed") && !ran.stdout.contains("Knowledge search"), "{}", ran.stdout);

    let tiny = world.brief(&["--max-bytes", "60"], None);
    assert!(tiny.stdout.len() <= 60, "{}", tiny.stdout);
    for line in tiny.stdout.lines() {
        assert!(full.contains(line), "a line was cut: {line:?}");
    }
    let lines = world.audit_lines();
    assert_eq!(section_result(&lines[1], "kb"), "left_out_for_size", "{}", lines[1]);
    assert_eq!(lines[1]["bytes"].as_u64().unwrap() as usize, ran.stdout.len());
}

#[test]
fn a_section_that_has_not_answered_by_the_deadline_is_left_out_and_recorded_as_timed_out() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    world.sqlite(&world.sched_db(), &format!("{SCHED_SCHEMA}{}", job("nightly", 1, "cron", &[("failure", 1, 90)])));
    world.sqlite(&world.tracker_db(), &format!("{TRACKER_V4}insert into tracker_issues_v1 values ('ISS-1', 'Fix', 'P0', 'open', null, '', '2026-01-01');"));
    answer_health(&world.socket());

    let ran = world.run(world.nk().env("NK_SQLITE_BIN", world.slow_sqlite()).arg("brief"), None);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.took >= Duration::from_millis(700), "the brief waited for the deadline: {:?}", ran.took);
    assert!(ran.took < DEADLINE + MARGIN, "the brief came after {:?}", ran.took);
    assert!(ran.stdout.contains("Quiet") && ran.stdout.contains("kb: answering"), "what had answered is printed: {}", ran.stdout);
    assert!(!ran.stdout.contains("Scheduled jobs") && !ran.stdout.contains("Open P0/P1"), "{}", ran.stdout);
    let lines = world.audit_lines();
    assert_eq!(section_result(&lines[0], "scheduler"), "timed_out", "{}", lines[0]);
    assert_eq!(section_result(&lines[0], "tracker"), "timed_out", "{}", lines[0]);
    assert_eq!(section_result(&lines[0], "runs"), "printed", "{}", lines[0]);
    assert!(lines[0]["total_ms"].as_u64().unwrap() < 800 + 300, "{}", lines[0]);
}

#[test]
fn the_deadline_flag_moves_the_deadline() {
    let world = World::new();
    world.sqlite(&world.sched_db(), &format!("{SCHED_SCHEMA}{}", job("nightly", 1, "cron", &[("failure", 1, 90)])));
    let ran = world.run(world.nk().env("NK_SQLITE_BIN", world.slow_sqlite()).args(["brief", "--sections", "scheduler", "--deadline-ms", "150"]), None);
    assert!(ran.took < Duration::from_millis(150) + MARGIN, "{:?}", ran.took);
    assert_eq!(section_result(&world.audit_lines()[0], "scheduler"), "timed_out");
}

#[test]
fn a_store_that_is_missing_makes_its_section_empty_and_the_rest_prints() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    // No scheduler database, no tracker database, no vault, nothing on the kb socket.
    let ran = world.brief(&[], None);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("### Runs") && ran.stdout.contains("Quiet"), "{}", ran.stdout);
    assert!(ran.stdout.contains("kb: not answering"), "{}", ran.stdout);
    for gone in ["Scheduled jobs", "Open P0/P1", "Today's note"] {
        assert!(!ran.stdout.contains(gone), "{gone} should be empty: {}", ran.stdout);
    }
    let lines = world.audit_lines();
    for name in ["scheduler", "tracker", "notes"] {
        assert_eq!(section_result(&lines[0], name), "empty", "{}", lines[0]);
    }
    assert_eq!(section_result(&lines[0], "kb"), "printed");
}

#[test]
fn a_database_that_is_not_a_database_is_a_failed_section_not_a_failed_start() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    fs::write(world.sched_db(), "this is not a database at all, but it is long enough to be read as one").unwrap();
    let ran = world.brief(&[], None);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("Quiet"), "{}", ran.stdout);
    let lines = world.audit_lines();
    assert_eq!(section_result(&lines[0], "scheduler"), "failed", "{}", lines[0]);
    // One of the fixed phrases: nothing sqlite3 wrote and no path (the audit used to carry "sqlite3 failed on <path>: ...").
    assert_eq!(lines[0]["sections"][1]["error"].as_str().unwrap(), "Go's table answered with an error", "{}", lines[0]);
}

#[test]
fn an_empty_world_prints_nothing_at_all_and_still_exits_zero() {
    let world = World::new();
    fs::remove_dir_all(world.runs()).unwrap();
    let ran = world.brief(&["--sections", "runs,scheduler,tracker,notes"], None);
    assert_eq!((ran.code, ran.stdout.as_str()), (0, ""), "{}", ran.stderr);
    assert_eq!(world.audit_lines().len(), 1);
}

#[test]
fn bad_flags_and_bad_values_never_fail_the_start_and_are_noted_in_the_audit_line() {
    let world = World::new();
    world.write_run("run_0001-aaaa", vec![(5, started("Quiet"))]);
    for args in [&["--bogus"][..], &["--max-bytes", "lots"], &["--deadline-ms"], &["--sections", "nonsense"], &["stray", "words"]] {
        let ran = world.brief(args, None);
        assert_eq!(ran.code, 0, "{args:?}: {}", ran.stderr);
    }
    let ran = world.brief(&["--max-bytes", "lots"], None);
    assert!(ran.stdout.contains("Quiet"), "a value that is not a number means the default: {}", ran.stdout);
    let lines = world.audit_lines();
    assert!(lines[0]["problems"].as_array().unwrap()[0].as_str().unwrap().contains("--bogus"), "{}", lines[0]);
}

#[test]
fn the_runs_folder_comes_from_the_flag_before_the_variable_and_a_missing_home_does_not_stop_it() {
    let world = World::new();
    let other = world.path("other-runs");
    fs::create_dir_all(&other).unwrap();
    world.write_run("run_0001-aaaa", vec![(5, started("From the variable"))]);
    let mut command = world.nk();
    command.env_remove("HOME").arg("--runs-dir").arg(&other).arg("brief").args(["--sections", "runs"]);
    let ran = world.run(&mut command, None);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout, "", "the flag's folder has no runs: {}", ran.stdout);

    let mut command = world.nk();
    command.env_remove("HOME").args(["brief", "--sections", "runs"]);
    let ran = world.run(&mut command, None);
    assert!(ran.stdout.contains("From the variable"), "no home, but the variable names the folder: {}", ran.stdout);
}

#[test]
fn the_runs_part_shows_what_has_no_end_what_waits_and_what_failed_but_not_what_is_done() {
    let world = World::new();
    let failed = |why: &str| finished(RunOutcome::Failed { phase: Some("build".into()), why: nk_core::FailReason::WorkerFailed { detail: why.into() } });
    world.write_run("run_0001-done", vec![(50, started("Accepted one")), (40, finished(RunOutcome::Accepted))]);
    world.write_run("run_0002-cancelled", vec![(50, started("Cancelled one")), (40, finished(RunOutcome::Cancelled))]);
    world.write_run("run_0003-old-failure", vec![(60 * 30, started("Old failure")), (60 * 30 - 5, failed("long ago"))]);
    world.write_run("run_0004-recent-failure", vec![(200, started("Recent failure")), (190, failed("boom"))]);
    world.write_run("run_0005-open", vec![(8, started("Open now")), (2, note())]);
    world.write_run("run_0006-stale", vec![(60 * 5 + 10, started("Dead one")), (60 * 5, note())]);
    world.write_run("run_0007-waiting", vec![(20, started("Needs you")), (15, asked("Ship it?"))]);
    let ran = world.brief(&["--sections", "runs"], None);
    let runs = part(&ran.stdout, "Runs").unwrap_or_else(|| panic!("{}", ran.stdout));
    assert!(!runs.contains("Accepted one") && !runs.contains("Cancelled one") && !runs.contains("Old failure"), "{runs}");
    let lines: Vec<&str> = runs.lines().collect();
    assert_eq!(lines.len(), 4, "{runs}");
    assert!(lines[0].contains("Needs you") && lines[0].contains("Ship it?"), "newest first, with the question: {runs}");
    assert!(lines[1].contains("Dead one") && lines[1].contains("5h") && lines[1].contains("may be dead"), "a stale run says how long it has been quiet: {runs}");
    assert!(lines[2].contains("Open now") && lines[2].contains("2m") && lines[2].contains("no end yet"), "{runs}");
    assert!(lines[3].contains("Recent failure") && lines[3].contains("boom"), "{runs}");
}

#[test]
fn the_scheduler_part_lists_enabled_jobs_whose_last_run_failed_and_leaves_out_the_rest() {
    let world = World::new();
    let mut sql = String::from(SCHED_SCHEMA);
    sql += &job("fails-now", 1, "cron", &[("success", 0, 600), ("failure", 1, 90)]);
    sql += &job("times-out", 1, "every", &[("timeout", -1, 30)]);
    sql += &job("recovered", 1, "cron", &[("failure", 1, 600), ("success", 0, 90)]);
    sql += &job("disabled-and-failed", 0, "cron", &[("failure", 1, 90)]);
    sql += &job("stops-on-purpose", 1, "random", &[("failure", 2, 90)]);
    sql += &job("random-really-fails", 1, "random", &[("failure", 1, 90)]);
    sql += &job("cron-exit-two", 1, "cron", &[("failure", 2, 90)]);
    sql += &job("never-ran", 1, "cron", &[]);
    world.sqlite(&world.sched_db(), &sql);
    let ran = world.brief(&["--sections", "scheduler"], None);
    let body = part(&ran.stdout, "Scheduled jobs that failed").unwrap_or_else(|| panic!("{}", ran.stdout));
    for listed in ["fails-now", "times-out", "random-really-fails", "cron-exit-two"] {
        assert!(body.contains(listed), "{listed} missing: {body}");
    }
    for left_out in ["recovered", "disabled-and-failed", "stops-on-purpose", "never-ran"] {
        assert!(!body.contains(left_out), "{left_out} should not be there: {body}");
    }
    assert!(body.contains("timed out") && body.contains("exit 1"), "{body}");
    assert!(body.contains("fails-now: failed (exit 1), 2h ago") || body.contains("fails-now: failed (exit 1), 1h ago"), "{body}");
}

#[test]
fn the_scheduler_part_shows_ten_jobs_at_most() {
    let world = World::new();
    let mut sql = String::from(SCHED_SCHEMA);
    for n in 0..14 {
        sql += &job(&format!("job-{n:02}"), 1, "cron", &[("failure", 1, 10 + n)]);
    }
    world.sqlite(&world.sched_db(), &sql);
    let ran = world.brief(&["--sections", "scheduler"], None);
    let body = part(&ran.stdout, "Scheduled jobs that failed").unwrap();
    assert_eq!(body.lines().filter(|l| l.starts_with("- ")).count(), 11, "ten jobs and a line for the rest: {body}");
    assert!(body.contains("showing 10 of 14"), "{body}");
    assert!(body.lines().next().unwrap().contains("job-00"), "the most recent failure comes first: {body}");
}

#[test]
fn the_tracker_part_lists_open_p0_and_p1_issues_ten_at_most_with_how_many_there_are() {
    let world = World::new();
    let mut sql = String::from(TRACKER_V4);
    for n in 0..13 {
        let priority = if n % 2 == 0 { "P1" } else { "P0" };
        sql += &format!("insert into tracker_issues_v1 values ('ISS-{n}', 'Issue {n}', '{priority}', 'open', null, '{}', '2026-01-{:02}');", if n == 0 { "joan" } else { "" }, n + 1);
    }
    sql += "insert into tracker_issues_v1 values ('ISS-90', 'Closed', 'P0', 'done', null, '', '2026-01-01');";
    sql += "insert into tracker_issues_v1 values ('ISS-91', 'Deleted', 'P0', 'open', '2026-02-01', '', '2026-01-01');";
    sql += "insert into tracker_issues_v1 values ('ISS-92', 'Low', 'P2', 'open', null, '', '2026-01-01');";
    world.sqlite(&world.tracker_db(), &sql);
    let ran = world.brief(&["--sections", "tracker"], None);
    let body = part(&ran.stdout, "Open P0/P1 issues").unwrap_or_else(|| panic!("{}", ran.stdout));
    let issues: Vec<&str> = body.lines().filter(|l| l.starts_with("- [ISS-")).collect();
    assert_eq!(issues.len(), 10, "{body}");
    assert!(issues[0].starts_with("- [ISS-1]"), "P0 comes first, the oldest first: {body}");
    assert!(body.contains("showing 10 of 13"), "{body}");
    assert!(!body.contains("Closed") && !body.contains("Deleted") && !body.contains("Low"), "{body}");
    assert!(body.contains("[ISS-0] Issue 0 (@joan)"), "an assignee is shown: {body}");
}

#[test]
fn the_tracker_part_reads_the_older_v3_layout_too() {
    let world = World::new();
    let sql = format!("{TRACKER_V3}insert into issues values ('abc', 7, 'Old layout', 'P1', 'open', '', '2026-01-01');insert into issues values ('def', null, 'No number', 'P0', 'open', '', '2026-01-01');");
    world.sqlite(&world.tracker_db(), &sql);
    let ran = world.brief(&["--sections", "tracker"], None);
    let body = part(&ran.stdout, "Open P0/P1 issues").unwrap_or_else(|| panic!("{}", ran.stdout));
    assert!(body.contains("[TRK-7] Old layout") && body.contains("[def] No number"), "{body}");
    assert!(!body.contains("showing"), "{body}");
}

#[test]
fn a_tracker_schema_that_is_not_v3_or_v4_is_a_failed_section() {
    let world = World::new();
    world.sqlite(&world.tracker_db(), "create table schema_migrations (version integer primary key, applied_at text); insert into schema_migrations values (9, 'x');");
    let ran = world.brief(&["--sections", "tracker"], None);
    assert_eq!((ran.code, ran.stdout.as_str()), (0, ""), "{}", ran.stderr);
    let lines = world.audit_lines();
    assert_eq!(section_result(&lines[0], "tracker"), "failed");
    assert!(lines[0]["sections"][0]["error"].as_str().unwrap().contains("unsupported tracker schema v9"), "{}", lines[0]);
}

#[test]
fn the_notes_part_is_todays_note_with_its_first_heading_and_nothing_when_there_is_none() {
    let world = World::new();
    world.write_note("daily/2026-11-14.md", "# Yesterday\n");
    let ran = world.brief(&["--sections", "notes"], None);
    assert_eq!(ran.stdout, "", "yesterday's note is not today's: {}", ran.stdout);

    world.write_note("daily/2026-11-15.md", "---\ntitle: x\n---\n\nintro text\n# The plan for today\n## not this\n");
    let ran = world.brief(&["--sections", "notes"], None);
    assert_eq!(part(&ran.stdout, "Today's note").unwrap(), "today: daily/2026-11-15.md — \"The plan for today\"", "{}", ran.stdout);

    world.write_note("daily/2026-11-15.md", "no heading at all\n");
    let ran = world.brief(&["--sections", "notes"], None);
    assert_eq!(part(&ran.stdout, "Today's note").unwrap(), "today: daily/2026-11-15.md", "{}", ran.stdout);
}

#[test]
fn without_a_set_date_today_is_this_computers_own_date() {
    let world = World::new();
    let date = |args: &[&str]| String::from_utf8_lossy(&Command::new("date").args(args).output().unwrap().stdout).trim().to_string();
    // A note for today and one for tomorrow, so that the test cannot fail by crossing midnight
    // between its own question and the program's.
    world.write_note(&format!("daily/{}.md", date(&["+%Y-%m-%d"])), "# Real today\n");
    world.write_note(&format!("daily/{}.md", date(&["-v+1d", "+%Y-%m-%d"])), "# Real today\n");
    let mut command = world.nk();
    command.env_remove("NK_BRIEF_TODAY").args(["brief", "--sections", "notes"]);
    let ran = world.run(&mut command, None);
    assert!(ran.stdout.contains("Real today"), "{}", ran.stdout);
}

#[test]
fn the_vault_is_found_in_the_obsidian_config_file_when_the_variable_is_not_set() {
    let world = World::new();
    world.write_note("daily/2026-11-15.md", "# From the config\n");
    let config_dir = world.path("obsidian-config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("config"), format!("# comment\nother_key = nope\nvault_path = {}\n", world.vault().display())).unwrap();
    let mut command = world.nk();
    command.env_remove("OBSIDIAN_VAULT_PATH").env("OBSIDIAN_CONFIG_DIR", &config_dir).args(["brief", "--sections", "notes"]);
    let ran = world.run(&mut command, None);
    assert!(ran.stdout.contains("From the config"), "{}", ran.stdout);
}

#[test]
fn the_kb_line_says_answering_or_not_answering_and_how_old_the_mirror_is() {
    let world = World::new();
    fs::create_dir_all(world.path("kbdata")).unwrap();
    fs::write(world.path("kbdata/index.db"), "x").unwrap();
    let quiet = world.brief(&["--sections", "kb"], None);
    let line = part(&quiet.stdout, "Knowledge search").unwrap();
    assert_eq!(line.lines().count(), 1, "{}", quiet.stdout);
    assert_eq!(line, "kb: not answering (mirror 0m old)", "{}", quiet.stdout);

    answer_health(&world.socket());
    let loud = world.brief(&["--sections", "kb"], None);
    assert_eq!(part(&loud.stdout, "Knowledge search").unwrap(), "kb: answering (mirror 0m old)", "{}", loud.stdout);
}

#[test]
fn a_kb_socket_that_accepts_and_never_answers_costs_three_hundred_milliseconds_at_most() {
    let world = World::new();
    let listener = UnixListener::bind(world.socket()).unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    let ran = world.brief(&["--sections", "kb"], None);
    assert!(ran.took < Duration::from_millis(300) + MARGIN, "{:?}", ran.took);
    assert!(ran.stdout.contains("kb: not answering"), "{}", ran.stdout);
}

#[test]
fn a_few_hundred_runs_stay_cheap() {
    let world = World::new();
    for n in 0..400 {
        let id = format!("run_{n:04}-bulk");
        let mut events = vec![(1000 + n as u64, started(&format!("Bulk {n}")))];
        for k in 0..30 {
            events.push((900 + n as u64 - k, EventKind::Note { level: Level::Info, message: "x".repeat(400) }));
        }
        events.push((10, finished(RunOutcome::Accepted)));
        world.write_run(&id, events);
    }
    world.write_run("run_9999-live", vec![(3, started("The live one"))]);
    let ran = world.brief(&["--sections", "runs"], None);
    assert!(ran.took < Duration::from_millis(3000), "{:?}", ran.took);
    assert!(ran.stdout.contains("The live one") && !ran.stdout.contains("Bulk"), "{}", ran.stdout);
}

// ---------------------------------------------------------------- after the scheduler is switched

/// `seconds_from_now` seconds from now, as the scheduler writes a time: `2026-11-15T05:30:47Z` (UTC). Worked out from the
/// day count since 1970 (the civil-date algorithm), so the test needs no date library.
fn utc(seconds_from_now: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64);
    let at = now + seconds_from_now;
    let (days, second_of_day) = (at.div_euclid(86_400), at.rem_euclid(86_400));
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", second_of_day / 3_600, second_of_day % 3_600 / 60, second_of_day % 60)
}

/// A stand-in `nk-sched` that prints what the real one printed for a scratch folder (one job that
/// exits 3, one that succeeded, one that never ran). Its times are relative to now (a failure and a
/// success a few minutes ago, the next runs in the future), so that the test says the same on any day:
/// the job that failed is newer than Go's failure of the same job, which is written 600 minutes before now.
fn stand_in_nk_sched(world: &World) -> PathBuf {
    let script = world.path("nk-sched");
    let body = r#"#!/bin/sh
cat <<'END'
{
  "items": [
    {"id": 1, "name": "backup-notes", "schedule": "0 3 * * *", "enabled": true, "last_run": "@FAILED_AT@", "next_run": "@TOMORROW@", "last_exit_code": 3, "last_status": "failure"},
    {"id": 2, "name": "fine-job", "schedule": "1h", "enabled": true, "last_run": "@SUCCEEDED_AT@", "next_run": "@SOON@", "last_exit_code": 0, "last_status": "success"},
    {"id": 3, "name": "never-ran", "schedule": "0 4 * * *", "enabled": true, "last_run": null, "next_run": "@TOMORROW@", "last_exit_code": null, "last_status": null}
  ],
  "count": 3
}
END
"#
    .replace("@FAILED_AT@", &utc(-5 * 60))
    .replace("@SUCCEEDED_AT@", &utc(-4 * 60))
    .replace("@TOMORROW@", &utc(24 * 3_600))
    .replace("@SOON@", &utc(3_600));
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// Starts a program written a moment ago once, so that the computer's first look at it (most of a second) is not in what is timed.
fn warm(program: &Path) {
    let _ = Command::new(program).stdin(Stdio::null()).output();
}

fn scheduler_part(world: &World, with_new_jobs: bool, program: &Path) -> String {
    let folder = world.path("sched");
    fs::create_dir_all(folder.join("jobs")).unwrap();
    if with_new_jobs {
        fs::write(folder.join("jobs/backup-notes.json"), "{}").unwrap();
    }
    warm(program);
    // The brief's own default deadline: the section has to be quick enough for it.
    let ran = world.run(world.nk().env("NK_SCHED_DIR", &folder).env("NK_SCHED_BIN", program).args(["brief", "--sections", "scheduler"]), None);
    part(&ran.stdout, "Scheduled jobs that failed")
        .unwrap_or_else(|| panic!("stdout {:?}, stderr {:?}, took {:?}, audit {:?}", ran.stdout, ran.stderr, ran.took, fs::read_to_string(world.audit())))
        .to_string()
}

#[test]
fn once_the_new_schedulers_folder_holds_jobs_its_failed_jobs_are_read_beside_go_s() {
    let world = World::new();
    let mut sql = String::from(SCHED_SCHEMA);
    sql += &job("go-only", 1, "cron", &[("failure", 1, 90)]);
    sql += &job("backup-notes", 1, "cron", &[("failure", 1, 600)]);
    world.sqlite(&world.sched_db(), &sql);
    let program = stand_in_nk_sched(&world);
    let body = scheduler_part(&world, true, &program);
    assert_eq!(body.matches("backup-notes").count(), 1, "a job both hold is printed once: {body}");
    assert!(body.contains("backup-notes: failed (exit 3),"), "the new scheduler's word: {body}");
    assert!(body.contains("go-only: failed (exit 1)"), "{body}");
    assert!(!body.contains("fine-job") && !body.contains("never-ran"), "{body}");
}

#[test]
fn while_the_new_schedulers_jobs_folder_is_empty_only_go_s_table_is_read_and_the_program_is_not_asked() {
    let world = World::new();
    let mut sql = String::from(SCHED_SCHEMA);
    sql += &job("go-only", 1, "cron", &[("failure", 1, 90)]);
    world.sqlite(&world.sched_db(), &sql);
    let program = stand_in_nk_sched(&world);
    let body = scheduler_part(&world, false, &program);
    assert!(body.contains("go-only") && !body.contains("backup-notes"), "{body}");
}

#[test]
fn a_new_scheduler_program_that_is_not_there_is_one_line_and_the_brief_still_succeeds() {
    let world = World::new();
    let mut sql = String::from(SCHED_SCHEMA);
    sql += &job("go-only", 1, "cron", &[("failure", 1, 90)]);
    world.sqlite(&world.sched_db(), &sql);
    let folder = world.path("sched");
    fs::create_dir_all(folder.join("jobs")).unwrap();
    fs::write(folder.join("jobs/a.json"), "{}").unwrap();
    let ran = world.run(world.nk().env("NK_SCHED_DIR", &folder).env("NK_SCHED_BIN", world.path("no-such-program-SECRETPATH")).args(["brief", "--sections", "scheduler"]), None);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let body = part(&ran.stdout, "Scheduled jobs that failed").unwrap_or_else(|| panic!("{}", ran.stdout));
    assert!(body.contains("go-only"), "{body}");
    assert!(body.contains("- _(the new scheduler could not be read)_"), "{body}");
    assert!(!ran.stdout.contains("SECRETPATH") && !ran.stdout.contains("cannot run"), "no path and no program text in the brief: {}", ran.stdout);
    // What went wrong is in the audit record, for the person who looks.
    let audit: Value = serde_json::from_str(fs::read_to_string(world.audit()).unwrap().lines().last().unwrap()).unwrap();
    let section = audit["sections"].as_array().unwrap().iter().find(|s| s["name"] == "scheduler").unwrap();
    let detail = section["detail"].as_array().unwrap_or_else(|| panic!("{audit}"));
    assert!(detail.iter().any(|d| d.as_str().is_some_and(|d| d == "the new scheduler could not be started")), "{audit}");
}

/// A stand-in for `sqlite3` that waits `seconds` and answers with one failed job of Go's.
fn slow_sqlite(world: &World, seconds: f32) -> PathBuf {
    let script = world.path("slow-sqlite3");
    fs::write(&script, format!("#!/bin/sh\nsleep {seconds}\necho '[{{\"name\": \"go-one\", \"enabled\": 1, \"kind\": \"cron\", \"status\": \"failure\", \"exit_code\": 2, \"age_s\": 120}}]'\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[test]
fn the_scheduler_part_with_two_slow_readers_still_finishes_inside_the_default_deadline_because_they_run_together() {
    let world = World::new();
    world.sqlite(&world.sched_db(), "create table jobs (a); ");
    let sqlite = slow_sqlite(&world, 0.45);
    let folder = world.path("sched");
    fs::create_dir_all(folder.join("jobs")).unwrap();
    fs::write(folder.join("jobs/a.json"), "{}").unwrap();
    let program = world.path("nk-sched");
    fs::write(&program, "#!/bin/sh\nsleep 0.45\ncat <<'END'\n{\"items\": [{\"name\": \"new-one\", \"schedule\": \"5m\", \"enabled\": true, \"last_run\": \"2020-01-01T00:00:00Z\", \"last_exit_code\": 1, \"last_status\": \"failure\"}], \"count\": 1}\nEND\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    warm(&sqlite);
    warm(&program);
    // 450 ms each, 800 ms to do it in: only both at once fit.
    let ran = world.run(world.nk().env("NK_SQLITE_BIN", &sqlite).env("NK_SCHED_DIR", &folder).env("NK_SCHED_BIN", &program).args(["brief", "--sections", "scheduler"]), None);
    let body = part(&ran.stdout, "Scheduled jobs that failed").unwrap_or_else(|| panic!("stdout {:?}, took {:?}, audit {:?}", ran.stdout, ran.took, fs::read_to_string(world.audit())));
    assert!(body.contains("go-one") && body.contains("new-one"), "{body}");
}

#[test]
fn the_real_nk_sched_beside_nk_is_read_without_changing_a_file_of_its_folder() {
    // `nk-sched` is not built by this crate's own tests: it has to sit beside `nk` and be new enough to
    // know `--read-only`, and the test fails with a sentence that says so when it does not.
    let beside = Path::new(NK).parent().unwrap().join("nk-sched");
    let probe = tempfile::tempdir().unwrap();
    let knows_read_only = beside.is_file()
        && Command::new(&beside).arg("--dir").arg(probe.path().join("p")).args(["as-scheduler", "query", "items", "--json", "--read-only"]).stdin(Stdio::null()).output().is_ok_and(|o| o.status.success());
    // Not a skip: a test that returns without checking the rule would pass as if it had.
    assert!(
        knows_read_only,
        "build nk-sched first: there is no nk-sched beside {NK} that knows `--read-only` (run `cargo build -p nk-sched`); this test checks that the brief changes nothing in the scheduler's folder and cannot pass without it"
    );
    let world = World::new();
    let folder = world.path("sched");
    // The folder a job runs in.
    fs::create_dir_all(world.path("home/.alluka")).unwrap();
    let nk_sched = |args: &[&str]| Command::new(&beside).arg("--dir").arg(&folder).args(args).env("HOME", world.path("home")).stdin(Stdio::null()).output().unwrap();
    assert!(nk_sched(&["add", "backup-notes", "--command", "exit 3", "--cron", "0 3 * * *"]).status.success());
    // The job fails, so `run` says so with its own exit status.
    let ran_once = nk_sched(&["run", "backup-notes"]);
    let said = format!("{}{}", String::from_utf8_lossy(&ran_once.stdout), String::from_utf8_lossy(&ran_once.stderr));
    assert!(said.contains("failed (exit 3)"), "{said}");
    // A job file from before ids existed: the ordinary query would number it, and the read must not.
    let path = folder.join("jobs/backup-notes.json");
    let mut job: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    job.as_object_mut().unwrap().remove("id");
    fs::write(&path, serde_json::to_vec_pretty(&job).unwrap()).unwrap();
    let snapshot = |dir: &Path| {
        let mut all = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(next) = stack.pop() {
            for entry in fs::read_dir(&next).unwrap() {
                let p = entry.unwrap().path();
                let meta = fs::metadata(&p).unwrap();
                if meta.is_dir() {
                    stack.push(p.clone());
                    all.push((p, Vec::new(), meta.modified().unwrap()));
                } else {
                    all.push((p.clone(), fs::read(&p).unwrap(), meta.modified().unwrap()));
                }
            }
        }
        all.sort();
        all
    };
    let before = snapshot(&folder);
    warm(&beside);
    let ran = world.run(world.nk().env("NK_SCHED_DIR", &folder).args(["brief", "--sections", "scheduler", "--deadline-ms", "5000"]), None);
    let body = part(&ran.stdout, "Scheduled jobs that failed").unwrap_or_else(|| panic!("stdout {:?}, audit {:?}", ran.stdout, fs::read_to_string(world.audit())));
    assert!(body.contains("backup-notes: failed (exit 3)"), "{body}");
    assert_eq!(snapshot(&folder), before, "the brief changed the scheduler's folder");
}
