//! `nk run --crew-channel` sends the run's change to the Nanika server as one patch, and
//! `nk deliver` records how a run that reported to Nanika was delivered. The real `nk` binary
//! runs against a fake `claude` and a fake `nika` that keeps what it is given. Nothing
//! reaches a real Nanika server or a real agent.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{World, git};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const MISSION: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";

/// A fake `nika`. Its folder holds `calls.log`, `server.jsonl` and `patches.log` (each patch it
/// accepted, after a `PATCH` line). Flags are files in that folder: `no-patch` (`run patch` is
/// an unknown command) and `delivered-fails` (`run delivered` cannot reach the server).
const NIKA: &str = r##"#!/bin/sh
dir="$(dirname "$0")"
{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; } >> "$dir/calls.log"
srv="$dir/server.jsonl"
held() { if [ -f "$srv" ]; then wc -l < "$srv" | tr -d ' '; else echo 0; fi; }
case "$1" in
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  run)
    case "$2" in
      create) echo '{"id":"made","state":"running"}' ;;
      show) echo "{\"event_count\":$(held),\"state\":\"running\"}" ;;
      append)
        in="$dir/append.in"; cat > "$in"
        h=$(held); stored=0; skipped=0
        while IFS= read -r line; do
          seq=$(printf '%s' "$line" | sed -n 's/^{"seq":\([0-9]*\),.*/\1/p')
          if [ "$seq" -le "$h" ]; then skipped=$((skipped+1))
          elif [ "$seq" -eq $((h+1)) ]; then printf '%s\n' "$line" >> "$srv"; h=$((h+1)); stored=$((stored+1))
          else echo "crew: conflict: gap: the run holds events up to $h, send again from $((h+1))" >&2; exit 1
          fi
        done < "$in"
        echo "{\"run\":\"r\",\"appended\":$stored,\"skipped\":$skipped,\"batches\":1}" ;;
      patch)
        cat > "$dir/patch.in"
        if [ -f "$dir/no-patch" ]; then echo 'crew: unknown run command "patch"; use create, append, show or events' >&2; exit 1; fi
        echo PATCH >> "$dir/patches.log"; cat "$dir/patch.in" >> "$dir/patches.log"
        echo '{"run":"r","bytes":1}' ;;
      delivered)
        if [ -f "$dir/delivered-fails" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        echo '{"run":"r"}' ;;
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"##;

struct Up {
    world: World,
    nika: PathBuf,
}

impl Up {
    fn new() -> Self {
        let world = World::new();
        let nika = world.write("crew-up/crew", NIKA);
        fs::set_permissions(&nika, fs::Permissions::from_mode(0o755)).unwrap();
        Self { world, nika }
    }

    fn dir(&self) -> PathBuf {
        self.nika.parent().unwrap().to_path_buf()
    }

    fn command(&self) -> std::process::Command {
        let mut cmd = self.world.command("claude-all", &[]);
        cmd.env("NK_CREW_BIN", &self.nika);
        cmd
    }

    /// `nk run` on a one-phase mission with the fake `claude` and the fake `nika`.
    fn nk_run(&self, extra: &[&str]) -> common::Ran {
        let mission = self.world.write("missions/build.md", MISSION);
        let repo = self.world.repo();
        let mut args = vec!["run", mission.to_str().unwrap(), "--repo", repo.to_str().unwrap()];
        args.extend_from_slice(extra);
        common::ran(self.command().args(&args))
    }

    fn nk(&self, args: &[&str]) -> common::Ran {
        common::ran(self.command().args(args))
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let raw = fs::read_to_string(self.dir().join("calls.log")).unwrap_or_default();
        raw.split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                args
            })
            .collect()
    }

    fn run_calls(&self, what: &str) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(|c| c[0] == "run" && c.get(1).map(String::as_str) == Some(what)).collect()
    }

    /// Every patch the fake accepted, in order.
    fn patches(&self) -> Vec<String> {
        let raw = fs::read_to_string(self.dir().join("patches.log")).unwrap_or_default();
        raw.split("PATCH\n").filter(|b| !b.is_empty()).map(str::to_string).collect()
    }

    /// The only run in the world's runs folder.
    fn run_id(&self) -> String {
        let ids = self.world.run_ids();
        assert_eq!(ids.len(), 1, "{ids:?}");
        ids[0].clone()
    }
}

