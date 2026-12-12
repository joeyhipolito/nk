//! The brief's section of failed scheduled jobs, now that there are two schedulers.
//!
//! The Go scheduler's table is read as it always was (see [`stores::go_words`]). After the
//! switch to `nk-sched` that table stands still, so the section would show the same failures for
//! ever. When the new scheduler's folder (`$NK_SCHED_DIR`, else `~/.alluka/engine/sched`, the
//! same rule the program itself uses) has a `jobs` folder with at least one job FILE (a regular
//! file named `*.json`, not hidden: a `.next-id` counter, a folder called `x.json` are not jobs),
//! its jobs are read as well, with
//! `nk-sched --dir <folder> as-scheduler query items --json --read-only` (the program beside the
//! running `nk`, else the one on the path; `NK_SCHED_BIN` names another). `--read-only` is a form
//! that takes no lock, numbers nothing and writes nothing, so a session's start never changes the
//! scheduler's folder.
//!
//! - New folder with no job files: Go's table alone, as before (the program is not started).
//! - Both hold jobs: the two readers run at the same time, each on a thread of its own with its own
//!   limit, a [`RESERVE`] before the section's, so that a reader that is late (or fails, or
//!   panics) costs the other nothing: it gives its one plain line and the other's rows are still
//!   printed. For each job the newer word wins, by the times of the runs themselves (both read
//!   as times, not as ages taken with two clocks; a run with no time never beats one that has
//!   one; the new scheduler on a tie); only then is it asked whether that word was a failure.
//! - A reader that cannot be started, is late, fails, panics or answers something else gets one plain
//!   line, `the new scheduler could not be read` (or Go's table), after the other scheduler's rows.
//!   Nothing a program wrote, and no path, goes anywhere: the line is fixed, and the detail for the
//!   audit record is one of a fixed set of words (`was late`, `could not be started`, `ended with
//!   status N`, `answered something that is not the answer`, ...), never the program's own text.
//! - A successful answer whose error stream says job files could not be read adds the line
//!   `the new scheduler could not read N of its job files`.
//!
//! The command is `as-scheduler query items`, not `query items`: `nk-sched` answers the Go
//! program's commands behind that word. Its answer, a real sample of which is in the tests:
//!
//! ```text
//! {"items": [{"id": 1, "name": "...", "schedule": "0 3 * * *", "enabled": true,
//!             "last_run": "2026-11-15T05:30:47Z" | null, "next_run": "...Z" | null,
//!             "last_exit_code": 3 | null,
//!             "last_status": "success" | "failure" | "timeout" | "cancelled" | null}],
//!  "count": 1}
//! ```
//!
//! plus, on the error stream, one `unusable job file: ...` line for each job file it could not read.
//! A job has a word when `last_status` is known; it failed when that is `failure` or `timeout`,
//! except a `random` job that failed with exit 2 (it stopped itself on purpose, as in Go's rule).

use super::stores::{Failed, Word, cause_of, go_words, render_failed};
use super::{Ctx, run_program_status};
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The section's name, as the audit record has it.
const SECTION: &str = "scheduler";
/// The plain lines the section prints when a reader fails: nothing of the program or the store.
const NEW_UNREADABLE: &str = "the new scheduler could not be read";
const GO_UNREADABLE: &str = "Go's table could not be read";
/// How much sooner than the section's own deadline each reader stops, so that the section can put
/// together what the other reader gave and answer before the brief's deadline discards it.
pub(super) const RESERVE: Duration = Duration::from_millis(100);
/// What a reader's detail says when the answer is not the answer.
const NOT_THE_ANSWER: &str = "answered something that is not the answer";

/// The new scheduler's folder: `$NK_SCHED_DIR`, else `~/.alluka/engine/sched`.
fn sched_dir(ctx: &Ctx) -> Option<PathBuf> {
    ctx.var("NK_SCHED_DIR").map(PathBuf::from).or_else(|| ctx.home().map(|h| h.join(".alluka/engine/sched")))
}

