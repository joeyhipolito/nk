//! One call to a program, with a hard limit.
//!
//! Every call to the `colab` tool (and the `git` that lists what is sent) goes through [`call`]: the program is started
//! owned and in a session of its own (`nk_proc`), watched, and ended with everything it started when it ends, when its
//! limit passes, when the run is cancelled, and when the call is dropped by an unwind. No call outlives its limit and
//! nothing is left running here. Only the end of the output is kept, so a program that prints a great deal cannot use a
//! great deal of memory.

use nk_core::{CancelToken, Fault, Outcome};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How often the supervising loop looks at the program, the clock and the cancel flag.
const POLL: Duration = Duration::from_millis(10);
/// With `call.lock`, how long a call stays quiet after it gave its turn back, so that a waiter that polls every [`POLL`] gets it.
const HAND_OVER: Duration = Duration::from_millis(40);
/// After the end, how long to wait for the output pipes to close.
const GRACE: Duration = Duration::from_secs(2);
/// The bytes of output kept by default: the end of it.
pub const KEEP_BYTES: usize = 256 * 1024;

/// What one call asks for.
pub struct Call<'a> {
    /// The program to start.
    pub program: &'a Path,
    /// Its arguments, one by one: nothing goes through a shell.
    pub args: &'a [String],
    /// What to write on its standard input, then close it. `None` closes it at once.
    pub stdin: Option<&'a [u8]>,
    /// The folder to start in, when it matters.
    pub dir: Option<&'a Path>,
    /// How long it may run. At the limit it is ended.
    pub limit: Duration,
    /// How many bytes of the end of standard output to keep (standard error keeps [`KEEP_BYTES`]).
    pub keep_stdout: usize,
    /// Variables to set on the program, on top of the few it is passed (`PASSED_VARIABLES`). A call of `git` sets
    /// `nk_git::GIT_ENV` here.
    pub env: &'a [(&'a str, &'a str)],
}

/// How a call went.
#[derive(Debug)]
pub enum Called {
    /// The program ran to its end. `truncated` is true when more than `keep_stdout` bytes were printed.
    /// `raw` is the same standard output as bytes, as the program wrote them (`stdout` has what is not UTF-8 replaced).
    Exited { code: Option<i32>, stdout: String, stderr: String, truncated: bool, raw: Vec<u8> },
    /// The limit passed first; the program was ended.
    TimedOut,
    /// The run was cancelled first; the program was ended.
    Cancelled,
    /// The program could not be started (the reason).
    NotStarted(String),
    /// With `call.lock`: the wait for the call's turn at the tool ran out, so the call was not made and nothing was asked of the
    /// machine. It is not the machine's silence: the tool was busy with another check's call (the reason says for how long).
    NoTurn(String),
}

/// A program that was started owned and is watched: ended through the watch and collected by [`Running::end`], and by being
/// dropped without that.
struct Running {
    child: Child,
    owned: nk_proc::Owned,
    watch: Option<nk_proc::Watch>,
    status: Option<std::process::ExitStatus>,
    over: bool,
}

impl Running {
    fn end(&mut self) -> Option<std::process::ExitStatus> {
        if !self.over {
            self.over = true;
            match self.watch.take() {
                Some(watch) => {
                    let _ = watch.end();
                }
                None => {
                    let _ = nk_proc::end_owned(&self.owned);
                }
            }
            let _ = self.child.kill();
            self.status = self.child.wait().ok();
        }
        self.status
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// The end of a stream, never holding much more than twice what it keeps.
struct Tail {
    keep: usize,
    bytes: Vec<u8>,
    dropped: bool,
}

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > self.keep * 2 {
            let excess = self.bytes.len() - self.keep;
            self.bytes.drain(..excess);
            self.dropped = true;
        }
    }
    fn text(&self) -> (String, bool) {
        let start = self.bytes.len().saturating_sub(self.keep);
        (String::from_utf8_lossy(&self.bytes[start..]).into_owned(), self.dropped || self.bytes.len() > self.keep)
    }
}

/// Drains `reader` into a [`Tail`] on its own thread. The receiver says when the stream has ended.
fn drain(mut reader: impl Read + Send + 'static, keep: usize) -> (Arc<Mutex<Tail>>, mpsc::Receiver<()>) {
    let tail = Arc::new(Mutex::new(Tail { keep, bytes: Vec::new(), dropped: false }));
    let (done, ended) = mpsc::channel();
    let shared = Arc::clone(&tail);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => shared.lock().unwrap_or_else(|p| p.into_inner()).push(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });
    (tail, ended)
}

/// The variables a program started by [`call`] is given, and no others.
pub const PASSED_VARIABLES: [&str; 7] = ["HOME", "PATH", "USER", "LOGNAME", "LANG", "LC_ALL", "TMPDIR"];

