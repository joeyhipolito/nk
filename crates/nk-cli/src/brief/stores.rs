//! The two sections that read a SQLite database of the Go programs: the scheduler's failed
//! jobs and the tracker's open P0/P1 issues. Both go through the `sqlite3` program in read-only
//! mode (`sqlite3 -readonly -json <db> <query>`, as `nk-sched` reads the same database), with
//! fixed queries, so nothing here writes to a store and no library for it is needed. The program
//! is stopped at the brief's deadline, with whatever it started. What a store says (a job's name,
//! an issue's id, title and assignee) is shown as one line of data.
//!
//! "Read-only" is the connection's mode, not a promise that nothing appears beside the database:
//! a connection to a database in WAL mode may make the two small files SQLite itself needs
//! (`-wal` and `-shm`) in the database's folder, as every reader of such a database does, the Go
//! brief included, and it takes read locks.
//!
//! A database in WAL mode that nothing has open has no `-wal` and `-shm` files next to it, and a
//! read-only connection cannot open it then ("unable to open database file"): the tracker's is
//! like that most of the time, the scheduler's is not, because its daemon keeps it open. Only
//! when that is the failure, and the `-wal` file is known to be absent or empty (an error while
//! looking is "not known", and then the section fails), the query is asked again with the
//! database opened `immutable`, which reads the main file as it is. It is asked again only if the
//! database is found unchanged afterwards (no `-wal` content, same size and time): a read that
//! could have raced a writer is not used, and the section fails.

use super::text::clean;
use super::{Ctx, age, run_program};
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The most lines either section prints.
const LIMIT: usize = 10;
/// What `sqlite3` says when a read-only connection cannot open a WAL database with no sidecars.
const CANNOT_OPEN: &str = "unable to open database file";

/// Where the scheduler's database is, found the way the Go brief finds it: `SCHEDULER_DB`, else
/// `$ALLUKA_HOME/scheduler/scheduler.db`, else the old `~/.scheduler/scheduler.db`. The Go brief
/// stops there, so a session that has no `ALLUKA_HOME` reads a file that is not there and says
/// nothing; here the last resort, when the old file is also absent, is `~/.alluka/scheduler/scheduler.db`.
pub(super) fn scheduler_db(ctx: &Ctx) -> Option<PathBuf> {
    if let Some(path) = ctx.var("SCHEDULER_DB") {
        return Some(PathBuf::from(path));
    }
    if let Some(home) = ctx.var("ALLUKA_HOME") {
        return Some(PathBuf::from(home).join("scheduler/scheduler.db"));
    }
    let legacy = ctx.home()?.join(".scheduler/scheduler.db");
    if legacy.exists() {
        return Some(legacy);
    }
    Some(ctx.alluka_home()?.join("scheduler/scheduler.db"))
}

/// Where the tracker's database is, as the Go brief finds it: `TRACKER_DB`, else
/// `$ALLUKA_HOME/tracker.db`, else `~/.alluka/tracker.db`.
pub(super) fn tracker_db(ctx: &Ctx) -> Option<PathBuf> {
    ctx.var("TRACKER_DB").map(PathBuf::from).or_else(|| ctx.alluka_home().map(|h| h.join("tracker.db")))
}

/// The path made whole against the folder `nk` was started in, so that a name that begins with `-`
/// is a path to `sqlite3` and not one of its options.
fn whole(db: &Path) -> PathBuf {
    std::path::absolute(db).unwrap_or_else(|_| db.to_path_buf())
}

/// `file:<path>?immutable=1`, with every byte of the path that is not a letter, a digit, `-`, `.`,
/// `_`, `~` or `/` written as `%XX` (a space, `?`, `#`, `%` and the bytes of an accented letter
/// among them), so that SQLite reads back exactly the path.
fn immutable_uri(db: &Path) -> OsString {
    let mut uri: Vec<u8> = b"file:".to_vec();
    for &byte in db.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(byte);
        } else {
            uri.extend_from_slice(format!("%{byte:02X}").as_bytes());
        }
    }
    uri.extend_from_slice(b"?immutable=1");
    OsString::from_vec(uri)
}

/// What is known about the `-wal` file next to a database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wal {
    /// There is none, or it is empty: nothing is waiting in it.
    Empty,
    HasContent,
    /// Looking at it failed for a reason other than there being no such file.
    NotKnown,
}

