//! The brief's scheduler section. Each test builds a
//! made-up machine in a temporary folder: Go's table through the `sqlite3` program, the new
//! scheduler's folder, and stand-in programs for `nk-sched` (and, where the time matters, for
//! `sqlite3`) that write down how they were asked.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::Ctx;
use super::sched::scheduler;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A made-up machine for one test.
struct Machine {
    dir: tempfile::TempDir,
}

/// A job as the new scheduler's answer carries it: name, last status, exit code, minutes since its last run.
struct NewJob(&'static str, Option<&'static str>, i32, u32);

fn sqlite(args: &[&str]) -> String {
    let out = Command::new("sqlite3").args(args).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// The time `minutes` ago in the form `nk-sched` writes it.
fn utc_ago(minutes: u32) -> String {
    sqlite(&[":memory:", &format!("select strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-{minutes} minutes')")])
}

impl Machine {
    fn new() -> Self {
        Self { dir: tempfile::tempdir().unwrap() }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Go's table: (name, status, exit code, minutes since the run) for each job, all enabled, schedule type cron.
    fn go(&self, rows: &[(&str, &str, i32, u32)]) -> PathBuf {
        let db = self.path("go.db");
        let mut sql = String::from(
            "create table jobs (id integer primary key, name text, enabled integer, schedule_type text); \
             create table runs (id integer primary key, job_id integer, status text, exit_code integer, started_at text);",
        );
        for (i, (name, status, code, minutes)) in rows.iter().enumerate() {
            let id = i + 1;
            sql += &format!("insert into jobs values ({id}, '{name}', 1, 'cron'); insert into runs values ({id}, {id}, '{status}', {code}, datetime('now', '-{minutes} minutes'));");
        }
        sqlite(&[db.to_str().unwrap(), &sql]);
        db
    }

    /// The new scheduler's folder holding `files` in its `jobs` folder.
    fn sched_folder(&self, files: &[&str]) -> PathBuf {
        let folder = self.path("sched");
        std::fs::create_dir_all(folder.join("jobs")).unwrap();
        for file in files {
            std::fs::write(folder.join("jobs").join(file), "{}").unwrap();
        }
        folder
    }

    fn items_json(jobs: &[NewJob]) -> String {
        let items: Vec<String> = jobs
            .iter()
            .map(|NewJob(name, status, code, minutes)| match status {
                Some(status) => format!(
                    r#"{{"name": "{name}", "schedule": "5m", "enabled": true, "last_run": "{}", "last_exit_code": {code}, "last_status": "{status}"}}"#,
                    utc_ago(*minutes)
                ),
                None => format!(r#"{{"name": "{name}", "schedule": "5m", "enabled": true, "last_run": null, "last_exit_code": null, "last_status": null}}"#),
            })
            .collect();
        format!(r#"{{"items": [{}], "count": {}}}"#, items.join(","), items.len())
    }

    /// A stand-in program: it writes its arguments to `<name>.args` and its own process number to
    /// `<name>.pid`, waits `seconds`, prints `stdout` and `stderr` and exits `code`.
    fn program(&self, name: &str, seconds: f32, stdout: &str, stderr: &str, code: i32) -> PathBuf {
        self.script(name, seconds, stdout, stderr, code, false)
    }

    /// [`Machine::program`] that, when `with_child`, also starts a `sleep 60` of its own first and
    /// writes that child's process number to `<name>.pid` (the late-program tests look for it).
    fn script(&self, name: &str, seconds: f32, stdout: &str, stderr: &str, code: i32, with_child: bool) -> PathBuf {
        let script = self.path(name);
        let child = if with_child { format!("sleep 60 </dev/null >/dev/null 2>&1 &\necho $! > '{}'\n", self.path(&format!("{name}.pid")).display()) } else { String::new() };
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = --warm ]; then exit 0; fi\necho \"$*\" > '{args}'\n{child}sleep {seconds}\ncat <<'END_OUT'\n{stdout}\nEND_OUT\ncat >&2 <<'END_ERR'\n{stderr}\nEND_ERR\nexit {code}\n",
            args = self.path(&format!("{name}.args")).display(),
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn asked(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(&format!("{name}.args"))).ok().map(|text| text.trim().to_string())
    }

    fn ctx(&self, sched: &Path, program: &Path, go_db: &Path, sqlite_program: Option<&Path>, deadline: Duration) -> Ctx {
        let vars: HashMap<String, String> = [
            ("NK_SCHED_DIR", sched.display().to_string()),
            ("NK_SCHED_BIN", program.display().to_string()),
            ("SCHEDULER_DB", go_db.display().to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        Ctx {
            env: Arc::new(move |n| vars.get(n).cloned()),
            now_ms: nk_core::now_ms(),
            deadline: Instant::now() + deadline,
            runs_dir: None,
            sqlite: sqlite_program.map_or_else(|| PathBuf::from("sqlite3"), Path::to_path_buf),
            details: Default::default(),
        }
    }

    fn ctx_for(&self, files: &[&str], answer: &str, go_rows: &[(&str, &str, i32, u32)]) -> (Ctx, PathBuf) {
        let folder = self.sched_folder(files);
        let program = self.program("nk-sched", 0.0, answer, "", 0);
        let db = self.go(go_rows);
        (self.ctx(&folder, &program, &db, None, Duration::from_secs(10)), program)
    }
}

fn alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

fn read_pid(path: &Path) -> String {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.trim().is_empty()
        {
            return text.trim().to_string();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{} never appeared", path.display());
}

// ---------------------------------------------------------------- item 1: the read-only form

#[test]
fn the_brief_asks_the_new_scheduler_for_the_read_only_form() {
    let m = Machine::new();
    let (ctx, _) = m.ctx_for(&["a.json"], &Machine::items_json(&[NewJob("a", Some("failure"), 1, 5)]), &[]);
    scheduler(&ctx).unwrap();
    let asked = m.asked("nk-sched").unwrap();
    assert!(asked.ends_with("as-scheduler query items --json --read-only"), "{asked}");
}

// ---------------------------------------------------------------- item 5: the newest word per job

#[test]
fn a_go_failure_newer_than_a_new_scheduler_success_is_listed() {
    let m = Machine::new();
    let answer = Machine::items_json(&[NewJob("moved", Some("success"), 0, 30)]);
    let (ctx, _) = m.ctx_for(&["moved.json"], &answer, &[("moved", "failure", 4, 5)]);
    let body = scheduler(&ctx).unwrap();
    assert!(body.starts_with("- moved: failed (exit 4), 5m ago"), "Go ran it last, and it failed: {body}");
}

#[test]
fn a_new_scheduler_failure_older_than_a_go_success_is_not_listed() {
    let m = Machine::new();
    let answer = Machine::items_json(&[NewJob("moved", Some("failure"), 3, 30)]);
    let (ctx, _) = m.ctx_for(&["moved.json"], &answer, &[("moved", "success", 0, 5)]);
    assert_eq!(scheduler(&ctx), Ok(String::new()), "Go ran it last, and it passed");
}

#[test]
fn the_newer_word_wins_in_the_other_two_orders_too() {
    let m = Machine::new();
    let answer = Machine::items_json(&[NewJob("a", Some("failure"), 3, 5), NewJob("b", Some("success"), 0, 5)]);
    let (ctx, _) = m.ctx_for(&["a.json"], &answer, &[("a", "success", 0, 30), ("b", "failure", 9, 30)]);
    let body = scheduler(&ctx).unwrap();
    assert!(body.contains("a: failed (exit 3), 5m ago") && !body.contains("b:"), "the new scheduler ran both last: {body}");
}

// ---------------------------------------------------------------- item 6: warnings are said

#[test]
fn a_successful_answer_with_warnings_about_unusable_job_files_adds_one_line_that_counts_them() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let answer = Machine::items_json(&[NewJob("a", Some("failure"), 1, 5)]);
    let warnings = "unusable job file: /home/example/.alluka/engine/sched/jobs/x.json: bad json\nunusable job file: /home/example/y.json: bad json";
    let program = m.program("nk-sched", 0.0, &answer, warnings, 0);
    let db = m.go(&[]);
    let ctx = m.ctx(&folder, &program, &db, None, Duration::from_secs(10));
    let body = scheduler(&ctx).unwrap();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2, "{body}");
    assert!(lines[0].starts_with("- a: failed (exit 1)"), "{body}");
    assert_eq!(lines[1], "- _(the new scheduler could not read 2 of its job files)_");
    assert!(!body.contains("/home/") && !body.contains("bad json"), "no path and no program text: {body}");
}

#[test]
fn a_successful_answer_with_no_warnings_adds_no_line() {
    let m = Machine::new();
    let (ctx, _) = m.ctx_for(&["a.json"], &Machine::items_json(&[NewJob("a", Some("success"), 0, 5)]), &[]);
    assert_eq!(scheduler(&ctx), Ok(String::new()));
}

// ---------------------------------------------------------------- item 7: fast

#[test]
fn the_two_readers_run_at_the_same_time() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let program = m.program("nk-sched", 0.45, &Machine::items_json(&[NewJob("new-one", Some("failure"), 1, 5)]), "", 0);
    let db = m.go(&[]);
    let fake_sqlite = m.path("fake-sqlite3");
    std::fs::write(
        &fake_sqlite,
        format!(
            "#!/bin/sh\nsleep 0.45\necho '[{{\"name\": \"go-one\", \"enabled\": 1, \"kind\": \"cron\", \"status\": \"failure\", \"exit_code\": 2, \"started_s\": {}}}]'\n",
            nk_core::now_ms() / 1000 - 120
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_sqlite, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A program written a moment ago takes most of a second to start the first time on this Mac (the system
    // looks at it first); that is not what is timed here, so each is started once before.
    for warm in [&program, &fake_sqlite] {
        let _ = Command::new(warm).stdin(Stdio::null()).output();
    }
    // Each reader takes 450 ms; the deadline is the brief's own 800 ms. One after the other they cannot both finish.
    let ctx = m.ctx(&folder, &program, &db, Some(&fake_sqlite), Duration::from_millis(800));
    let started = Instant::now();
    let body = scheduler(&ctx).unwrap_or_else(|why| panic!("{why}: {:?}", ctx.details.lock().unwrap()));
    assert!(started.elapsed() < Duration::from_millis(800), "{:?}", started.elapsed());
    assert!(body.contains("new-one") && body.contains("go-one"), "both answered inside the deadline: {body}");

}

// ---------------------------------------------------------------- item 8: job files

#[test]
fn a_jobs_folder_holding_only_the_id_counter_or_other_non_job_files_does_not_start_the_program() {
    for files in [&[".next-id"][..], &[".next-id", ".lock", "notes.txt", ".hidden.json"][..]] {
        let m = Machine::new();
        let (ctx, _) = m.ctx_for(files, &Machine::items_json(&[NewJob("a", Some("failure"), 1, 5)]), &[("go-only", "failure", 1, 9)]);
        let body = scheduler(&ctx).unwrap();
        assert!(m.asked("nk-sched").is_none(), "{files:?}: the program was started");
        assert!(body.contains("go-only") && !body.contains("- a:"), "{files:?}: Go's table alone: {body}");
    }
}

#[test]
fn one_visible_job_file_is_enough() {
    let m = Machine::new();
    let (ctx, _) = m.ctx_for(&[".next-id", "x.json"], &Machine::items_json(&[]), &[]);
    scheduler(&ctx).unwrap();
    assert!(m.asked("nk-sched").is_some());
}

// ---------------------------------------------------------------- item 9: plain errors

#[test]
fn a_program_that_is_not_there_is_one_plain_line_with_no_path_and_the_detail_goes_to_the_audit() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let db = m.go(&[("go-only", "failure", 1, 9)]);
    let ctx = m.ctx(&folder, &m.path("definitely-not-nk-sched-SECRETPATH"), &db, None, Duration::from_secs(10));
    let body = scheduler(&ctx).unwrap();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2, "{body}");
    assert_eq!(lines[1], "- _(the new scheduler could not be read)_");
    assert!(!body.contains("SECRETPATH") && !body.contains("cannot run") && !body.contains("No such file"), "{body}");
    let details = ctx.details.lock().unwrap().clone();
    assert_eq!(details, vec![("scheduler".to_string(), "the new scheduler could not be started".to_string())], "a fixed phrase, no path");
}

#[test]
fn a_program_that_fails_with_text_of_its_own_prints_none_of_it_and_the_audit_gets_none_of_it_either() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let program = m.program("nk-sched", 0.0, "", "error: login failed token=SECRET123 at https://user:hunter2@example.com/x\nAuthorization: Bearer TOPSECRET at /private/path\nsecond line", 1);
    let db = m.go(&[("go-only", "failure", 1, 9)]);
    let ctx = m.ctx(&folder, &program, &db, None, Duration::from_secs(10));
    let body = scheduler(&ctx).unwrap();
    assert!(body.contains("- _(the new scheduler could not be read)_"), "{body}");
    for secret in ["SECRET123", "hunter2", "example.com", "login failed", "second line"] {
        assert!(!body.contains(secret), "{secret} reached the brief: {body}");
    }
    // The detail is one of a fixed set of phrases: nothing the program wrote, bare credentials and paths included.
    let details = ctx.details.lock().unwrap().clone();
    assert_eq!(details, vec![("scheduler".to_string(), "the new scheduler ended with status 1".to_string())]);
}

#[test]
fn an_answer_that_is_not_the_item_list_is_plain_too() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let program = m.program("nk-sched", 0.0, "usage: nk-sched with the path /secret/place", "", 0);
    let db = m.go(&[]);
    let ctx = m.ctx(&folder, &program, &db, None, Duration::from_secs(10));
    let body = scheduler(&ctx).unwrap();
    assert_eq!(body, "- _(the new scheduler could not be read)_");
    assert_eq!(ctx.details.lock().unwrap().clone(), vec![("scheduler".to_string(), "the new scheduler answered something that is not the answer".to_string())]);
}

#[test]
fn when_neither_scheduler_can_be_read_the_section_is_one_plain_error_line() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let db = m.path("go.db");
    std::fs::write(&db, "this is not a database").unwrap();
    let ctx = m.ctx(&folder, &m.path("no-such-program"), &db, None, Duration::from_secs(10));
    let why = scheduler(&ctx).unwrap_err();
    assert!(why.contains("the new scheduler could not be read") && !why.contains("no-such-program"), "{why}");
}

// ---------------------------------------------------------------- item 12: the late program is gone

#[test]
fn a_late_program_and_what_it_started_are_gone_after_the_deadline() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let slow = m.script("nk-sched", 30.0, "{}", "", 0, true);
    let db = m.go(&[]);
    // Long enough that the program has been started on a busy machine; the program itself would run for 30 seconds.
    let _ = Command::new(&slow).arg("--warm").stdin(Stdio::null()).output();
    let ctx = m.ctx(&folder, &slow, &db, None, Duration::from_millis(1500));
    let started = Instant::now();
    let body = scheduler(&ctx).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert!(body.contains("could not be read"), "{body}");
    let child = read_pid(&m.path("nk-sched.pid"));
    let until = Instant::now() + Duration::from_secs(5);
    while alive(&child) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(&child), "what the late program started (process {child}) is still running");
}

