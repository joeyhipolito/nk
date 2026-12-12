//! Running `git` and `gh` as child programs, with a time limit and no shell.
//!
//! What a failed program says is kept cleaned (see `nk_core::env`): the standard error is cleaned
//! whole when it is read, and the call as a person would read it is cleaned whole before it is cut,
//! so no piece of a password in an address survives a cut.

use nk_core::env::clean;
use nk_core::{Fault, FaultKind, Outcome};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// What a finished child printed and how it ended.
pub(crate) struct Output {
    /// `None` when a signal ended it.
    pub code: Option<i32>,
    pub stdout: String,
    /// What the child said on standard error, cleaned whole.
    pub stderr: String,
}

impl Output {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// One program (`git` or `gh`) and the environment every call to it gets.
#[derive(Clone, Debug)]
pub(crate) struct Runner {
    pub program: PathBuf,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

impl Runner {
    /// A call of the program in `cwd` with `args`. Nothing runs until `run` or `must`.
    pub fn cmd<'a>(&'a self, cwd: &'a Path, args: &[&str]) -> Cmd<'a> {
        Cmd { runner: self, cwd, args: args.iter().map(|a| a.to_string()).collect(), stdin: None, env: Vec::new() }
    }
}

/// A call being built.
pub(crate) struct Cmd<'a> {
    runner: &'a Runner,
    cwd: &'a Path,
    args: Vec<String>,
    stdin: Option<Vec<u8>>,
    env: Vec<(String, String)>,
}

/// How many characters of a call are kept before it is cut.
const DESCRIBE_MAX: usize = 160;

impl Cmd<'_> {
    /// Text to feed the child on standard input. Without it, input is closed.
    pub fn stdin(mut self, text: &str) -> Self {
        self.stdin = Some(text.as_bytes().to_vec());
        self
    }

    /// One more environment variable for this call only.
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_string(), value.to_string()));
        self
    }

    /// The call as a person would read it, for error messages. It is cleaned whole and then cut:
    /// an address with a password in it, cut in the middle of the password, would leave the start
    /// of it.
    fn describe(&self) -> String {
        let name = self.runner.program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let text = clean(&format!("{name} {}", self.args.join(" ")));
        // The cut text is the first `DESCRIBE_MAX` characters and an ellipsis, as it always was.
        text.clip(DESCRIBE_MAX + 1).into_string()
    }

    /// Runs the child to the end. Fails only when it cannot start or runs out of time; a
    /// non-zero exit comes back as an ordinary `Output`.
    pub fn run(self) -> Outcome<Output> {
        let what = self.describe();
        let mut command = Command::new(&self.runner.program);
        command
            .args(&self.args)
            .current_dir(self.cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(self.runner.env.iter().map(|(k, v)| (k, v)))
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(if self.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| Fault::io(clean(&format!("cannot start `{}` for `{what}`: {e}", self.runner.program.display())).into_string()))?;
        if let (Some(mut pipe), Some(data)) = (child.stdin.take(), self.stdin) {
            // A child that stops reading early only breaks the pipe; that is not our failure.
            thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }
        let out_reader = child.stdout.take().map(|p| thread::spawn(move || read_all(p)));
        let err_reader = child.stderr.take().map(|p| thread::spawn(move || read_all(p)));
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(e) => return Err(Fault::io(format!("cannot wait for `{what}`: {e}"))),
            }
            if started.elapsed() >= self.runner.timeout {
                // Readers are left to finish by themselves: a grandchild may still hold the pipe.
                let _ = child.kill();
                let _ = child.wait();
                return Err(Fault::new(
                    FaultKind::Timeout,
                    format!("`{what}` did not finish in {} seconds and was stopped", self.runner.timeout.as_secs()),
                ));
            }
            thread::sleep(Duration::from_millis(10));
        };
        let stdout = out_reader.and_then(|t| t.join().ok()).unwrap_or_default();
        let stderr = err_reader.and_then(|t| t.join().ok()).unwrap_or_default();
        Ok(Output {
            code: status.code(),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            // Cleaned whole, here, so whatever is made of it later (quoted, cut, kept) holds no
            // secret and no piece of one.
            stderr: clean(&String::from_utf8_lossy(&stderr)).into_string(),
        })
    }

    /// Runs the child and returns its standard output, or an `Io` fault carrying its
    /// error text when it exits non-zero.
    pub fn must(self) -> Outcome<String> {
        let what = self.describe();
        let output = self.run()?;
        if output.success() {
            return Ok(output.stdout);
        }
        let code = output.code.map_or_else(|| "a signal".to_string(), |c| format!("exit {c}"));
        let said = if output.stderr.trim().is_empty() { output.stdout.trim() } else { output.stderr.trim() };
        Err(Fault::io(clean(&format!("`{what}` failed ({code}): {said}")).into_string()))
    }
}

/// Reads a pipe to its end.
fn read_all(mut pipe: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = pipe.read_to_end(&mut bytes);
    bytes
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    const PASSWORD: &str = "hunter2secret";

    fn sh() -> Runner {
        Runner { program: PathBuf::from("/bin/sh"), env: Vec::new(), timeout: Duration::from_secs(20) }
    }

    #[test]
    fn what_a_failed_program_said_is_cleaned_whole_when_it_is_read_and_when_it_is_quoted() {
        let runner = sh();
        let script = format!("echo \"fatal: unable to access 'https://deploy:{PASSWORD}@git.example/x.git/'\" >&2; exit 128");
        let output = runner.cmd(Path::new("/"), &["-c", &script]).run().unwrap();
        assert_eq!(output.code, Some(128));
        assert!(!output.stderr.contains(PASSWORD), "{}", output.stderr);
        assert!(output.stderr.contains("https://deploy:[redacted]@git.example/x.git/"), "{}", output.stderr);
        let fault = runner.cmd(Path::new("/"), &["-c", &script]).must().unwrap_err();
        assert!(!fault.message.contains(PASSWORD) && fault.message.contains("[redacted]"), "{}", fault.message);
    }

    #[test]
    fn a_call_is_cleaned_whole_before_it_is_cut_so_no_piece_of_a_password_survives_the_cut() {
        // The password would start a few characters before the cut at 160.
        let padding = " ".repeat(132);
        let script = format!(":{padding}https://deploy:{PASSWORD}@git.example/x; exit 1");
        let fault = sh().cmd(Path::new("/"), &["-c", &script]).must().unwrap_err();
        for piece in ["hunt", "hunter", PASSWORD] {
            assert!(!fault.message.contains(piece), "`{piece}` is in: {}", fault.message);
        }
        assert!(fault.message.contains("failed (exit 1)"), "{}", fault.message);
    }
}
