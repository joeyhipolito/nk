//! Round 7, item 1: everything written to a run's log passes the one cleaner where it is written,
//! so a maker of text that knows nothing about secrets is covered too. Here the maker is `git`:
//! its failed fetch puts what it said on standard error into a warning, and the wiring puts that
//! warning in the run's log as a note. A fake `git` first on `PATH` says an address with a password
//! in it when it is asked to fetch (and is the real `git` for everything else); the password is
//! nowhere in the log of the run, in what `nk` printed, or in what `nk status` shows.
//!
//! The real `nk` binary, a real mission on a real repository in a temporary folder, a fake worker.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{World, git, ran};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const MISSION: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";
const PASSWORD: &str = "hunter2secret";

/// Where the real `git` is.
fn real_git() -> String {
    let out = Command::new("sh").args(["-c", "command -v git"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_failed_fetch_whose_words_carry_an_address_with_a_password_leaves_the_password_out_of_the_runs_log_and_everything_shown() {
    let world = World::new();
    // The repository has a remote, so the run tries to fetch it.
    git(&world.repo(), &["remote", "add", "origin", "https://deploy@git.example/x.git"]);
    let fake = world.write(
        "fakebin/git",
        &format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = fetch ]; then\n    echo \"fatal: unable to access 'https://deploy:{PASSWORD}@git.example/x.git/': Could not resolve host: git.example\" >&2\n    exit 128\n  fi\ndone\nexec {} \"$@\"\n",
            real_git()
        ),
    );
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let mission = world.write("missions/m.txt", MISSION);
    let path = format!("{}:{}", fake.parent().unwrap().display(), std::env::var("PATH").unwrap_or_default());
    let ran = ran(world.command("claude-all", &[]).env("PATH", path).args(["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap()]));
    assert_eq!(ran.code, 0, "the run goes on from what is already here: {}\n{}", ran.stdout, ran.stderr);

    let id = world.run_ids().into_iter().next().expect("one run");
    let log = fs::read_to_string(world.runs().join(&id).join("events.jsonl")).unwrap();
    assert!(log.contains("fetch from origin failed"), "the warning is in the log: {log}");
    assert!(!log.contains(PASSWORD), "the password is in the run's log: {log}");
    assert!(log.contains("https://deploy:[redacted]@git.example/x.git/"), "what git said is there, cleaned: {log}");
    assert!(!ran.stdout.contains(PASSWORD) && !ran.stderr.contains(PASSWORD), "the password was printed:\n{}\n{}", ran.stdout, ran.stderr);
    for words in [world.nk(&["status", &id]), world.nk(&["timeline", &id]), world.nk(&["status", &id, "--json"])] {
        assert!(!words.stdout.contains(PASSWORD) && !words.stderr.contains(PASSWORD), "{}", words.stdout);
    }
}