#[test]
fn the_check_for_a_running_child_can_see_one_that_is_left_alone() {
    // The control for the test above: the same script started by plain `Command` with nobody to end it.
    let m = Machine::new();
    let script = m.script("control", 2.0, "", "", 0, true);
    let mut leader = Command::new(&script).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let child = read_pid(&m.path("control.pid"));
    assert!(alive(&child), "the child of a script nobody ends is running");
    let _ = leader.kill();
    let _ = leader.wait();
    let _ = Command::new("kill").arg(&child).status();
}

// ----------------------------------------------------------------

// item 1: one slow reader does not cost the other its answer

#[test]
fn a_reader_that_is_late_gives_its_plain_line_and_the_other_readers_rows_are_still_printed_before_the_deadline() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let slow = m.script("nk-sched", 30.0, "{}", "", 0, true);
    let db = m.go(&[("go-only", "failure", 1, 9)]);
    // Started once before the timed run: a program written a moment ago takes most of a second to start the first time.
    let _ = Command::new(&slow).arg("--warm").stdin(Stdio::null()).output();
    let ctx = m.ctx(&folder, &slow, &db, None, Duration::from_millis(1500));
    let body = scheduler(&ctx).unwrap();
    let returned = Instant::now();
    assert!(returned + Duration::from_millis(30) < ctx.deadline, "the section answers before its own deadline, so that the brief does not discard the answer");
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2, "{body}");
    assert!(lines[0].starts_with("- go-only: failed (exit 1)"), "{body}");
    assert_eq!(lines[1], "- _(the new scheduler could not be read)_");
    assert_eq!(ctx.details.lock().unwrap().clone(), vec![("scheduler".to_string(), "the new scheduler was late".to_string())]);
}