/// Whether the folder has a `jobs` folder holding at least one job file: a regular file whose name
/// ends in `.json` and does not begin with a dot (what the scheduler itself lists). The id counter
/// `.next-id`, a lock, a note, or a folder that happens to be called `x.json` is not a job: a
/// folder whose jobs were all removed would otherwise start the program at every session.
fn holds_jobs(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir.join("jobs")) else { return false };
    entries.filter_map(Result::ok).any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.ends_with(".json") && !name.starts_with('.') && entry.path().is_file()
    })
}

/// The program that answers for the new scheduler: `NK_SCHED_BIN`, else `nk-sched` beside the
/// running `nk` when it is there, else `nk-sched` found on the path.
fn program(ctx: &Ctx) -> PathBuf {
    if let Some(path) = ctx.var("NK_SCHED_BIN") {
        return PathBuf::from(path);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(beside) = exe.parent().map(|dir| dir.join("nk-sched"))
        && beside.is_file()
    {
        return beside;
    }
    PathBuf::from("nk-sched")
}

/// What the new scheduler said: its newest word about each job that has run, and how many job
/// files it said it could not read.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct NewAnswer {
    pub words: Vec<Word>,
    pub unreadable: usize,
}

/// Seconds-resolution `2026-11-15T05:30:47Z` as milliseconds since the epoch. Only the form
/// `nk-sched` writes is understood (UTC, `Z`); anything else is `None`.
fn parse_utc_ms(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    if b.len() != 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || b[19] != b'Z' {
        return None;
    }
    let num = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (year, month, day, hour, minute, second) = (num(0, 4)?, num(5, 7)?, num(8, 10)?, num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second;
    u64::try_from(seconds).ok().map(|s| s * 1000)
}

/// Reads the answer of `nk-sched as-scheduler query items --json --read-only` (`answer` is what it
/// printed, `warnings` what it wrote to its error stream). `Err` says, in the fixed words, that the
/// answer is not the answer.
pub(super) fn read_items(answer: &str, warnings: &str) -> Result<NewAnswer, &'static str> {
    let Ok(Value::Object(document)) = serde_json::from_str::<Value>(answer) else { return Err(NOT_THE_ANSWER) };
    let Some(Value::Array(items)) = document.get("items") else { return Err(NOT_THE_ANSWER) };
    let mut out = NewAnswer { unreadable: warnings.lines().filter(|line| line.starts_with("unusable job file:")).count(), ..NewAnswer::default() };
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else { return Err(NOT_THE_ANSWER) };
        let Some(status) = item.get("last_status").and_then(Value::as_str) else { continue };
        let code = item.get("last_exit_code").and_then(Value::as_i64);
        let random = item.get("schedule").and_then(Value::as_str).is_some_and(|s| s.starts_with("random"));
        let failed = match status {
            "failure" if random && code == Some(2) => None,
            "failure" => Some(code.map_or_else(|| "failed".to_string(), |c| format!("failed (exit {c})"))),
            "timeout" => Some("timed out".to_string()),
            _ => None,
        };
        let enabled = item.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let at_ms = item.get("last_run").and_then(Value::as_str).and_then(parse_utc_ms);
        out.words.push(Word { name: name.to_string(), failed, enabled, at_ms });
    }
    Ok(out)
}

/// Asks the new scheduler, in `dir`, for its jobs. `Err` is the detail for the audit record: a
/// fixed phrase, never anything the program wrote.
fn new_words(ctx: &Ctx, dir: &Path) -> Result<NewAnswer, String> {
    let program = program(ctx);
    let args = [OsStr::new("--dir"), dir.as_os_str(), OsStr::new("as-scheduler"), OsStr::new("query"), OsStr::new("items"), OsStr::new("--json"), OsStr::new("--read-only")];
    let (status, stdout, stderr) = run_program_status(&program, &args, ctx.deadline).map_err(|e| cause_of(&e).to_string())?;
    if !status.success() {
        return Err(match status.code() {
            Some(code) => format!("ended with status {code}"),
            None => "ended by a signal".to_string(),
        });
    }
    read_items(&String::from_utf8_lossy(&stdout), &String::from_utf8_lossy(&stderr)).map_err(String::from)
}

