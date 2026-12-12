//! The `kb` section: one line saying whether the knowledge-search daemon answers, and how old
//! its mirror is when that is cheap to read.
//!
//! The daemon listens on a Unix socket and answers `GET /health` with a 200. The socket is found
//! as the daemon and the Go brief find it: `KB_SOCKET`, else `kb.sock` in `KB_DATA_DIR`, else in
//! `~/.alluka/kb`. The probe gets 300 ms. The mirror is the daemon's `index.db` (`KB_INDEX_DB`,
//! else in the data folder); its age is the newest modification time of that file and its `-wal`
//! sidecar, because a database in WAL mode takes its writes into the sidecar long before the main
//! file is touched.

use super::{Ctx, age};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

/// How long the daemon has to answer.
const PROBE: Duration = Duration::from_millis(300);

pub(super) fn section(ctx: &Ctx) -> Result<String, String> {
    let answering = socket(ctx).is_some_and(|path| answers(&path, PROBE));
    let mut line = format!("kb: {}", if answering { "answering" } else { "not answering" });
    if let Some(mirror) = mirror(ctx).and_then(|path| newest_mtime(&path)) {
        let old = SystemTime::now().duration_since(mirror).unwrap_or_default();
        line.push_str(&format!(" (mirror {} old)", age(old.as_millis() as u64)));
    }
    Ok(line)
}

fn data_dir(ctx: &Ctx) -> Option<PathBuf> {
    ctx.var("KB_DATA_DIR").map(PathBuf::from).or_else(|| ctx.home().map(|h| h.join(".alluka/kb")))
}

fn socket(ctx: &Ctx) -> Option<PathBuf> {
    ctx.var("KB_SOCKET").map(PathBuf::from).or_else(|| data_dir(ctx).map(|d| d.join("kb.sock")))
}

fn mirror(ctx: &Ctx) -> Option<PathBuf> {
    ctx.var("KB_INDEX_DB").map(PathBuf::from).or_else(|| data_dir(ctx).map(|d| d.join("index.db")))
}

/// The newest modification time of the database file and its `-wal` sidecar.
fn newest_mtime(db: &Path) -> Option<SystemTime> {
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    [db.to_path_buf(), PathBuf::from(wal)].iter().filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok()).max()
}

/// Whether the daemon behind `socket` answers `GET /health` with a 200 within `budget`. The
/// whole probe, the connection included, runs on its own thread, so a daemon that accepts and
/// never answers (or a full queue that never lets the connection through) costs `budget` and no more.
fn answers(socket: &Path, budget: Duration) -> bool {
    let (sender, receiver) = mpsc::channel();
    let socket = socket.to_path_buf();
    let spawned = std::thread::Builder::new().name("brief-kb".to_string()).spawn(move || {
        let _ = sender.send(probe(&socket, budget));
    });
    spawned.is_ok() && receiver.recv_timeout(budget).unwrap_or(false)
}

fn probe(socket: &Path, budget: Duration) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else { return false };
    if stream.set_read_timeout(Some(budget)).is_err() || stream.set_write_timeout(Some(budget)).is_err() {
        return false;
    }
    if stream.write_all(b"GET /health HTTP/1.0\r\nHost: kb\r\n\r\n").is_err() {
        return false;
    }
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status).is_ok() && status.contains("200")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    fn serve(path: &Path, reply: &'static [u8]) {
        let listener = UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 128];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(reply);
            }
        });
    }

    #[test]
    fn a_daemon_that_answers_200_answers_and_any_other_reply_or_none_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let (good, bad, none) = (dir.path().join("good.sock"), dir.path().join("bad.sock"), dir.path().join("none.sock"));
        serve(&good, b"HTTP/1.0 200 OK\r\n\r\nok");
        serve(&bad, b"HTTP/1.0 503 Service Unavailable\r\n\r\n");
        assert!(answers(&good, PROBE));
        assert!(!answers(&bad, PROBE));
        assert!(!answers(&none, PROBE), "nothing listens there");
    }

    #[test]
    fn a_daemon_that_accepts_and_stays_silent_costs_the_budget_and_no_more() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mute.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().flatten().collect();
            std::thread::sleep(Duration::from_secs(5));
            drop(held);
        });
        let started = Instant::now();
        assert!(!answers(&path, Duration::from_millis(100)));
        assert!(started.elapsed() < Duration::from_millis(400), "{:?}", started.elapsed());
    }

    #[test]
    fn the_mirrors_age_is_the_newer_of_the_database_and_its_wal_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.db");
        assert_eq!(newest_mtime(&db), None);
        std::fs::write(&db, "x").unwrap();
        let old = SystemTime::now() - Duration::from_secs(3 * 3600);
        std::fs::File::options().write(true).open(&db).unwrap().set_modified(old).unwrap();
        let main_only = newest_mtime(&db).unwrap();
        assert!(SystemTime::now().duration_since(main_only).unwrap() > Duration::from_secs(3 * 3600 - 5));
        std::fs::write(dir.path().join("index.db-wal"), "y").unwrap();
        let with_wal = newest_mtime(&db).unwrap();
        assert!(SystemTime::now().duration_since(with_wal).unwrap() < Duration::from_secs(60), "a fresh sidecar makes the mirror fresh");
    }
}