#[test]
fn a_reader_that_panics_loses_nothing_of_the_other_readers_answer() {
    let m = Machine::new();
    let folder = m.sched_folder(&["a.json"]);
    let program = m.program("nk-sched", 0.0, &Machine::items_json(&[NewJob("new-one", Some("failure"), 1, 5)]), "", 0);
    let db = m.go(&[("go-one", "failure", 2, 9)]);
    for (panics_on, plain, kept) in [("SCHEDULER_DB", "- _(Go's table could not be read)_", "new-one"), ("NK_SCHED_BIN", "- _(the new scheduler could not be read)_", "go-one")] {
        let vars: HashMap<String, String> = [
            ("NK_SCHED_DIR", folder.display().to_string()),
            ("NK_SCHED_BIN", program.display().to_string()),
            ("SCHEDULER_DB", db.display().to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let ctx = Ctx {
            env: Arc::new(move |name| {
                assert!(name != panics_on, "the reader panics");
                vars.get(name).cloned()
            }),
            now_ms: nk_core::now_ms(),
            deadline: Instant::now() + Duration::from_secs(10),
            runs_dir: None,
            sqlite: PathBuf::from("sqlite3"),
            details: Default::default(),
        };
        let body = scheduler(&ctx).unwrap();
        assert!(body.contains(&format!("- {kept}: failed")), "{panics_on}: {body}");
        assert!(body.ends_with(plain), "{panics_on}: {body}");
        let details = ctx.details.lock().unwrap().clone();
        assert!(details.iter().any(|(_, text)| text.ends_with("panicked")), "{details:?}");
    }
}

// item 3: the times of the runs themselves

#[test]
fn a_go_run_with_no_readable_time_is_never_taken_for_now() {
    let m = Machine::new();
    let db = m.path("go.db");
    sqlite(&[
        db.to_str().unwrap(),
        "create table jobs (id integer primary key, name text, enabled integer, schedule_type text); \
         create table runs (id integer primary key, job_id integer, status text, exit_code integer, started_at text); \
         insert into jobs values (1, 'moved', 1, 'cron'); insert into runs values (1, 1, 'failure', 4, 'not a time');",
    ]);
    // Go alone: the failure is listed, with no age (it used to be "0m ago", as if it had just happened).
    let ctx = m.ctx(&m.path("no-sched"), &m.path("unused"), &db, None, Duration::from_secs(10));
    assert_eq!(scheduler(&ctx).unwrap(), "- moved: failed (exit 4), at a time that is not recorded");
    // With the new scheduler's success, which has a time: the word with a time is the newest.
    let folder = m.sched_folder(&["moved.json"]);
    let answer = Machine::items_json(&[NewJob("moved", Some("success"), 0, 600)]);
    let program = m.program("nk-sched", 0.0, &answer, "", 0);
    let ctx = m.ctx(&folder, &program, &db, None, Duration::from_secs(10));
    assert_eq!(scheduler(&ctx), Ok(String::new()), "a run with no time never wins by looking like now");
}

// item 4: failures are never cut by the bound

#[test]
fn go_s_failures_are_never_cut_by_the_bound_and_the_newest_of_the_rest_are_kept_for_overlapping_names() {
    let m = Machine::new();
    let db = m.path("go.db");
    // 600 jobs, more than the bound: s1 ran a minute ago ... s599 ran 599 minutes ago and passed; s600, the oldest of all, failed.
    sqlite(&[
        db.to_str().unwrap(),
        "create table jobs (id integer primary key, name text, enabled integer, schedule_type text); \
         create table runs (id integer primary key, job_id integer, status text, exit_code integer, started_at text); \
         with recursive n(i) as (select 1 union all select i + 1 from n where i < 600) insert into jobs select i, 's' || i, 1, 'cron' from n; \
         with recursive n(i) as (select 1 union all select i + 1 from n where i < 600) \
           insert into runs select i, i, case when i = 600 then 'failure' else 'success' end, case when i = 600 then 7 else 0 end, datetime('now', '-' || i || ' minutes') from n;",
    ]);
    let folder = m.sched_folder(&["x.json"]);
    // The new scheduler's failure of `s5` is older than Go's success of it (5 minutes ago): Go's word is the newest, which only
    // works if Go's newest successes are kept beside its failures. Its failure of `s7` is newer than Go's success: listed.
    let answer = Machine::items_json(&[NewJob("s5", Some("failure"), 3, 30), NewJob("s7", Some("failure"), 3, 1)]);
    let program = m.program("nk-sched", 0.0, &answer, "", 0);
    let ctx = m.ctx(&folder, &program, &db, None, Duration::from_secs(10));
    let body = scheduler(&ctx).unwrap();
    assert!(body.contains("- s600: failed (exit 7)"), "the oldest job's failure is not cut: {body}");
    assert!(body.contains("- s7: failed (exit 3)"), "{body}");
    assert!(!body.contains("- s5:"), "Go ran s5 last and it passed: {body}");
    assert_eq!(body.lines().filter(|l| l.starts_with("- s")).count(), 2, "{body}");
}

// item 8: job files

#[test]
fn a_folder_called_x_json_is_not_a_job_file() {
    let m = Machine::new();
    let (ctx, _) = m.ctx_for(&[], &Machine::items_json(&[NewJob("a", Some("failure"), 1, 5)]), &[("go-only", "failure", 1, 9)]);
    std::fs::create_dir_all(m.path("sched/jobs/x.json")).unwrap();
    let body = scheduler(&ctx).unwrap();
    assert!(m.asked("nk-sched").is_none(), "the program was started for a folder");
    assert!(body.contains("go-only") && !body.contains("- a:"), "{body}");
    // A real file beside it is enough.
    std::fs::write(m.path("sched/jobs/y.json"), "{}").unwrap();
    scheduler(&ctx).unwrap();
    assert!(m.asked("nk-sched").is_some());
}
