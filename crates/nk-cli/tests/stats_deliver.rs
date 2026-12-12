//! End-to-end tests for `nk stats` and `nk deliver`. The real `nk` binary runs missions
//! against a fake `claude`, then reads the runs it left (`stats`) or delivers their work
//! (`deliver`) in throwaway git repositories, with a fake `gh` and a local bare repository as
//! the remote. Nothing here reaches a real agent, a real remote or the real `gh`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Ran, World, git};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const PASSING: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";
/// The fake `claude` creates `built.txt`, never `nothing.txt`, and one attempt is all it gets.
const FAILING: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f nothing.txt | ATTEMPTS: 1\n";
const PR_URL: &str = "https://example.test/acme/widgets/pull/7";

/// A fake `gh`: logs its arguments to `$GH_LOG`, keeps the pull request body in `$GH_BODY`,
/// and prints a pull request address, as `gh pr create` does.
const FAKE_GH: &str = r##"#!/bin/sh
echo "$@" >> "$GH_LOG"
case "$1" in
  --version) echo "gh version 2.51.0 (fake)" ;;
  pr) cat > "$GH_BODY"; echo "Creating pull request"; echo "https://example.test/acme/widgets/pull/7" ;;
esac
"##;

fn run_mission(world: &World, text: &str) -> Ran {
    let mission = world.write("missions/m.md", text);
    world.nk(&["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--ask", "none", "--quiet"])
}