/// For each job the newer of the two schedulers' words, by the time of the last run (a word with a
/// time beats one without; the new scheduler on a tie), and only then the jobs whose chosen word is
/// a failure and that are switched on. `now_ms` turns a time into "how long ago".
fn newest(go: Vec<Word>, new: Vec<Word>, now_ms: u64) -> Vec<Failed> {
    let mut chosen: HashMap<String, Word> = go.into_iter().map(|word| (word.name.clone(), word)).collect();
    for word in new {
        let go_is_newer = chosen.get(&word.name).is_some_and(|go| match (go.at_ms, word.at_ms) {
            (Some(go), Some(new)) => go > new,
            (Some(_), None) => true,
            _ => false,
        });
        if !go_is_newer {
            chosen.insert(word.name.clone(), word);
        }
    }
    chosen
        .into_values()
        .filter(|word| word.enabled)
        .filter_map(|word| word.failed.map(|how| Failed { name: word.name, how, age_ms: word.at_ms.map(|at| now_ms.saturating_sub(at)) }))
        .collect()
}

/// The time a reader may use: the section's deadline less [`RESERVE`], or when less than that is
/// left, half of what is left.
fn reader_deadline(deadline: Instant) -> Instant {
    let left = deadline.saturating_duration_since(Instant::now());
    deadline.checked_sub(RESERVE.min(left / 2)).unwrap_or(deadline)
}