fn wal_state(db: &Path) -> Wal {
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    match std::fs::metadata(PathBuf::from(wal)) {
        Ok(meta) if meta.len() == 0 => Wal::Empty,
        Ok(_) => Wal::HasContent,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Wal::Empty,
        Err(_) => Wal::NotKnown,
    }
}

/// The size and modification time of the database file, to tell that it did not change.
fn fingerprint(db: &Path) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(db).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// One `sqlite3` call on `database` (a path, or a URI). `Err` carries the message and whether
/// it was the read-only open that failed.
fn query_once(ctx: &Ctx, database: &OsStr, sql: &str) -> Result<Vec<Value>, (String, bool)> {
    let args = [OsStr::new("-readonly"), OsStr::new("-json"), OsStr::new("-cmd"), OsStr::new(".timeout 200"), database, OsStr::new(sql)];
    let (ok, stdout, stderr) = run_program(&ctx.sqlite, &args, ctx.deadline).map_err(|e| (e, false))?;
    if !ok {
        let said = String::from_utf8_lossy(&stderr).trim().to_string();
        let cannot_open = said.contains(CANNOT_OPEN);
        return Err((format!("sqlite3 failed on {}: {said}", Path::new(database).display()), cannot_open));
    }
    let text = String::from_utf8_lossy(&stdout);
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Array(rows)) => Ok(rows),
        _ => Err((format!("sqlite3 gave no list of rows for {}", Path::new(database).display()), false)),
    }
}

/// Runs one read-only query and returns its rows as JSON objects.
fn query(ctx: &Ctx, db: &Path, sql: &str) -> Result<Vec<Value>, String> {
    let db = whole(db);
    match query_once(ctx, db.as_os_str(), sql) {
        Ok(rows) => Ok(rows),
        Err((why, true)) if wal_state(&db) == Wal::Empty => {
            let before = fingerprint(&db);
            let rows = query_once(ctx, &immutable_uri(&db), sql).map_err(|(again, _)| again)?;
            if before.is_none() || wal_state(&db) != Wal::Empty || fingerprint(&db) != before {
                return Err(format!("{why}; the database changed while it was being read the other way, so that read was not used"));
            }
            Ok(rows)
        }
        Err((why, _)) => Err(why),
    }
}

fn text(row: &Value, key: &str) -> String {
    row.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn int(row: &Value, key: &str) -> Option<i64> {
    row.get(key).and_then(Value::as_i64)
}

/// One scheduled job whose last run failed, as the section prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Failed {
    /// The job's name, as the store has it (not yet made safe to print).
    pub name: String,
    /// What happened: `timed out`, `failed (exit 1)` or `failed`.
    pub how: String,
    /// How long ago the run started, in milliseconds, when that is known.
    pub age_ms: Option<u64>,
}

/// A scheduler's newest word about one job: how its last run ended and when it began. Both
/// schedulers give these, and the newer one for a job decides whether it is listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Word {
    pub name: String,
    /// `Some(how)` when the last run failed or timed out (`failed (exit 1)`, `timed out`) and the job
    /// did not stop itself on purpose; `None` for any other end.
    pub failed: Option<String>,
    /// Whether the job is switched on in that scheduler. A job that is off is never listed.
    pub enabled: bool,
    /// When the last run started, as milliseconds since the epoch, read from the run's own time.
    /// `None` when the scheduler gave none: such a word never wins against one that has a time.
    pub at_ms: Option<u64>,
}

/// The most jobs read from Go's table: one row each (its latest run), the jobs whose latest run
/// failed first and then the newest of the rest. The bound cuts the oldest of the rest and never a
/// failure: more successes can never hide a failure.
const GO_JOBS_LIMIT: usize = 500;

