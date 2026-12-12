//! `nk run --crew-channel` sends the run's events to the Nanika server. The real `nk` binary
//! runs against a fake `claude` and a fake `nika` that behaves like a small server (it keeps
//! what `nika run append` gives it, skips events it holds, and refuses a gap). Nothing
//! reaches a real Nanika server or a real agent.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::World;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const MISSION: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";

/// A fake `nika` for `nk run`. Its folder holds `calls.log` and `server.jsonl`. A file named
/// `old` in that folder makes it answer like a `nika` that has no `run` commands.
const NIKA_UP: &str = r##"#!/bin/sh
dir="$(dirname "$0")"
{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; } >> "$dir/calls.log"
srv="$dir/server.jsonl"
held() { if [ -f "$srv" ]; then wc -l < "$srv" | tr -d ' '; else echo 0; fi; }
case "$1" in
  send) n=$(cat "$dir/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$dir/n"; echo "{\"id\":\"msg_$n\"}" ;;
  run)
    if [ -f "$dir/old" ]; then echo 'crew: unknown command "run"; run `nika help`' >&2; exit 1; fi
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
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"##;

/// A world with the fake server-like `nika` in its own folder.
struct Up {
    world: World,
    nika: PathBuf,
}

impl Up {
    fn new() -> Self {
        let world = World::new();
        let nika = world.write("crew-up/crew", NIKA_UP);
        fs::set_permissions(&nika, fs::Permissions::from_mode(0o755)).unwrap();
        Self { world, nika }
    }

    fn dir(&self) -> PathBuf {
        self.nika.parent().unwrap().to_path_buf()
    }

    /// Runs `nk run` on a one-phase mission with the fake `claude`, the fake `nika`, and `extra` flags.
    fn nk_run(&self, extra: &[&str]) -> common::Ran {
        let mission = self.world.write("missions/build.md", MISSION);
        let repo = self.world.repo();
        let mut args = vec!["run", mission.to_str().unwrap(), "--repo", repo.to_str().unwrap()];
        args.extend_from_slice(extra);
        common::ran(self.world.command("claude-all", &[]).env("NK_CREW_BIN", &self.nika).args(&args))
    }

    /// Every call the fake `nika` recorded, as its arguments.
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

    /// The events the fake server holds.
    fn on_the_server(&self) -> Vec<Value> {
        let raw = fs::read_to_string(self.dir().join("server.jsonl")).unwrap_or_default();
        raw.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    /// The events in the run's own log on disk, and the run's id.
    fn local_log(&self) -> (String, Vec<Value>) {
        let ids = self.world.run_ids();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let raw = fs::read_to_string(self.world.runs().join(&ids[0]).join("events.jsonl")).unwrap();
        (ids[0].clone(), raw.lines().map(|l| serde_json::from_str(l).unwrap()).collect())
    }
}

#[test]
fn a_run_reported_to_nika_is_stored_on_the_server_equal_to_its_own_log_line_for_line() {
    let up = Up::new();
    let ran = up.nk_run(&["--crew-channel", "#runs"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(!ran.stderr.contains("warning: nika upload"), "{}", ran.stderr);

    let (run, local) = up.local_log();
    assert!(local.len() > 8, "a real run has a real trace: {} events", local.len());
    assert_eq!(up.on_the_server(), local, "every event, worker text and tool events included, in order, equal to the log");

    let creates = up.run_calls("create");
    assert_eq!(creates.len(), 1, "{creates:?}");
    let args = &creates[0];
    assert!(args.windows(2).any(|w| w == ["--id", run.as_str()]), "the engine's own run id: {args:?}");
    assert!(args.windows(2).any(|w| w == ["--channel", "#runs"]), "{args:?}");
    assert!(args.windows(2).any(|w| w == ["--thread", "msg_1"]), "the thread the run started: {args:?}");
    assert!(args.windows(2).any(|w| w[0] == "--title" && !w[1].is_empty()), "{args:?}");
    assert_eq!(local.last().unwrap()["type"], "run_finished", "the end is on the server too");
}

#[test]
fn no_upload_posts_the_thread_but_sends_no_events() {
    let up = Up::new();
    let ran = up.nk_run(&["--crew-channel", "#runs", "--no-upload"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(up.calls().iter().any(|c| c[0] == "send"), "the thread messages are still posted");
    assert!(up.calls().iter().all(|c| c[0] != "run"), "no run command: {:?}", up.calls());
    assert!(up.on_the_server().is_empty());
}

#[test]
fn an_old_nika_program_gets_one_warning_and_the_run_still_succeeds() {
    let up = Up::new();
    fs::write(up.dir().join("old"), "").unwrap();
    let ran = up.nk_run(&["--crew-channel", "#runs"]);
    assert_eq!(ran.code, 0, "an old nika program must not fail the run: {}", ran.stderr);
    assert_eq!(ran.stderr.matches("warning: nika upload:").count(), 1, "{}", ran.stderr);
    assert!(ran.stderr.contains("too old"), "{}", ran.stderr);
    assert_eq!(up.run_calls("create").len(), 1, "one try, then uploading is off for the run");
    assert!(up.run_calls("append").is_empty());
    assert!(up.calls().iter().any(|c| c[0] == "send"), "the thread messages still work");
}

#[test]
fn a_run_that_is_not_reported_to_nika_makes_no_nika_call_at_all() {
    let up = Up::new();
    let ran = up.nk_run(&[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(up.calls().is_empty(), "{:?}", up.calls());
}

#[test]
fn nk_help_names_the_no_upload_switch() {
    let up = Up::new();
    let shown = up.world.nk(&["--help"]);
    assert!(shown.stdout.contains("--no-upload") || shown.stderr.contains("--no-upload"), "{}{}", shown.stdout, shown.stderr);
}