/// Runs one program with its limit. `started` is called as `nk_proc::Owned` is known, exactly as a checker's is: once before the
/// program is started with the tag alone (`0, 0, tag`), and once it runs with all three; a fault from it ends the call (the
/// program is not started, or is ended) and is the call's fault. Pass `&|_, _, _| Ok(())` to tell nobody.
pub fn call(call: &Call<'_>, cancel: &CancelToken, started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<Called> {
    call_serialized(call, cancel, started, None)
}

/// A lock that lets one call at a time reach the tool. Held for the length of the call; it is the last lock a call takes
/// and nothing else is waited for while it is held.
pub struct CallLock<'a> {
    /// The lock file (an flock made as `machine.lock` is).
    pub path: &'a Path,
    /// How long a call waits for its turn. The wait is not counted in the call's own limit.
    pub wait: Duration,
}

/// [`call`], taking its turn first when `serial` says so: with a lock, a call waits for the one before it to end (looking at `cancel`
/// while it waits: a cancel is `Called::Cancelled` and nothing is started), and when the wait runs out the call is not made and counts as
/// not made (`Called::NoTurn`). With `None` it is exactly [`call`].
pub fn call_serialized(call: &Call<'_>, cancel: &CancelToken, started: &dyn Fn(u32, u64, u64) -> Outcome<()>, serial: Option<&CallLock<'_>>) -> Outcome<Called> {
    let called = call_in_turn(call, cancel, started, serial);
    if serial.is_some() {
        // The lock is polled, not queued, and a check that waits for its result asks again the moment its last ask is answered: without a
        // pause, that ask takes the lock back before a waiter's next poll and the waiter can starve for its whole wait (seen once in
        // thirty runs of a two-check test). The turn is given back by now (it ended with `call_in_turn`); a few polls of quiet let a waiter in.
        std::thread::sleep(HAND_OVER);
    }
    called
}

