//! A mission that goes all the way, with nothing made by hand: the real `nk` binary runs a real
//! mission on a real repository in a temporary folder with a fake worker, and then
//!
//! - the engine itself wrote `PlaceRecorded` into the run's log, right before the workspace is
//!   announced (round 3: so a log that has a workspace always has its place);
//! - `nk status` and `nk timeline` show the place, and `nk status --json` carries its fields;
//! - the upload called `nika run place` with it;
//! - `nk deliver` landed the work on the branch the run wrote down, not on the branch the old
//!   rule would have picked once the repository's current branch had changed.
//!
//! The fake `claude` creates `built.txt`; the fake `nika` behaves like a small server and records
//! every call. Nothing reaches a real agent or a real Nanika server.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{World, git};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const MISSION: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";

/// A fake `nika` for `nk run`: it keeps the events `nika run append` gives it, and records each
/// call in one step.
const NIKA: &str = r##"#!/bin/sh
dir="$(dirname "$0")"
rec=$({ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; }); printf '%s' "$rec" >> "$dir/calls.log"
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
          else echo "crew: conflict: gap" >&2; exit 1
          fi
        done < "$in"
        echo "{\"run\":\"r\",\"appended\":$stored,\"skipped\":$skipped,\"batches\":1}" ;;
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"##;

struct Mission {
    world: World,
    nika: PathBuf,
    /// The commit `main` was at before the run.
    head: String,
    id: String,
}

fn calls(nika: &std::path::Path) -> Vec<Vec<String>> {
    let raw = fs::read_to_string(nika.parent().unwrap().join("calls.log")).unwrap_or_default();
    raw.rsplit_once('\x1e')
        .map_or("", |(whole, _)| whole)
        .split('\x1e')
        .filter(|r| !r.is_empty())
        .map(|record| {
            let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
            args.pop();
            args
        })
        .collect()
}

/// Runs the mission once, for real, and returns the world it ran in.
fn run_the_mission() -> Mission {
    let world = World::new();
    let nika = world.write("crew-up/crew", NIKA);
    fs::set_permissions(&nika, fs::Permissions::from_mode(0o755)).unwrap();
    let head = git(&world.repo(), &["rev-parse", "main"]);
    let mission = world.write("missions/build.md", MISSION);
    let repo = world.repo();
    let ran = common::ran(
        world
            .command("claude-all", &[])
            .env("NK_CREW_BIN", &nika)
            .args(["run", mission.to_str().unwrap(), "--repo", repo.to_str().unwrap(), "--crew-channel", "#runs"]),
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let id = world.run_ids().pop().unwrap();
    Mission { world, nika, head, id }
}

fn events_of(m: &Mission) -> Vec<Value> {
    let raw = fs::read_to_string(m.world.runs().join(&m.id).join("events.jsonl")).unwrap();
    raw.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn short(commit: &str) -> &str {
    &commit[..7]
}

#[test]
fn the_engine_itself_writes_the_place_right_before_the_workspace_is_announced() {
    let m = run_the_mission();
    let events = events_of(&m);
    let ready = events.iter().position(|e| e["type"] == "workspace_ready").expect("a workspace");
    assert_eq!(events[ready]["base_commit"], m.head.as_str(), "the run started from main as it was");
    let places: Vec<&Value> = events.iter().filter(|e| e["type"] == "place_recorded").collect();
    assert_eq!(places.len(), 1, "written once: {places:?}");
    assert!(ready > 0 && events[ready - 1]["type"] == "place_recorded", "and right before the workspace: a log with a workspace always has its place");
    let place = &events[ready - 1];
    assert_eq!(place["base_ref"], "main");
    assert_eq!(place["target"], "main");
    assert_eq!(place["target_commit"], m.head.as_str());
    assert!(place["phase"].is_null() && place["attempt"].is_null());
}

#[test]
fn status_and_timeline_show_the_place_and_the_json_carries_its_fields() {
    let m = run_the_mission();
    let from = format!("from main at {}", short(&m.head));
    let lands = format!("meant to land in main (at {} when it started)", short(&m.head));

    let status = m.world.nk(&["status", &m.id]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    assert!(status.stdout.contains("place:") && status.stdout.contains(&from) && status.stdout.contains(&lands), "{}", status.stdout);

    let json: Value = serde_json::from_str(&m.world.nk(&["status", &m.id, "--json"]).stdout).unwrap();
    assert_eq!(json["place"]["base_ref"], "main");
    assert_eq!(json["place"]["target"], "main");
    assert_eq!(json["place"]["target_commit"], m.head.as_str());

    let timeline = m.world.nk(&["timeline", &m.id]);
    assert_eq!(timeline.code, 0, "{}", timeline.stderr);
    assert!(timeline.stdout.contains("meant to land in main"), "{}", timeline.stdout);
}

#[test]
fn the_upload_tells_nika_the_place_with_the_flags_that_are_known() {
    let m = run_the_mission();
    let places: Vec<Vec<String>> = calls(&m.nika).into_iter().filter(|c| c.first().map(String::as_str) == Some("run") && c.get(1).map(String::as_str) == Some("place")).collect();
    assert_eq!(places.len(), 1, "{places:?}");
    // No repository or computer id is known to a plain `nk run`, so no flag for them.
    assert_eq!(
        places[0],
        ["run", "place", m.id.as_str(), "--base-commit", m.head.as_str(), "--base-ref", "main", "--target", "main", "--target-commit", m.head.as_str()]
    );
}

#[test]
fn nk_deliver_lands_on_the_branch_the_run_wrote_down_whatever_the_repository_is_on_now() {
    let m = run_the_mission();
    let repo = m.world.repo();
    // The person moves to another branch afterwards. With no remote, the old rule would have
    // delivered into the branch the repository has checked out.
    git(&repo, &["checkout", "-q", "-b", "side"]);
    let ran = m.world.nk(&["deliver", &m.id, "--merge"]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains(&format!("merged nk/{} into main as ", m.id)), "{}", ran.stdout);
    assert_ne!(git(&repo, &["rev-parse", "main"]), m.head, "main took the work");
    assert_eq!(git(&repo, &["rev-parse", "side"]), m.head, "the branch the repository is on was left alone");
    let record: Value = serde_json::from_str(&fs::read_to_string(m.world.runs().join(&m.id).join("delivery.json")).unwrap()).unwrap();
    assert_eq!(record["target"], "main");
}

#[test]
fn nk_deliver_says_nothing_about_a_move_when_the_target_stands_where_the_run_wrote_it_down() {
    let m = run_the_mission();
    let dry = m.world.nk(&["deliver", &m.id, "--merge", "--dry-run"]);
    assert_eq!(dry.code, 0, "{}\n{}", dry.stdout, dry.stderr);
    assert!(!dry.stdout.contains("has moved since the run started"), "{}", dry.stdout);
    // Another commit lands on main after the run started: now it has moved.
    fs::write(m.world.repo().join("other.txt"), "someone else's work\n").unwrap();
    git(&m.world.repo(), &["add", "-A"]);
    git(&m.world.repo(), &["commit", "-q", "-m", "someone else"]);
    let moved = m.world.nk(&["deliver", &m.id, "--merge", "--dry-run"]);
    assert!(moved.stdout.contains("has moved since the run started") || moved.stderr.contains("has moved since the run started"), "{}\n{}", moved.stdout, moved.stderr);
}
