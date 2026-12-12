//! Starting curl, giving it the request on standard input, and waiting for it under a hard
//! time limit. Nothing here knows what a question is.

use nk_core::{Fault, FaultKind, Outcome};
use nk_proc::OwnSession;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// The most of an answer that is read. Jev's answers are a few hundred bytes.
const ANSWER_MAX: u64 = 64 * 1024;
/// How much of curl's own complaint is kept for an error message.
const STDERR_MAX: u64 = 2048;
/// How long past curl's own `--max-time` the process may take before it is killed.
const GRACE: Duration = Duration::from_millis(500);

/// Held while a child is being started. On macOS a pipe's close-on-exec flag is set a moment
/// after the pipe exists, so a child forked by another thread in that moment inherits the pipe
/// and keeps it open: a program waiting for the end of its input would then wait as long as
/// that stranger lives. Starting one curl at a time closes the gap between our own questions.
static SPAWNING: Mutex<()> = Mutex::new(());

/// What a finished curl left.
pub(crate) struct Done {
    pub stdout: Vec<u8>,
    pub elapsed: Duration,
}

/// Escapes a value for curl's config quoted-string syntax.
fn quote(value: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    for &byte in value {
        match byte {
            b'\\' | b'"' => out.extend_from_slice(&[b'\\', byte]),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            _ => out.push(byte),
        }
    }
    out.push(b'"');
}

/// The curl config document for one request: where to post, the headers (the key among
/// them) and the body. curl's own `Accept` and version-bearing `User-Agent` are sent empty
/// (`Name;`) so nothing else about this machine goes out.
pub(crate) fn curl_config(key: &str, body: &[u8]) -> Vec<u8> {
    let authorization = format!("Authorization: Bearer {key}");
    let lines: [(&str, &[u8]); 7] = [
        ("url", crate::EVALUATE_URL.as_bytes()),
        ("request", b"POST"),
        ("header", b"Content-Type: application/json"),
        ("header", b"Accept;"),
        ("header", b"User-Agent;"),
        ("header", authorization.as_bytes()),
        ("data-binary", body),
    ];
    let mut config = Vec::with_capacity(body.len() + 256);
    for (name, value) in lines {
        config.extend_from_slice(name.as_bytes());
        config.extend_from_slice(b" = ");
        quote(value, &mut config);
        config.push(b'\n');
    }
    config
}

/// Replaces every occurrence of `key` in `text`, so a message can be shown safely.
fn scrub(text: &str, key: &str) -> String {
    if key.is_empty() { text.to_string() } else { text.replace(key, "<key>") }
}

/// Kills the process group the child leads (it started in a session of its own, so its group
/// id is its pid). Safe Rust has no `killpg`, so the system's `kill` does it; if that cannot
/// be started the caller still kills the child itself.
fn kill_group(pid: u32) {
    let _ = Command::new("/bin/kill").args(["-KILL", "--"]).arg(format!("-{pid}")).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Runs `curl` with `config` on standard input and returns its output, or a fault.
///
/// curl is started with an empty environment, in a session of its own, with `-q` first so a
/// `.curlrc` is ignored, `--proto =https` so no other scheme is followed, no redirects, and
/// `--fail` so an HTTP error is an exit code. `timeout` is passed as `--max-time` and enforced
/// again from outside (curl killed after `timeout` plus half a second).
pub(crate) fn run(curl: &Path, config: &[u8], timeout: Duration, key: &str) -> Outcome<Done> {
    let started = Instant::now();
    let mut command = Command::new(curl);
    command
        .args(["-q", "--silent", "--show-error", "--fail", "--proto", "=https", "--max-time"])
        .arg(format!("{:.3}", timeout.as_secs_f64()))
        .args(["--config", "-"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .own_session();
    let spawned = {
        let _starting = SPAWNING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        command.spawn()
    };
    let mut child = spawned.map_err(|e| Fault::io(format!("could not start curl at {}: {}", curl.display(), e.kind())))?;

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Fault::internal("curl was started without its pipes"));
    };
    let config = config.to_vec();
    // A request bigger than the pipe would block a write made here while curl waits for us.
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(&config);
    });
    let out_reader = thread::spawn(move || {
        let mut buffer = Vec::new();
        let mut stdout = stdout;
        let _ = (&mut stdout).take(ANSWER_MAX + 1).read_to_end(&mut buffer);
        // Past the limit the rest is read and thrown away, so the program can finish.
        let _ = std::io::copy(&mut stdout, &mut std::io::sink());
        buffer
    });
    let err_reader = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr.take(STDERR_MAX).read_to_end(&mut buffer);
        buffer
    });

    let deadline = started + timeout + GRACE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                kill_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                // The readers are left to finish by themselves: a stray grandchild that kept
                // a pipe open must not hold the caller up.
                return Err(Fault::new(FaultKind::Timeout, format!("Jev did not answer within {:.1}s", timeout.as_secs_f64())));
            }
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => return Err(Fault::io(format!("could not wait for curl: {}", e.kind()))),
        }
    };
    let _ = writer.join();
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err_reader.join().unwrap_or_default()).into_owned();
    let elapsed = started.elapsed();
    let waited = || format!("Jev did not answer within {:.1}s", timeout.as_secs_f64());

    let Some(status) = status else { return Err(Fault::io("could not tell how curl ended")) };
    match status.code() {
        Some(0) => {}
        Some(28) => return Err(Fault::new(FaultKind::Timeout, waited())),
        Some(22) => return Err(Fault::io("the gateway refused the request (an HTTP error status)")),
        Some(code) => {
            let why = scrub(stderr.trim(), key);
            let why: String = why.chars().take(200).collect();
            return Err(Fault::io(format!("curl failed (exit code {code}){}", if why.is_empty() { String::new() } else { format!(": {why}") })));
        }
        None => return Err(Fault::io("curl was stopped by a signal")),
    }
    if stdout.len() as u64 > ANSWER_MAX {
        return Err(Fault::io("Jev's answer was larger than expected"));
    }
    Ok(Done { stdout, elapsed })
}