/// The section: the failed jobs of whichever schedulers hold jobs.
pub(super) fn scheduler(ctx: &Ctx) -> Result<String, String> {
    let Some(dir) = sched_dir(ctx).filter(|dir| holds_jobs(dir)) else {
        return go_words(ctx).map(|words| render_failed(newest(words, Vec::new(), ctx.now_ms))).map_err(|cause| format!("Go's table {cause}"));
    };
    // The two readers run at the same time, each on its own thread and each stopped a little before the
    // section's deadline, so that one that is late (or panics) leaves the other's answer to be used.
    let reader = Ctx { deadline: reader_deadline(ctx.deadline), ..ctx.clone() };
    let (new, go) = std::thread::scope(|scope| {
        let new = scope.spawn(|| new_words(&reader, &dir));
        let go = scope.spawn(|| go_words(&reader));
        (
            new.join().unwrap_or_else(|_| Err("panicked".to_string())),
            go.join().unwrap_or(Err("panicked")),
        )
    });
    let mut notes: Vec<String> = Vec::new();
    let (go, new) = match (go, new) {
        (Ok(go), Ok(new)) => (go, new),
        (Ok(go), Err(cause)) => {
            ctx.detail(SECTION, &format!("the new scheduler {cause}"));
            notes.push(NEW_UNREADABLE.to_string());
            (go, NewAnswer::default())
        }
        (Err(cause), Ok(new)) => {
            ctx.detail(SECTION, &format!("Go's table {cause}"));
            notes.push(GO_UNREADABLE.to_string());
            (Vec::new(), new)
        }
        (Err(go), Err(new)) => {
            ctx.detail(SECTION, &format!("the new scheduler {new}"));
            ctx.detail(SECTION, &format!("Go's table {go}"));
            return Err(format!("{NEW_UNREADABLE}, and neither could Go's table"));
        }
    };
    if new.unreadable > 0 {
        let files = if new.unreadable == 1 { "1 of its job files".to_string() } else { format!("{} of its job files", new.unreadable) };
        notes.push(format!("the new scheduler could not read {files}"));
    }
    let mut body = render_failed(newest(go, new.words, ctx.now_ms));
    for note in notes {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!("- _({note})_"));
    }
    Ok(body)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// What `nk-sched --dir <folder> as-scheduler query items --json` printed on 2026-11-15 for a
    /// scratch folder with three jobs: one that exits 3, one that succeeded, one that never ran.
    const REAL: &str = r#"{
  "items": [
    {
      "id": 1,
      "name": "backup-notes",
      "schedule": "0 3 * * *",
      "enabled": true,
      "last_run": "2026-11-15T05:30:47Z",
      "next_run": "2026-11-16T03:00:00Z",
      "last_exit_code": 3,
      "last_status": "failure"
    },
    {
      "id": 2,
      "name": "fine-job",
      "schedule": "1h",
      "enabled": true,
      "last_run": "2026-11-15T05:30:47Z",
      "next_run": "2026-11-15T06:30:47Z",
      "last_exit_code": 0,
      "last_status": "success"
    },
    {
      "id": 3,
      "name": "never-ran",
      "schedule": "0 4 * * *",
      "enabled": true,
      "last_run": null,
      "next_run": "2026-11-16T04:00:00Z",
      "last_exit_code": null,
      "last_status": null
    }
  ],
  "count": 3
}
"#;
    /// 2026-11-15T05:30:47Z, in milliseconds.
    const RAN_AT: u64 = 1_794_720_647_000;

    fn ctx_with(vars: &[(&str, &str)]) -> Ctx {
        let map: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Ctx {
            env: Arc::new(move |name| map.get(name).cloned()),
            now_ms: RAN_AT + 90 * 60 * 1000,
            deadline: Instant::now() + Duration::from_secs(10),
            runs_dir: None,
            sqlite: PathBuf::from("sqlite3"),
            details: Default::default(),
        }
    }

    fn failed_of(answer: &NewAnswer) -> Vec<Failed> {
        newest(Vec::new(), answer.words.clone(), RAN_AT + 90 * 60 * 1000)
    }

    #[test]
    fn the_real_answer_gives_the_failed_job_with_its_exit_code_and_age_and_nothing_else() {
        let answer = read_items(REAL, "").unwrap();
        let failed = failed_of(&answer);
        assert_eq!(failed, vec![Failed { name: "backup-notes".into(), how: "failed (exit 3)".into(), age_ms: Some(90 * 60 * 1000) }]);
        assert_eq!(render_failed(failed), "- backup-notes: failed (exit 3), 2h ago", "ninety minutes, as the brief writes ages: rounded to the hour");
        let mut names: Vec<_> = answer.words.iter().map(|w| w.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["backup-notes", "fine-job"], "a job that never ran has no word");
        assert_eq!(answer.unreadable, 0);
    }

    #[test]
    fn a_timeout_a_disabled_job_and_a_random_job_that_stopped_itself_are_read_as_go_reads_them() {
        let answer = r#"{"items": [
            {"name": "slow", "schedule": "5m", "enabled": true, "last_run": "2026-11-15T05:30:47Z", "last_exit_code": null, "last_status": "timeout"},
            {"name": "off", "schedule": "5m", "enabled": false, "last_run": "2026-11-15T05:30:47Z", "last_exit_code": 1, "last_status": "failure"},
            {"name": "done-for-now", "schedule": "random 9:00-17:00", "enabled": true, "last_run": "2026-11-15T05:30:47Z", "last_exit_code": 2, "last_status": "failure"},
            {"name": "random-fails", "schedule": "random 9:00-17:00", "enabled": true, "last_run": "2026-11-15T05:30:47Z", "last_exit_code": 1, "last_status": "failure"},
            {"name": "cron-two", "schedule": "0 1 * * *", "enabled": true, "last_run": "2026-11-15T05:30:47Z", "last_exit_code": 2, "last_status": "failure"},
            {"name": "cancelled", "schedule": "5m", "enabled": true, "last_run": "2026-11-15T05:30:47Z", "last_exit_code": null, "last_status": "cancelled"}
        ], "count": 6}"#;
        let failed = failed_of(&read_items(answer, "").unwrap());
        let mut listed: Vec<(&str, &str)> = failed.iter().map(|f| (f.name.as_str(), f.how.as_str())).collect();
        listed.sort();
        assert_eq!(listed, [("cron-two", "failed (exit 2)"), ("random-fails", "failed (exit 1)"), ("slow", "timed out")]);
    }

    #[test]
    fn an_answer_that_is_something_else_is_a_detail_for_the_audit_and_never_a_panic() {
        for answer in ["", "not json", "[]", r#"{"items": null}"#, r#"{"items": [{"schedule": "5m"}]}"#, r#"{"count": 0}"#] {
            assert_eq!(read_items(answer, "").unwrap_err(), "answered something that is not the answer", "{answer:?}");
        }
        assert_eq!(read_items(r#"{"items": [], "count": 0}"#, ""), Ok(NewAnswer::default()));
    }

    #[test]
    fn warnings_about_job_files_are_counted_and_other_stderr_is_not() {
        let warnings = "unusable job file: /a/x.json: bad\nunusable job file: /a/y.json: bad\nnote: something else\n";
        assert_eq!(read_items(r#"{"items": []}"#, warnings).unwrap().unreadable, 2);
        assert_eq!(read_items(r#"{"items": []}"#, "note: something else").unwrap().unreadable, 0);
    }

    #[test]
    fn the_time_nk_sched_writes_is_read_to_the_millisecond_and_other_forms_are_not() {
        assert_eq!(parse_utc_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc_ms("2026-11-15T05:30:47Z"), Some(RAN_AT));
        assert_eq!(parse_utc_ms("2024-02-29T23:59:59Z"), Some(1_709_251_199_000));
        for bad in ["", "2026-11-15", "2026-11-15T05:30:47+01:00", "2026-13-15T05:30:47Z", "2026-11-15T25:30:47Z", "2026-11-15 05:30:47Z"] {
            assert_eq!(parse_utc_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_failed_job_with_no_recorded_time_is_still_listed_after_the_ones_with_one() {
        let rows = vec![
            Failed { name: "no-time".into(), how: "failed".into(), age_ms: None },
            Failed { name: "recent".into(), how: "failed (exit 1)".into(), age_ms: Some(60_000) },
        ];
        let text = render_failed(rows);
        assert_eq!(text.lines().count(), 2);
        assert!(text.lines().next().unwrap().starts_with("- recent:") && text.contains("- no-time: failed, at a time that is not recorded"), "{text}");
    }

    #[test]
    fn the_new_folder_is_found_the_way_the_program_finds_it_and_counts_only_with_a_job_file_in_jobs() {
        assert_eq!(sched_dir(&ctx_with(&[("NK_SCHED_DIR", "/s"), ("HOME", "/h")])), Some("/s".into()));
        assert_eq!(sched_dir(&ctx_with(&[("HOME", "/h")])), Some("/h/.alluka/engine/sched".into()));
        assert_eq!(sched_dir(&ctx_with(&[])), None);
        let dir = tempfile::tempdir().unwrap();
        assert!(!holds_jobs(dir.path()), "no jobs folder");
        std::fs::create_dir(dir.path().join("jobs")).unwrap();
        assert!(!holds_jobs(dir.path()), "an empty jobs folder");
        std::fs::write(dir.path().join("jobs/.next-id"), "7").unwrap();
        assert!(!holds_jobs(dir.path()), "the id counter is not a job");
        std::fs::write(dir.path().join("jobs/a.json"), "{}").unwrap();
        assert!(holds_jobs(dir.path()));
    }

    #[test]
    fn why_a_reader_failed_is_one_of_a_fixed_set_of_words_and_never_the_text_it_was_given() {
        for (error, cause) in [
            ("/x/nk-sched timed out: it did not finish before the deadline", "was late"),
            ("cannot run /secret/place/nk-sched: No such file or directory (os error 2)", "could not be started"),
            ("sqlite3 failed on /home/example/go.db: Authorization: Bearer SECRET", "answered with an error"),
            ("sqlite3 gave no list of rows for /home/example/go.db", "answered something that is not the answer"),
            ("anything else at /private/path token=SECRET", "could not be read"),
            ("sqlite3 failed on /home/example/go.db: Error: timed out waiting for the lock", "answered with an error"),
            ("cannot run /tmp/timed out: it did not finish before the deadline/nk-sched: No such file", "could not be started"),
            ("cannot wait for /x/nk-sched: whatever", "could not be read"),
        ] {
            assert_eq!(super::super::stores::cause_of(error), cause, "{error}");
        }
    }

    #[test]
    fn the_newer_word_wins_by_the_time_of_the_last_run_and_the_new_scheduler_on_a_tie() {
        let word = |name: &str, how: Option<&str>, at: Option<u64>| Word { name: name.into(), failed: how.map(String::from), enabled: true, at_ms: at };
        // A bigger time is a later run.
        let go = vec![word("a", Some("failed (exit 1)"), Some(20)), word("b", None, Some(20)), word("c", Some("failed (exit 1)"), Some(50)), word("d", Some("failed (exit 1)"), None)];
        let new = vec![word("a", None, Some(10)), word("b", Some("failed (exit 3)"), Some(10)), word("c", None, Some(50)), word("d", None, Some(5))];
        let mut got: Vec<(String, String)> = newest(go, new, 100).into_iter().map(|f| (f.name, f.how)).collect();
        got.sort();
        assert_eq!(got, [("a".to_string(), "failed (exit 1)".to_string())], "a: Go ran last and failed; b: Go ran last and passed; c: tie goes to the new scheduler, which passed; d: only the new one has a time");
    }

    #[test]
    fn a_word_with_no_time_never_beats_one_that_has_a_time_and_is_never_taken_for_now() {
        let word = |how: Option<&str>, at: Option<u64>| Word { name: "j".into(), failed: how.map(String::from), enabled: true, at_ms: at };
        // Go has no time and a failure; the new scheduler has a time and a success: the one with a time is the word.
        assert!(newest(vec![word(Some("failed"), None)], vec![word(None, Some(5))], 100).is_empty());
        // The new scheduler has no time and a failure; Go has a time and a success: Go's is the word.
        assert!(newest(vec![word(None, Some(5))], vec![word(Some("failed"), None)], 100).is_empty());
        // A failure with no time at all is listed with no age.
        let only = newest(Vec::new(), vec![word(Some("failed"), None)], 100);
        assert_eq!(only, vec![Failed { name: "j".into(), how: "failed".into(), age_ms: None }]);
    }

    #[test]
    fn a_job_that_is_off_in_the_scheduler_whose_word_is_newest_is_not_listed() {
        let off = Word { name: "x".into(), failed: Some("failed".into()), enabled: false, at_ms: Some(1) };
        assert!(newest(Vec::new(), vec![off], 100).is_empty());
    }
}
/// Both schedulers hold jobs, as while jobs move over one at a time. Both tell their times against
/// the real clock (Go's table through `sqlite3`'s own `now`), so the tests build theirs from it.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod both {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A Go table whose jobs each ran that many minutes ago: name, status, exit code, minutes.
    fn go_table(dir: &Path, rows: &[(&str, &str, i32, u32)]) -> PathBuf {
        let db = dir.join("go.db");
        let mut sql = String::from(
            "create table jobs (id integer primary key, name text, enabled integer, schedule_type text); \
             create table runs (id integer primary key, job_id integer, status text, exit_code integer, started_at text);",
        );
        for (i, (name, status, code, minutes)) in rows.iter().enumerate() {
            let id = i + 1;
            sql += &format!(
                "insert into jobs values ({id}, '{name}', 1, 'cron'); insert into runs values ({id}, {id}, '{status}', {code}, datetime('now', '-{minutes} minutes'));"
            );
        }
        assert!(Command::new("sqlite3").arg(&db).arg(sql).status().unwrap().success());
        db
    }

    /// The time `minutes` ago in the form `nk-sched` writes it.
    fn utc_ago(minutes: u32) -> String {
        let out = Command::new("sqlite3").arg(":memory:").arg(format!("select strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-{minutes} minutes')")).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn new_answer(dir: &Path, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir.join("sched/jobs")).unwrap();
        std::fs::write(dir.join("sched/jobs/x.json"), "{}").unwrap();
        let script = dir.join("fake-nk-sched");
        std::fs::write(&script, format!("#!/bin/sh\ncat <<'END'\n{body}\nEND\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn ctx(dir: &Path, program: &Path, db: &Path) -> Ctx {
        let vars: HashMap<String, String> = [
            ("NK_SCHED_DIR", dir.join("sched").display().to_string()),
            ("NK_SCHED_BIN", program.display().to_string()),
            ("SCHEDULER_DB", db.display().to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        Ctx {
            env: Arc::new(move |n| vars.get(n).cloned()),
            now_ms: nk_core::now_ms(),
            deadline: Instant::now() + Duration::from_secs(10),
            runs_dir: None,
            sqlite: PathBuf::from("sqlite3"),
            details: Default::default(),
        }
    }

    fn item(name: &str, status: &str, code: i32, minutes: u32) -> String {
        format!(r#"{{"name": "{name}", "schedule": "5m", "enabled": true, "last_run": "{}", "last_exit_code": {code}, "last_status": "{status}"}}"#, utc_ago(minutes))
    }

    #[test]
    fn a_job_that_failed_in_both_is_printed_once_and_each_scheduler_s_own_jobs_are_printed() {
        let dir = tempfile::tempdir().unwrap();
        let db = go_table(dir.path(), &[("moved", "failure", 1, 50), ("still-in-go", "failure", 7, 20)]);
        let answer = format!(r#"{{"items": [{}, {}], "count": 2}}"#, item("moved", "failure", 3, 5), item("only-new", "timeout", 0, 30));
        let program = new_answer(dir.path(), &answer);
        let body = scheduler(&ctx(dir.path(), &program, &db)).unwrap();
        assert_eq!(body.matches("moved").count(), 1, "printed once: {body}");
        let names: Vec<&str> = body.lines().map(|l| l.trim_start_matches("- ").split(':').next().unwrap()).collect();
        assert_eq!(names, ["moved", "still-in-go", "only-new"], "most recent first, both schedulers' jobs: {body}");
        assert!(body.contains("moved: failed (exit 3), 5m ago"), "the new scheduler's word for a job both hold: {body}");
        assert!(body.contains("still-in-go: failed (exit 7)") && body.contains("only-new: timed out"), "{body}");
    }

    #[test]
    fn a_moved_job_the_new_scheduler_has_not_run_yet_keeps_go_s_word() {
        let dir = tempfile::tempdir().unwrap();
        let db = go_table(dir.path(), &[("moved", "failure", 1, 50)]);
        let answer = r#"{"items": [{"name": "moved", "schedule": "5m", "enabled": true, "last_run": null, "last_exit_code": null, "last_status": null}], "count": 1}"#;
        let program = new_answer(dir.path(), answer);
        let body = scheduler(&ctx(dir.path(), &program, &db)).unwrap();
        assert!(body.starts_with("- moved: failed (exit 1)"), "{body}");
    }

    #[test]
    fn the_list_is_cut_at_ten_across_both_with_the_whole_count() {
        let dir = tempfile::tempdir().unwrap();
        let go_rows: Vec<(String, u32)> = (0..8).map(|n| (format!("go-{n}"), 100 + n)).collect();
        let borrowed: Vec<(&str, &str, i32, u32)> = go_rows.iter().map(|(n, m)| (n.as_str(), "failure", 1, *m)).collect();
        let db = go_table(dir.path(), &borrowed);
        let items: Vec<String> = (0..5).map(|n| item(&format!("new-{n}"), "failure", 1, 10 + n)).collect();
        let answer = format!(r#"{{"items": [{}], "count": 5}}"#, items.join(","));
        let program = new_answer(dir.path(), &answer);
        let body = scheduler(&ctx(dir.path(), &program, &db)).unwrap();
        assert_eq!(body.lines().count(), 11, "{body}");
        assert!(body.ends_with("showing 10 of 13)_"), "{body}");
        assert!(body.lines().next().unwrap().starts_with("- new-0:"), "{body}");
        assert!(body.contains("go-4") && !body.contains("go-5"), "the five new and the five most recent of Go's: {body}");
    }

    #[test]
    fn go_s_table_that_cannot_be_read_is_one_plain_line_after_the_new_scheduler_s_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("go.db");
        std::fs::write(&db, "this is not a database").unwrap();
        let answer = format!(r#"{{"items": [{}], "count": 1}}"#, item("a", "failure", 1, 5));
        let program = new_answer(dir.path(), &answer);
        let body = scheduler(&ctx(dir.path(), &program, &db)).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "{body}");
        assert!(lines[0].starts_with("- a: failed (exit 1)"), "{body}");
        assert_eq!(lines[1], "- _(Go's table could not be read)_");
    }
}