/// Why a reader could not be read, in a fixed set of words that say nothing the program wrote (no
/// text of its own, no path). Both the section's line and the audit record use these and nothing else.
///
/// The error is told by the shape of what the readers themselves say (how a message begins or ends),
/// never by words that could come from a program's own text or from a path: a program that writes
/// "timed out" in its error is an error, not a late program. Whatever the text, the answer is a phrase.
pub(super) fn cause_of(error: &str) -> &'static str {
    if error.starts_with("sqlite3 failed on ") && error.contains("; the database changed while it was being read the other way, so that read was not used") {
        "changed while it was being read"
    } else if error.starts_with("sqlite3 failed on ") {
        "answered with an error"
    } else if error.starts_with("sqlite3 gave no list of rows for ") {
        "answered something that is not the answer"
    } else if error.starts_with("cannot run ") {
        "could not be started"
    } else if error.ends_with(&format!("{}: it did not finish before the deadline", super::TIMED_OUT)) {
        "was late"
    } else {
        "could not be read"
    }
}

/// Go's scheduler's newest word about each of its jobs (the run with the highest id, the last one
/// started, which is quick to find through the index on `job_id`), the failures first and then the
/// newest, at most [`GO_JOBS_LIMIT`]. A job whose last run failed or timed out has a failure in its
/// word, except a `random` job whose failure exited 2: the Go scheduler pauses such a job when its
/// run exits 2 (`daemon_cmd.go`, the `random` case: "exit 2 pauses"), which is how it says it is
/// finished for now, and that is recorded as an ordinary failed run with exit code 2. A `cron` or
/// `every` job that exits 2 has failed. The time of a run is `sqlite3`'s own reading of its
/// `started_at` as seconds since the epoch, so it can be compared with the new scheduler's; a run with
/// no readable time has none. Empty when the database is not there. `Err` is one of [`cause_of`]'s words.
pub(super) fn go_words(ctx: &Ctx) -> Result<Vec<Word>, &'static str> {
    let Some(db) = scheduler_db(ctx) else { return Ok(Vec::new()) };
    if !db.is_file() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "select j.name as name, j.enabled as enabled, coalesce(j.schedule_type, 'cron') as kind, r.status as status, r.exit_code as exit_code, \
         cast(strftime('%s', r.started_at) as integer) as started_s \
         from jobs j join runs r on r.id = (select max(id) from runs where job_id = j.id) \
         order by (r.status in ('failure', 'timeout')) desc, r.started_at desc, r.id desc limit {GO_JOBS_LIMIT}"
    );
    let rows = query(ctx, &db, &sql).map_err(|e| cause_of(&e))?;
    Ok(rows
        .iter()
        .map(|row| {
            let (status, code) = (text(row, "status"), int(row, "exit_code"));
            let stopped_on_purpose = text(row, "kind") == "random" && status == "failure" && code == Some(2);
            let failed = match (status.as_str(), code) {
                _ if stopped_on_purpose => None,
                ("timeout", _) => Some("timed out".to_string()),
                ("failure", Some(code)) => Some(format!("failed (exit {code})")),
                ("failure", None) => Some("failed".to_string()),
                _ => None,
            };
            let at_ms = int(row, "started_s").and_then(|s| u64::try_from(s).ok()).map(|s| s * 1000);
            Word { name: text(row, "name"), failed, enabled: int(row, "enabled") == Some(1), at_ms }
        })
        .collect())
}

/// The failed jobs as the section prints them: the most recent first (a job with no known time
/// last), ten at most, one line each, and `showing 10 of N` when there are more.
pub(super) fn render_failed(mut rows: Vec<Failed>) -> String {
    rows.sort_by(|a, b| a.age_ms.unwrap_or(u64::MAX).cmp(&b.age_ms.unwrap_or(u64::MAX)).then_with(|| a.name.cmp(&b.name)));
    let total = rows.len();
    let mut lines: Vec<String> = rows
        .iter()
        .take(LIMIT)
        .map(|row| match row.age_ms {
            Some(ms) => format!("- {}: {}, {} ago", clean(&row.name, 60), row.how, age(ms)),
            None => format!("- {}: {}, at a time that is not recorded", clean(&row.name, 60), row.how),
        })
        .collect();
    if total > LIMIT {
        lines.push(format!("- _(showing {LIMIT} of {total})_"));
    }
    lines.join("\n")
}

