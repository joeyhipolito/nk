//! Support for tests of remote checks, here and in `nk-cli`: a stand-in for the `colab` tool.
//!
//! The real tool spends paid compute units, so no test calls it. [`write_stand_in`] writes a program that understands only what this
//! crate calls and keeps "the machine" in a folder (see `stand_in.py` for its words, and for the files that make a call hang, fail or
//! get lost). It behaves as the real tool was measured to: `exec` runs one cell at a time in one kernel and its exit code says nothing
//! about the cell, `ssh` is refused, `upload` makes no folder. Nothing here is used when remote checks are off.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The stand-in's text, with `@@DIR@@` where the folder that is "the machine's world" goes.
pub const STAND_IN: &str = include_str!("stand_in.py");

/// A real Python interpreter, found once: what `python3` on this process's PATH says its own executable is (resolved to its real path),
/// checked to run with nothing in its environment; otherwise `/usr/bin/python3`. A version manager's shim (a shell script that needs its
/// own variables and a home folder) is never what a test uses, and no test may depend on what `python3` on PATH is.
pub fn python() -> &'static Path {
    static FOUND: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| {
        let works = |path: &Path| {
            let text = path.to_string_lossy();
            path.is_absolute()
                && !text.contains(char::is_whitespace)
                && std::process::Command::new(path)
                    .args(["-c", "print(6 * 7)"])
                    .env_clear()
                    .stdin(std::process::Stdio::null())
                    .output()
                    .is_ok_and(|out| out.status.success() && out.stdout.starts_with(b"42"))
        };
        // Every `python3` on PATH in turn (one that is broken, as a shim without its home folder is, is passed over), then the usual
        // places; `/usr/bin/python3` last, because on a Mac it is itself a shim that adds variables of its own to what it starts.
        let mut candidates: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).map(|dir| dir.join("python3")).collect();
        candidates.extend(["/opt/homebrew/bin/python3", "/usr/local/bin/python3"].map(PathBuf::from));
        for candidate in candidates.iter().filter(|c| c.is_file()) {
            let asked = std::process::Command::new(candidate)
                .args(["-c", "import os, sys; print(os.path.realpath(sys.executable))"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()));
            if let Some(path) = asked.filter(|p| works(p)) {
                return path;
            }
        }
        PathBuf::from("/usr/bin/python3")
    })
}

/// Writes the stand-in program as `<dir>/colab` (executable) with `<dir>/world` as the folder it keeps the machine and its call log in.
/// Returns the program's path and the world's folder.
pub fn write_stand_in(dir: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let world = dir.join("world");
    std::fs::create_dir_all(&world)?;
    let program = dir.join("colab");
    // The first line names the real interpreter, never `env python3`: what `python3` on PATH is must not matter.
    let text = STAND_IN.replace("@@DIR@@", &world.display().to_string()).replacen("#!/usr/bin/env python3", &format!("#!{}", python().display()), 1);
    std::fs::write(&program, text)?;
    let mut perms = std::fs::metadata(&program)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&program, perms)?;
    // The kernel the stand-in hands its cells to: one process, started here (by the test, not by any call nk makes), that ends by
    // itself once the folder is gone.
    let started = std::process::Command::new(&program)
        .arg("__kernel")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !started.success() {
        return Err(std::io::Error::other("the stand-in's kernel did not start"));
    }
    Ok((program, world))
}

/// Panics when any call the stand-in heard had `ssh` among its arguments (not only as the command): nothing nk makes may ever ask for it.
/// Tests call this when their world is dropped (and do nothing when the thread is already panicking).
pub fn assert_no_ssh(world: &Path) {
    if std::thread::panicking() {
        return;
    }
    let text = std::fs::read_to_string(world.join("calls.log")).unwrap_or_default();
    for line in text.lines() {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            let any = value["args"].as_array().is_some_and(|args| args.iter().any(|a| a.as_str() == Some("ssh")));
            assert!(!any, "a call with `ssh` among its arguments: {line}");
        }
    }
}

/// The calls the stand-in has heard so far: the `sub` of each (`sessions`, `new`, `upload`, `exec-start` ...), oldest first.
pub fn calls(world: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(world.join("calls.log")).unwrap_or_default();
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|value| value["sub"].as_str().map(str::to_string))
        .collect()
}