fn call_in_turn(call: &Call<'_>, cancel: &CancelToken, started: &dyn Fn(u32, u64, u64) -> Outcome<()>, serial: Option<&CallLock<'_>>) -> Outcome<Called> {
    if cancel.is_cancelled() {
        return Ok(Called::Cancelled);
    }
    let _turn = match serial {
        None => None,
        Some(lock) => {
            if let Some(dir) = lock.path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| Fault::io(format!("cannot make {}: {e}", dir.display())))?;
            }
            let began = Instant::now();
            loop {
                match nk_proc::HeldLock::try_take(lock.path) {
                    Ok(Some(held)) => break Some(held),
                    Ok(None) => {}
                    Err(e) => return Err(Fault::io(format!("cannot take the lock for calls to the tool ({}): {e}", lock.path.display()))),
                }
                if cancel.is_cancelled() {
                    return Ok(Called::Cancelled);
                }
                if began.elapsed() >= lock.wait {
                    return Ok(Called::NoTurn(format!("the tool was in use by another call for {} s: this call was not made", lock.wait.as_secs())));
                }
                std::thread::sleep(POLL);
            }
        }
    };
    let mut command = Command::new(call.program);
    // Nothing of this Mac's environment goes to a program that talks to another machine, nor to `git` (which would read a
    // `GIT_DIR` or `GIT_INDEX_FILE` a hook left): only what a program needs to find its own files and speak.
    command.env_clear();
    for name in PASSED_VARIABLES {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for (name, value) in call.env {
        command.env(name, value);
    }
    command
        .args(call.args)
        .stdin(if call.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = call.dir {
        command.current_dir(dir);
    }
    let tag = nk_proc::new_tag();
    started(0, 0, tag)?;
    let spawned = nk_proc::start_owned_tagged(&mut command, tag);
    drop(command);
    let (mut child, owned) = match spawned {
        Ok(pair) => pair,
        Err(e) => return Ok(Called::NotStarted(format!("could not start {}: {e}", call.program.display()))),
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut running = Running { child, owned, watch: Some(nk_proc::Watch::start(&owned)), status: None, over: false };
    let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
        running.end();
        return Err(Fault::io("cannot read the output of a program that was started"));
    };
    let (out, out_ended) = drain(stdout, call.keep_stdout);
    let (err, err_ended) = drain(stderr, KEEP_BYTES);
    if let Err(fault) = started(owned.pid, owned.started, owned.tag) {
        running.end();
        let _ = out_ended.recv_timeout(GRACE);
        return Err(fault);
    }
    // What is to be written is written on a thread of its own, so that a program that does not read cannot hold the call.
    if let (Some(mut pipe), Some(data)) = (stdin, call.stdin) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&data);
        });
    }
    let began = Instant::now();
    let mut outcome = None;
    let status = loop {
        if nk_proc::has_ended(&owned) {
            break running.end();
        }
        if cancel.is_cancelled() {
            outcome = Some(Called::Cancelled);
            running.end();
            break None;
        }
        if began.elapsed() >= call.limit {
            outcome = Some(Called::TimedOut);
            running.end();
            break None;
        }
        std::thread::sleep(POLL);
    };
    // The program is done and ended with what it left; once the pipes close we have all of the output.
    let _ = out_ended.recv_timeout(GRACE);
    let _ = err_ended.recv_timeout(Duration::from_millis(200));
    if let Some(over) = outcome {
        return Ok(over);
    }
    let (stdout, truncated, raw) = {
        let kept = out.lock().unwrap_or_else(|p| p.into_inner());
        let (text, truncated) = kept.text();
        (text, truncated, kept.bytes[kept.bytes.len().saturating_sub(kept.keep)..].to_vec())
    };
    let (stderr, _) = err.lock().unwrap_or_else(|p| p.into_inner()).text();
    Ok(Called::Exited { code: status.and_then(|s| s.code()), stdout, stderr, truncated, raw })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn sh(script: &str, limit: Duration, stdin: Option<&[u8]>) -> Called {
        let args = vec!["-c".to_string(), script.to_string()];
        let spec = Call { program: Path::new("/bin/sh"), args: &args, stdin, dir: None, limit, keep_stdout: 64, env: &[] };
        call(&spec, &CancelToken::new(), &|_, _, _| Ok(())).unwrap()
    }

    #[test]
    fn a_call_gives_its_exit_code_and_the_end_of_what_it_printed_and_takes_what_it_is_given_on_stdin() {
        match sh("cat; echo err >&2; exit 3", Duration::from_secs(5), Some(b"hello")) {
            Called::Exited { code, stdout, stderr, .. } => {
                assert_eq!((code, stdout.as_str(), stderr.trim()), (Some(3), "hello", "err"));
            }
            other => panic!("{other:?}"),
        }
        match sh("i=0; while [ $i -lt 200 ]; do echo line-$i; i=$((i+1)); done", Duration::from_secs(5), None) {
            Called::Exited { stdout, truncated, .. } => {
                assert!(truncated && stdout.len() <= 64 && stdout.ends_with("line-199\n"), "only the end is kept: {stdout:?}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_call_that_hangs_is_ended_at_its_limit_with_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("sleep 60 & echo $! > {}; wait", pid_file.display());
        let began = Instant::now();
        assert!(matches!(sh(&script, Duration::from_millis(600), None), Called::TimedOut));
        assert!(began.elapsed() < Duration::from_secs(5), "ended at the limit, not at the program's end");
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        assert!(gone(pid.trim()), "what the program started is gone");
    }

    #[test]
    fn a_cancel_ends_the_call_and_a_program_that_is_not_there_is_not_started() {
        let token = CancelToken::new();
        let waiter = token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            waiter.cancel();
        });
        let args = vec!["-c".to_string(), "sleep 60".to_string()];
        let spec = Call { program: Path::new("/bin/sh"), args: &args, stdin: None, dir: None, limit: Duration::from_secs(30), keep_stdout: 64, env: &[] };
        let began = Instant::now();
        assert!(matches!(call(&spec, &token, &|_, _, _| Ok(())).unwrap(), Called::Cancelled));
        assert!(began.elapsed() < Duration::from_secs(5));
        let missing = Call { program: Path::new("/no/such/tool"), args: &[], stdin: None, dir: None, limit: Duration::from_secs(1), keep_stdout: 64, env: &[] };
        assert!(matches!(call(&missing, &CancelToken::new(), &|_, _, _| Ok(())).unwrap(), Called::NotStarted(_)));
    }

    #[test]
    fn a_call_tells_the_caller_what_it_started_and_a_refusal_means_it_is_not_started() {
        let seen = Mutex::new(Vec::new());
        let args = vec!["-c".to_string(), "exit 0".to_string()];
        let spec = Call { program: Path::new("/bin/sh"), args: &args, stdin: None, dir: None, limit: Duration::from_secs(5), keep_stdout: 64, env: &[] };
        call(&spec, &CancelToken::new(), &|pid, started, tag| {
            seen.lock().unwrap().push((pid, started, tag));
            Ok(())
        })
        .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].0 == 0 && seen[0].1 == 0 && seen[0].2 != 0, "the tag alone first");
        assert!(seen[1].0 != 0 && seen[1].2 == seen[0].2, "then all three, with the same tag");
        drop(seen);
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("ran");
        let args = vec!["-c".to_string(), format!("touch {}", marker.display())];
        let spec = Call { program: Path::new("/bin/sh"), args: &args, stdin: None, dir: None, limit: Duration::from_secs(5), keep_stdout: 64, env: &[] };
        let refused = call(&spec, &CancelToken::new(), &|_, _, _| Err(Fault::io("no record")));
        assert!(refused.is_err() && !marker.exists(), "a record that cannot be written means the program is not started");
    }

    /// True once no process with this id exists, waiting a little for the system to reap it.
    pub(crate) fn gone(pid: &str) -> bool {
        for _ in 0..200 {
            let alive = Command::new("kill").args(["-0", pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
            if !alive {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }
}