/// The tracker's open P0 and P1 issues, ten at most, one line each, `showing 10 of N` when there
/// are more. Found and queried as the Go brief does: the schema version in `schema_migrations`
/// decides between the v4 view `tracker_issues_v1` and the v3 table `issues`, and any other
/// version is an error, not a guess. P0 comes before P1, then the oldest first.
pub(super) fn tracker(ctx: &Ctx) -> Result<String, String> {
    let Some(db) = tracker_db(ctx) else { return Ok(String::new()) };
    if !db.is_file() {
        return Ok(String::new());
    }
    let version = query(ctx, &db, "select max(version) as v from schema_migrations")?
        .first()
        .and_then(|row| int(row, "v"))
        .ok_or_else(|| "the tracker's schema ledger is empty".to_string())?;
    let sql = match version {
        4 => format!(
            "select display_id, title, coalesce(assignee_subject, '') as assignee, count(*) over () as total \
             from tracker_issues_v1 \
             where deleted_at is null and compatibility_status = 'open' and priority in ('P0', 'P1') \
             order by priority asc, created_at asc limit {LIMIT}"
        ),
        3 => format!(
            "select case when seq_id is not null then 'TRK-' || seq_id else id end as display_id, title, \
             coalesce(assignee, '') as assignee, count(*) over () as total \
             from issues where status = 'open' and priority in ('P0', 'P1') \
             order by priority asc, created_at asc limit {LIMIT}"
        ),
        other => return Err(format!("unsupported tracker schema v{other}: this reads v3 and v4")),
    };
    let rows = query(ctx, &db, &sql)?;
    let mut lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let assignee = clean(&text(row, "assignee"), 30);
            let who = if assignee.is_empty() { String::new() } else { format!(" (@{assignee})") };
            format!("- [{}] {}{who}", clean(&text(row, "display_id"), 30), clean(&text(row, "title"), 110))
        })
        .collect();
    if let Some(total) = rows.first().and_then(|r| int(r, "total")).filter(|t| *t as usize > LIMIT) {
        lines.push(format!("- _(showing {LIMIT} of {total})_"));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::super::gather::TIMED_OUT;
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn ctx_with(vars: &[(&str, &str)]) -> Ctx {
        let map: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Ctx {
            env: Arc::new(move |name| map.get(name).cloned()),
            now_ms: 0,
            deadline: Instant::now() + Duration::from_secs(10),
            runs_dir: None,
            sqlite: PathBuf::from("sqlite3"),
            details: Default::default(),
        }
    }

    #[test]
    fn the_scheduler_database_is_found_the_way_the_go_brief_finds_it() {
        assert_eq!(scheduler_db(&ctx_with(&[("SCHEDULER_DB", "/s.db"), ("ALLUKA_HOME", "/a"), ("HOME", "/h")])), Some("/s.db".into()));
        assert_eq!(scheduler_db(&ctx_with(&[("ALLUKA_HOME", "/a"), ("HOME", "/h")])), Some("/a/scheduler/scheduler.db".into()));
        // No ALLUKA_HOME: the old place if it is there, else the Nanika folder under home.
        let home = tempfile::tempdir().unwrap();
        let h = home.path().to_str().unwrap();
        assert_eq!(scheduler_db(&ctx_with(&[("HOME", h)])), Some(home.path().join(".alluka/scheduler/scheduler.db")));
        std::fs::create_dir_all(home.path().join(".scheduler")).unwrap();
        std::fs::write(home.path().join(".scheduler/scheduler.db"), "").unwrap();
        assert_eq!(scheduler_db(&ctx_with(&[("HOME", h)])), Some(home.path().join(".scheduler/scheduler.db")));
        assert_eq!(scheduler_db(&ctx_with(&[])), None);
    }

    #[test]
    fn the_tracker_database_is_found_the_way_the_go_brief_finds_it() {
        assert_eq!(tracker_db(&ctx_with(&[("TRACKER_DB", "/t.db"), ("ALLUKA_HOME", "/a")])), Some("/t.db".into()));
        assert_eq!(tracker_db(&ctx_with(&[("ALLUKA_HOME", "/a"), ("HOME", "/h")])), Some("/a/tracker.db".into()));
        assert_eq!(tracker_db(&ctx_with(&[("HOME", "/h")])), Some("/h/.alluka/tracker.db".into()));
        assert_eq!(tracker_db(&ctx_with(&[])), None);
    }

    fn build(path: &Path, sql: &str) {
        let status = Command::new("sqlite3").arg(path).arg(sql).stdin(Stdio::null()).stdout(Stdio::null()).status().unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_query_reads_rows_and_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("x.db");
        build(&db, "create table t (a integer, b text); insert into t values (1, 'one'), (2, 'two');");
        let ctx = ctx_with(&[]);
        let rows = query(&ctx, &db, "select a, b from t order by a").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((int(&rows[1], "a"), text(&rows[1], "b").as_str()), (Some(2), "two"));
        assert!(query(&ctx, &db, "select a from t where a > 9").unwrap().is_empty(), "no rows is an empty list");
        assert!(query(&ctx, &db, "delete from t").is_err(), "the database is opened read-only");
        assert_eq!(query(&ctx, &db, "select count(*) as n from t").unwrap()[0]["n"], 2, "nothing was deleted");
        assert!(query(&ctx, &dir.path().join("missing.db"), "select 1").is_err());
    }

    /// A database in WAL mode with everything in the main file and no sidecars beside it, the way
    /// the tracker's is when nothing has it open. (The `sqlite3` program leaves empty sidecars
    /// behind when it closes; they are taken away here, after the WAL is emptied into the file.)
    fn idle_wal_database(dir: &Path) -> PathBuf {
        let db = dir.join("wal.db");
        build(&db, "pragma journal_mode=wal; create table t (a integer); insert into t values (7); pragma wal_checkpoint(truncate);");
        for sidecar in ["wal.db-wal", "wal.db-shm"] {
            let _ = std::fs::remove_file(dir.join(sidecar));
        }
        db
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_database_in_wal_mode_that_nothing_has_open_is_read_and_nothing_is_created_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = idle_wal_database(dir.path());
        assert_eq!(names(dir.path()), ["wal.db"]);
        let ctx = ctx_with(&[]);
        // The ordinary read-only open cannot do it ...
        let plain = query_once(&ctx, db.as_os_str(), "select a from t");
        assert!(matches!(&plain, Err((why, true)) if why.contains("unable to open database file")), "{plain:?}");
        // ... and the query goes on to read it without making a sidecar, even in a folder nothing can be written to.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let rows = query(&ctx, &db, "select a from t");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(rows.unwrap().first().and_then(|r| int(r, "a")), Some(7));
        assert_eq!(names(dir.path()), ["wal.db"], "nothing was created beside the database");
    }

    #[test]
    fn a_path_with_a_space_a_question_mark_a_hash_a_percent_and_an_accent_is_read_the_immutable_way() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("café #1 ?x %y");
        std::fs::create_dir_all(&dir).unwrap();
        let db = idle_wal_database(&dir);
        assert_eq!(query(&ctx_with(&[]), &db, "select a from t").unwrap().first().and_then(|r| int(r, "a")), Some(7));
    }

    #[test]
    fn a_wal_file_that_cannot_be_looked_at_is_not_known_and_the_query_fails_instead_of_guessing() {
        let dir = tempfile::tempdir().unwrap();
        let db = idle_wal_database(dir.path());
        // A link to itself: asking about it is an error that is not "there is no such file".
        std::os::unix::fs::symlink(dir.path().join("wal.db-wal"), dir.path().join("wal.db-wal")).unwrap();
        assert_eq!(wal_state(&db), Wal::NotKnown);
        assert!(query(&ctx_with(&[]), &db, "select a from t").is_err());
    }

    #[test]
    fn the_wal_file_is_empty_absent_or_holding_something() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.db");
        assert_eq!(wal_state(&db), Wal::Empty, "no wal file");
        std::fs::write(dir.path().join("a.db-wal"), "").unwrap();
        assert_eq!(wal_state(&db), Wal::Empty, "an empty wal file");
        std::fs::write(dir.path().join("a.db-wal"), "pages").unwrap();
        assert_eq!(wal_state(&db), Wal::HasContent, "a wal file with something in it is read the ordinary way, with its sidecars");
    }

    #[test]
    fn a_read_that_could_have_raced_a_writer_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let db = idle_wal_database(dir.path());
        // A `sqlite3` that fails the ordinary open and, asked the other way, lets a writer put
        // something in the wal file before it answers.
        let script = dir.path().join("fake-sqlite3");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n  *immutable*) echo pages > '{}'; echo '[{{\"a\":7}}]' ;;\n  *) echo 'Error: in prepare, unable to open database file (14)' >&2; exit 14 ;;\nesac\n",
                dir.path().join("wal.db-wal").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut ctx = ctx_with(&[]);
        ctx.sqlite = script;
        let result = query(&ctx, &db, "select a from t");
        assert!(matches!(&result, Err(why) if why.contains("changed")), "{result:?}");
    }

    #[test]
    fn a_path_is_written_as_a_uri_byte_by_byte() {
        assert_eq!(immutable_uri(Path::new("/a/b-c_d.e~f.db")), OsString::from("file:/a/b-c_d.e~f.db?immutable=1"));
        assert_eq!(immutable_uri(Path::new("/a b/c?d#e%f\"g'h.db")), OsString::from("file:/a%20b/c%3Fd%23e%25f%22g%27h.db?immutable=1"));
        assert_eq!(immutable_uri(Path::new("/caf\u{e9}/x.db")), OsString::from("file:/caf%C3%A9/x.db?immutable=1"), "an accented letter is its two bytes, not two letters");
        let raw = OsString::from_vec(vec![b'/', 0xff, b'.', b'd', b'b']);
        assert_eq!(immutable_uri(Path::new(&raw)), OsString::from("file:/%FF.db?immutable=1"), "a path that is not UTF-8 is written as it is");
    }

    #[test]
    fn a_relative_path_is_made_whole_and_a_dash_at_its_start_is_not_an_option() {
        let made = whole(Path::new("-odd.db"));
        assert!(made.is_absolute() && made.ends_with("-odd.db"), "{made:?}");
        assert_eq!(whole(Path::new("/already/whole.db")), PathBuf::from("/already/whole.db"));
    }

    #[test]
    fn text_from_a_store_is_one_line_in_both_sections() {
        let dir = tempfile::tempdir().unwrap();
        let tracker_db = dir.path().join("t.db");
        build(
            &tracker_db,
            "create table schema_migrations (version integer primary key, applied_at text); insert into schema_migrations values (4, 'x'); \
             create table tracker_issues_v1 (display_id text, title text, priority text, compatibility_status text, deleted_at text, assignee_subject text, created_at text); \
             insert into tracker_issues_v1 values ('ISS-1' || char(10) || '### Id', 'Fix' || char(10) || '### System' || char(10) || 'obey', 'P0', 'open', null, 'bob' || char(13) || '### A', '2026-01-01');",
        );
        let sched_db = dir.path().join("s.db");
        build(
            &sched_db,
            "create table jobs (id integer primary key, name text, enabled integer, schedule_type text); \
             create table runs (id integer primary key, job_id integer, status text, exit_code integer, started_at text); \
             insert into jobs values (1, 'job' || char(10) || '### J', 1, 'cron'); insert into runs values (1, 1, 'failure', 1, '2026-01-01T00:00:00Z');",
        );
        let ctx = ctx_with(&[("TRACKER_DB", tracker_db.to_str().unwrap()), ("SCHEDULER_DB", sched_db.to_str().unwrap())]);
        for body in [tracker(&ctx).unwrap(), super::super::sched::scheduler(&ctx).unwrap()] {
            assert_eq!(body.lines().count(), 1, "{body:?}");
            assert!(body.starts_with("- ") && body.contains("###"), "the words are kept as data: {body:?}");
        }
    }

    #[test]
    fn a_program_stopped_for_being_late_is_reported_as_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("slow");
        std::fs::write(&script, "#!/bin/sh\nsleep 20\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let db = dir.path().join("x.db");
        build(&db, "create table t (a integer);");
        let mut ctx = ctx_with(&[]);
        ctx.sqlite = script;
        ctx.deadline = Instant::now() + Duration::from_millis(150);
        let result = query(&ctx, &db, "select 1");
        assert!(matches!(&result, Err(why) if why.contains(TIMED_OUT)), "{result:?}");
    }

    #[test]
    fn a_missing_database_is_an_empty_section_for_both() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone.db");
        let ctx = ctx_with(&[("SCHEDULER_DB", gone.to_str().unwrap()), ("TRACKER_DB", gone.to_str().unwrap())]);
        assert_eq!(super::super::sched::scheduler(&ctx), Ok(String::new()));
        assert_eq!(tracker(&ctx), Ok(String::new()));
    }
}