/// Runs a passing mission and returns the run's id.
fn accepted_run(world: &World) -> String {
    let ran = run_mission(world, PASSING);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    world.run_ids().pop().unwrap()
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

// ----------------------------------------------------------------------------- stats

#[test]
fn stats_on_a_folder_with_no_runs_is_one_plain_line_and_exit_zero() {
    let world = World::new();
    for args in [&["stats"][..], &["stats", "trend"], &["stats", "oddities"]] {
        let ran = world.nk(args);
        assert_eq!(ran.code, 0, "{args:?}: {}", ran.stderr);
        assert_eq!(ran.stdout.trim_end(), format!("no runs in {} yet", world.runs().display()), "{args:?}");
        assert_eq!(ran.stdout.lines().count(), 1);
    }
}

#[test]
fn stats_on_a_missing_runs_folder_is_also_no_runs() {
    let world = World::new();
    let ran = world.nk(&["--runs-dir", world.path().join("never-made").to_str().unwrap(), "stats"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.starts_with("no runs in "), "{}", ran.stdout);
}

#[test]
fn stats_with_json_and_no_runs_is_still_json() {
    let world = World::new();
    let summary = json(&world.nk(&["stats", "--json"]).stdout);
    assert_eq!(summary["runs"], 0);
    assert_eq!(json(&world.nk(&["stats", "trend", "--json"]).stdout), json("[]"));
    assert_eq!(json(&world.nk(&["stats", "oddities", "--json"]).stdout), json("[]"));
}

#[test]
fn stats_summarises_an_accepted_and_a_failed_run() {
    let world = World::new();
    accepted_run(&world);
    let failed = run_mission(&world, FAILING);
    assert_eq!(failed.code, 1, "{}", failed.stderr);

    let ran = world.nk(&["stats"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("Runs: 2 (all runs)"), "{}", ran.stdout);
    assert!(ran.stdout.contains("accepted 1, failed 1, cancelled 0, running 0, unreadable 0"), "{}", ran.stdout);
    assert!(ran.stdout.contains("share accepted: 50.0% (of 2 accepted or failed)"), "{}", ran.stdout);

    let summary = json(&world.nk(&["stats", "--json"]).stdout);
    assert_eq!(summary["runs"], 2);
    assert_eq!(summary["outcomes"]["accepted"], 1);
    assert_eq!(summary["outcomes"]["failed"], 1);
    assert_eq!(summary["failure_reasons"][0]["reason"], "check_failed");
}

#[test]
fn stats_windows_limit_the_runs_and_a_bad_window_is_a_usage_error() {
    let world = World::new();
    accepted_run(&world);
    run_mission(&world, FAILING);
    let last = world.nk(&["stats", "--window", "last 1 run", "--json"]);
    assert_eq!(last.code, 0, "{}", last.stderr);
    assert_eq!(json(&last.stdout)["runs"], 1);
    let loose = world.nk(&["stats", "--window", "last", "2", "runs", "--json"]);
    assert_eq!(json(&loose.stdout)["runs"], 2);
    let recent = json(&world.nk(&["stats", "--window", "last 7 days", "--json"]).stdout);
    assert_eq!(recent["runs"], 2);
    let bad = world.nk(&["stats", "--window", "yesterday"]);
    assert_eq!(bad.code, 2);
    assert!(bad.stderr.contains("--window"), "{}", bad.stderr);
}

#[test]
fn stats_trend_counts_the_runs_by_day_and_week() {
    let world = World::new();
    accepted_run(&world);
    run_mission(&world, FAILING);
    let day = world.nk(&["stats", "trend"]);
    assert_eq!(day.code, 0, "{}", day.stderr);
    let lines: Vec<&str> = day.stdout.lines().collect();
    assert!(lines[0].starts_with("day") && lines[0].contains("accepted"), "{}", day.stdout);
    assert_eq!(lines.len(), 2, "both runs started on one day: {}", day.stdout);
    assert!(lines[1].contains("50%"), "{}", day.stdout);
    let weekly = json(&world.nk(&["stats", "trend", "--by", "week", "--json"]).stdout);
    assert_eq!(weekly.as_array().unwrap().len(), 1);
    assert_eq!(weekly[0]["runs"], 2);
    assert_eq!((weekly[0]["accepted"].clone(), weekly[0]["failed"].clone()), (Value::from(1), Value::from(1)));
}

#[test]
fn stats_oddities_says_nothing_looks_wrong_for_a_handful_of_ordinary_runs() {
    let world = World::new();
    accepted_run(&world);
    let ran = world.nk(&["stats", "oddities"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout.trim_end(), "nothing looks wrong across 1 run");
    assert_eq!(json(&world.nk(&["stats", "oddities", "--json"]).stdout), json("[]"));
}

#[test]
fn an_unreadable_run_is_counted_not_a_crash() {
    let world = World::new();
    accepted_run(&world);
    let broken = world.runs().join("run_broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(broken.join("events.jsonl"), "this is not an event\n").unwrap();
    let ran = world.nk(&["stats"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("Runs: 2") && ran.stdout.contains("unreadable 1"), "{}", ran.stdout);
    let trend = world.nk(&["stats", "trend"]);
    assert_eq!(trend.code, 0, "{}", trend.stderr);
    assert!(trend.stdout.contains("1 run could not be read and is counted only as unreadable"), "{}", trend.stdout);
    let odd = world.nk(&["stats", "oddities"]);
    assert_eq!(odd.code, 0);
}

#[test]
fn stats_never_changes_the_runs_folder() {
    let world = World::new();
    let id = accepted_run(&world);
    let log = world.runs().join(&id).join("events.jsonl");
    let before = fs::read(&log).unwrap();
    for args in [&["stats"][..], &["stats", "trend"], &["stats", "oddities", "--json"]] {
        world.nk(args);
    }
    assert_eq!(fs::read(&log).unwrap(), before);
    assert_eq!(world.run_ids(), [id]);
}

// --------------------------------------------------------------------------- deliver

fn branch_of(id: &str) -> String {
    format!("nk/{id}")
}

fn patch_folder(world: &World, name: &str) -> PathBuf {
    let dir = world.path().join(name);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn patch_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    files
}

#[test]
fn a_patch_dry_run_says_what_it_would_do_and_writes_nothing() {
    let world = World::new();
    let id = accepted_run(&world);
    let out = patch_folder(&world, "patches");
    let ran = world.nk(&["deliver", &id, &format!("--patch={}", out.display()), "--dry-run"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("git format-patch --stdout --binary"), "{}", ran.stdout);
    assert!(ran.stdout.contains("# dry run: nothing was changed"), "{}", ran.stdout);
    assert!(patch_files(&out).is_empty(), "a dry run writes no file");
    assert!(!world.runs().join(&id).join("delivery.json").exists());
}

#[test]
fn a_patch_is_written_into_the_folder_and_applies_to_the_base() {
    let world = World::new();
    let id = accepted_run(&world);
    let out = patch_folder(&world, "patches");
    let ran = world.nk(&["deliver", &id, "--patch", out.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = patch_files(&out);
    assert_eq!(files.len(), 1, "{}", ran.stdout);
    let text = fs::read_to_string(&files[0]).unwrap();
    assert!(text.contains("built.txt"), "{text}");
    assert!(ran.stdout.contains(&format!("wrote {}", files[0].display())), "{}", ran.stdout);
    assert!(ran.stdout.contains("recorded in "), "{}", ran.stdout);
    // The patch applies to the repository's base commit.
    git(&world.repo(), &["apply", "--check", files[0].to_str().unwrap()]);
    // The repository itself was not touched.
    assert!(!world.repo().join("built.txt").exists());
    let record = json(&fs::read_to_string(world.runs().join(&id).join("delivery.json")).unwrap());
    assert_eq!(record["mode"], "patch");
}

#[test]
fn a_second_delivery_is_refused_until_again_is_given() {
    let world = World::new();
    let id = accepted_run(&world);
    let first = patch_folder(&world, "one");
    let second = patch_folder(&world, "two");
    assert_eq!(world.nk(&["deliver", &id, &format!("--patch={}", first.display())]).code, 0);

    let refused = world.nk(&["deliver", &id, &format!("--patch={}", second.display())]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.contains("already delivered"), "{}", refused.stderr);
    assert!(patch_files(&second).is_empty());

    let dry = world.nk(&["deliver", &id, &format!("--patch={}", second.display()), "--dry-run"]);
    assert_eq!(dry.code, 1, "a dry run says it would be refused with exit 1");
    assert!(dry.stdout.contains("would refuse") && dry.stdout.contains("already delivered"), "{}", dry.stdout);

    let again = world.nk(&["deliver", &id, &format!("--patch={}", second.display()), "--again"]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(patch_files(&second).len(), 1);
}

#[test]
fn a_patch_never_overwrites_a_file() {
    let world = World::new();
    let id = accepted_run(&world);
    let file = world.write("exists.patch", "keep me\n");
    let ran = world.nk(&["deliver", &id, &format!("--patch={}", file.display())]);
    assert_eq!(ran.code, 1);
    assert!(ran.stderr.contains("already exists"), "{}", ran.stderr);
    assert_eq!(fs::read_to_string(&file).unwrap(), "keep me\n");
}

#[test]
fn a_squash_merge_puts_one_commit_on_main_and_the_work_in_the_checked_out_folder() {
    let world = World::new();
    let id = accepted_run(&world);
    let before = git(&world.repo(), &["rev-parse", "main"]);
    let ran = world.nk(&["deliver", &id, "--merge"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains(&format!("merged {} into main as ", branch_of(&id))) && ran.stdout.contains("(squashed;"), "{}", ran.stdout);
    let after = git(&world.repo(), &["rev-parse", "main"]);
    assert_ne!(before, after);
    assert_eq!(git(&world.repo(), &["rev-list", "--count", &format!("{before}..{after}")]), "1", "one squashed commit");
    assert_eq!(git(&world.repo(), &["rev-parse", &format!("{after}^")]), before, "its only parent is the old tip");
    assert!(world.repo().join("built.txt").is_file(), "main is checked out and clean, so the file appears");
    let message = git(&world.repo(), &["log", "-1", "--format=%B", "main"]);
    assert!(message.contains(&format!("Run: {id}")), "built from the log: {message}");
    assert_eq!(git(&world.repo(), &["status", "--porcelain"]), "");
    let record = json(&fs::read_to_string(world.runs().join(&id).join("delivery.json")).unwrap());
    assert_eq!((record["mode"].as_str(), record["target"].as_str()), (Some("squash"), Some("main")));
}

#[test]
fn a_merge_commit_keeps_the_runs_own_commits_in_history() {
    let world = World::new();
    let id = accepted_run(&world);
    let ran = world.nk(&["deliver", &id, "--merge", "--merge-commit"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("(merge commit;"), "{}", ran.stdout);
    let parents = git(&world.repo(), &["log", "-1", "--format=%P", "main"]);
    assert_eq!(parents.split_whitespace().count(), 2, "a merge commit has two parents: {parents}");
}

#[test]
fn a_merge_dry_run_lists_the_commands_and_changes_nothing() {
    let world = World::new();
    let id = accepted_run(&world);
    let before = git(&world.repo(), &["rev-parse", "main"]);
    let ran = world.nk(&["deliver", &id, "--merge", "--dry-run"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("merge-tree"), "{}", ran.stdout);
    assert_eq!(git(&world.repo(), &["rev-parse", "main"]), before);
    assert!(!world.repo().join("built.txt").exists());
    assert!(!world.runs().join(&id).join("delivery.json").exists());
}

#[test]
fn a_dirty_target_is_refused_and_every_file_stays_as_it_was() {
    let world = World::new();
    let id = accepted_run(&world);
    fs::write(world.repo().join("README.md"), "my own edit\n").unwrap();
    let ran = world.nk(&["deliver", &id, "--merge"]);
    assert_eq!(ran.code, 1);
    assert!(ran.stderr.contains("uncommitted"), "{}", ran.stderr);
    assert_eq!(fs::read_to_string(world.repo().join("README.md")).unwrap(), "my own edit\n");
    assert!(!world.repo().join("built.txt").exists());
    let dry = world.nk(&["deliver", &id, "--merge", "--dry-run"]);
    assert_eq!(dry.code, 1);
    assert!(dry.stdout.starts_with("would refuse"), "{}", dry.stdout);
    assert!(!world.runs().join(&id).join("delivery.json").exists());
}

#[test]
fn a_failed_run_is_refused_unless_the_caller_insists() {
    let world = World::new();
    let ran = run_mission(&world, FAILING);
    assert_eq!(ran.code, 1);
    let id = world.run_ids().pop().unwrap();
    let out = patch_folder(&world, "patches");
    let patch = format!("--patch={}", out.display());
    let refused = world.nk(&["deliver", &id, &patch]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.contains("was not accepted"), "{}", refused.stderr);
    let dry = world.nk(&["deliver", &id, &patch, "--dry-run"]);
    assert_eq!(dry.code, 1);
    assert!(dry.stdout.contains("would refuse") && dry.stdout.contains("not accepted"), "{}", dry.stdout);
    assert!(patch_files(&out).is_empty());

    let forced = world.nk(&["deliver", &id, &patch, "--even-if-not-accepted"]);
    assert_eq!(forced.code, 0, "{}", forced.stderr);
    assert!(forced.stderr.contains("warning:") && forced.stderr.contains("not accepted"), "{}", forced.stderr);
    assert_eq!(patch_files(&out).len(), 1);
}

#[test]
fn an_unknown_run_and_a_missing_way_are_usage_errors() {
    let world = World::new();
    let unknown = world.nk(&["deliver", "run_nope", "--merge"]);
    assert_eq!(unknown.code, 2);
    assert!(unknown.stderr.contains("no run matches"), "{}", unknown.stderr);
    let none = world.nk(&["deliver", "run_a"]);
    assert_eq!(none.code, 2);
    assert!(none.stderr.contains("exactly one of --patch, --merge or --pr"), "{}", none.stderr);
}

#[test]
fn json_prints_the_crates_own_structs() {
    let world = World::new();
    let id = accepted_run(&world);
    let dry = world.nk(&["deliver", &id, "--merge", "--dry-run", "--json"]);
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    let plan = json(&dry.stdout);
    assert!(plan["steps"].as_array().is_some_and(|s| !s.is_empty()), "{}", dry.stdout);
    assert!(plan["refusal"].is_null());
    let done = world.nk(&["deliver", &id, "--merge", "--json"]);
    assert_eq!(done.code, 0, "{}", done.stderr);
    let record = json(&done.stdout);
    assert_eq!(record["mode"], "squash");
    assert_eq!(record["branch"], branch_of(&id));
    assert!(record["commit"].as_str().is_some_and(|c| c.len() == 40));
    // A refused dry run is JSON too, with the reason.
    let refused = world.nk(&["deliver", &id, "--merge", "--dry-run", "--json"]);
    assert_eq!(refused.code, 1);
    assert!(json(&refused.stdout)["refusal"].as_str().unwrap().contains("already delivered"));
}

// ------------------------------------------------------------------ pull requests

/// A world whose repo has a local bare repository as `origin`, with `main` pushed, and a fake
/// `gh` that logs to files inside the world.
struct PrWorld {
    world: World,
    gh_log: PathBuf,
    gh_body: PathBuf,
    gh: PathBuf,
}

impl PrWorld {
    fn new() -> PrWorld {
        let world = World::new();
        let remote = world.path().join("remote.git");
        fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare", "-b", "main"]);
        git(&world.repo(), &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&world.repo(), &["push", "-q", "origin", "main"]);
        git(&world.repo(), &["remote", "set-head", "origin", "main"]);
        let gh = world.path().join("fake-gh");
        fs::write(&gh, FAKE_GH).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        PrWorld { gh_log: world.path().join("gh.log"), gh_body: world.path().join("gh.body"), gh, world }
    }

    fn nk(&self, args: &[&str]) -> Ran {
        let envs = [("NK_GH_BIN", self.gh.to_str().unwrap()), ("GH_LOG", self.gh_log.to_str().unwrap()), ("GH_BODY", self.gh_body.to_str().unwrap())];
        self.world.nk_env("claude-all", &envs, args)
    }

    fn remote_branches(&self) -> Vec<String> {
        git(&self.world.path().join("remote.git"), &["for-each-ref", "--format=%(refname:short)", "refs/heads/"]).lines().map(str::to_string).collect()
    }
}

#[test]
fn a_pull_request_pushes_a_readable_branch_and_prints_its_address_alone_on_the_last_line() {
    let pr = PrWorld::new();
    let id = accepted_run(&pr.world);
    let ran = pr.nk(&["deliver", &id, "--pr"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout.trim_end().lines().last(), Some(PR_URL), "{}", ran.stdout);
    assert_eq!(ran.stdout.lines().filter(|l| l.starts_with("http")).count(), 1);
    let branches = pr.remote_branches();
    assert!(branches.contains(&"main".to_string()), "{branches:?}");
    let pushed: Vec<&String> = branches.iter().filter(|b| b.starts_with("nk/")).collect();
    assert_eq!(pushed.len(), 1, "{branches:?}");
    assert!(ran.stdout.contains(pushed[0].as_str()), "{}", ran.stdout);
    let log = fs::read_to_string(&pr.gh_log).unwrap();
    assert!(log.contains("pr create") && log.contains("--base=main"), "{log}");
    let body = fs::read_to_string(&pr.gh_body).unwrap();
    assert!(body.contains(&format!("Run: {id}")), "the body is built from the log: {body}");
    let record = json(&fs::read_to_string(pr.world.runs().join(&id).join("delivery.json")).unwrap());
    assert_eq!(record["pull_request"], PR_URL);
}

#[test]
fn a_pull_request_dry_run_pushes_and_opens_nothing() {
    let pr = PrWorld::new();
    let id = accepted_run(&pr.world);
    let ran = pr.nk(&["deliver", &id, "--pr", "--dry-run"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("git push") && ran.stdout.contains("gh pr create"), "{}", ran.stdout);
    assert_eq!(pr.remote_branches(), ["main"], "nothing was pushed");
    assert!(!pr.gh_log.exists() || !fs::read_to_string(&pr.gh_log).unwrap().contains("pr create"));
}

#[test]
fn a_pull_request_without_gh_pushes_nothing_and_says_so() {
    let pr = PrWorld::new();
    let id = accepted_run(&pr.world);
    let missing = pr.world.path().join("no-gh-here");
    let envs = [("NK_GH_BIN", missing.to_str().unwrap())];
    let ran = pr.world.nk_env("claude-all", &envs, &["deliver", &id, "--pr"]);
    assert_eq!(ran.code, 1);
    assert!(ran.stderr.contains("gh"), "{}", ran.stderr);
    assert_eq!(pr.remote_branches(), ["main"], "nothing was pushed");
    assert!(!pr.world.runs().join(&id).join("delivery.json").exists());
}

#[test]
fn a_pull_request_into_another_base_and_remote_name_is_passed_on() {
    let pr = PrWorld::new();
    let id = accepted_run(&pr.world);
    // A remote that does not exist is refused before anything is pushed.
    let wrong = pr.nk(&["deliver", &id, "--pr", "--remote", "upstream"]);
    assert_eq!(wrong.code, 1);
    assert_eq!(pr.remote_branches(), ["main"]);
    let right = pr.nk(&["deliver", &id, "--pr", "--into", "main", "--remote", "origin"]);
    assert_eq!(right.code, 0, "{}", right.stderr);
}