/// What git says the run changed: the diff from `base` to the run's branch, asked the way `nk-git` asks it.
fn expected_patch(repo: &std::path::Path, base: &str, run: &str) -> String {
    let out = std::process::Command::new("git")
        .current_dir(repo)
        .args(["diff", "--binary", "--no-color", "--no-ext-diff", "--no-textconv", "--src-prefix=a/", "--dst-prefix=b/"])
        .arg(format!("{base}..refs/heads/nk/{run}"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_run_reported_to_nika_sends_its_change_as_the_diff_git_gives_and_leaves_a_marker() {
    let up = Up::new();
    let base = git(&up.world.repo(), &["rev-parse", "main"]);
    let ran = up.nk_run(&["--crew-channel", "#runs", "--ask", "none"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(!ran.stderr.contains("warning: crew"), "{}", ran.stderr);

    let run = up.run_id();
    let expected = expected_patch(&up.world.repo(), &base, &run);
    assert!(expected.contains("diff --git a/built.txt b/built.txt") && expected.contains("+built by the fake"), "{expected}");
    let patches = up.patches();
    assert!(!patches.is_empty(), "the change reached the server");
    assert!(patches.iter().all(|p| *p == expected), "every patch sent is the run's whole change: {patches:?}");

    let calls = up.calls();
    let create = calls.iter().position(|c| c.get(1).map(String::as_str) == Some("create")).unwrap();
    let first_patch = calls.iter().position(|c| c.get(1).map(String::as_str) == Some("patch")).unwrap();
    assert!(create < first_patch, "the run exists on the server before its patch");
    assert_eq!(up.run_calls("patch")[0], ["run", "patch", run.as_str()]);

    let marker = fs::read_to_string(up.world.runs().join(&run).join("nika.json")).unwrap();
    assert!(marker.contains("\"#runs\"") && marker.contains("\"uploaded\":true"), "{marker}");
}

#[test]
fn no_upload_sends_no_patch_and_leaves_no_marker() {
    let up = Up::new();
    let ran = up.nk_run(&["--crew-channel", "#runs", "--ask", "none", "--no-upload"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(up.calls().iter().all(|c| c[0] != "run"), "no run command at all: {:?}", up.calls());
    assert!(up.patches().is_empty());
    assert!(!up.world.runs().join(up.run_id()).join("nika.json").exists());
}

#[test]
fn a_nika_that_has_runs_but_no_patch_command_gets_one_warning_and_the_run_still_succeeds() {
    let up = Up::new();
    fs::write(up.dir().join("no-patch"), "").unwrap();
    let ran = up.nk_run(&["--crew-channel", "#runs", "--ask", "none"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stderr.matches("no `run patch` command").count(), 1, "{}", ran.stderr);
    assert_eq!(up.run_calls("patch").len(), 1, "one try, then patches are off for the run");
    assert!(!up.run_calls("append").is_empty(), "the events still went up");
}

#[test]
fn delivering_a_run_that_reported_to_nika_records_each_way_of_delivering() {
    let up = Up::new();
    assert_eq!(up.nk_run(&["--crew-channel", "#runs", "--ask", "none", "--quiet"]).code, 0);
    let run = up.run_id();

    let out = up.world.path().join("out.patch");
    let patch = up.nk(&["deliver", &run, &format!("--patch={}", out.display())]);
    assert_eq!(patch.code, 0, "{}", patch.stderr);
    assert_eq!(up.run_calls("delivered").last().unwrap(), &["run", "delivered", run.as_str(), "--how", "patch"]);

    let merge = up.nk(&["deliver", &run, "--merge", "--again"]);
    assert_eq!(merge.code, 0, "{}", merge.stderr);
    assert_eq!(up.run_calls("delivered").last().unwrap(), &["run", "delivered", run.as_str(), "--how", "merge", "--target", "main"]);
    assert_eq!(up.run_calls("delivered").len(), 2);
}

#[test]
fn failing_to_record_a_delivery_is_a_warning_and_the_delivery_stands() {
    let up = Up::new();
    assert_eq!(up.nk_run(&["--crew-channel", "#runs", "--ask", "none", "--quiet"]).code, 0);
    let run = up.run_id();
    fs::write(up.dir().join("delivered-fails"), "").unwrap();

    let out = up.world.path().join("out.patch");
    let ran = up.nk(&["deliver", &run, &format!("--patch={}", out.display())]);
    assert_eq!(ran.code, 0, "a delivery that happened is not failed by Nanika: {}", ran.stderr);
    assert!(ran.stderr.contains("warning: could not tell Nanika how") && ran.stderr.contains("cannot reach the server"), "{}", ran.stderr);
    assert!(out.exists(), "the patch file was written");
    assert!(up.world.runs().join(&run).join("delivery.json").exists(), "and the delivery was recorded locally");
}

#[test]
fn a_run_that_never_reported_to_nika_makes_no_nika_call_when_it_is_delivered() {
    let up = Up::new();
    assert_eq!(up.nk_run(&["--ask", "none", "--quiet"]).code, 0);
    let run = up.run_id();
    let out = up.world.path().join("out.patch");
    let ran = up.nk(&["deliver", &run, &format!("--patch={}", out.display())]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(up.calls().is_empty(), "{:?}", up.calls());
}

#[test]
fn nk_help_says_the_change_goes_to_nika_and_the_delivery_is_recorded() {
    let up = Up::new();
    let shown = up.world.nk(&["--help"]);
    let text = format!("{}{}", shown.stdout, shown.stderr);
    assert!(text.contains("nika run patch") && text.contains("nika run delivered"), "{text}");
}
