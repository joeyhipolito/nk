//! End-to-end tests for `nk prune` (real git, a real worktree) and for finding skills in
//! more than one folder (`--skills-dir`, `NK_SKILLS_DIRS`, the two default folders).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{World, git};
use std::fs;
use std::path::Path;

// ----------------------------------------------------------------------------- prune

/// A repo with three run branches: one merged into main, one with a commit found nowhere
/// else, and one checked out in a worktree.
fn repo_with_run_branches(world: &World) {
    let repo = world.repo();
    git(&repo, &["branch", "nk/run_merged"]);
    git(&repo, &["checkout", "-q", "-b", "nk/run_unmerged"]);
    fs::write(repo.join("work.txt"), "unmerged work\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "work that is on no other branch"]);
    git(&repo, &["checkout", "-q", "main"]);
    let wt = world.path().join("wt");
    git(&repo, &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "nk/run_worktree"]);
}

fn run_branches(world: &World) -> Vec<String> {
    git(&world.repo(), &["for-each-ref", "--format=%(refname:short)", "refs/heads/nk/"]).lines().map(str::to_string).collect()
}

#[test]
fn a_dry_run_says_what_would_happen_and_changes_nothing() {
    let world = World::new();
    repo_with_run_branches(&world);
    let ran = world.nk(&["prune", "--repo", world.repo().to_str().unwrap(), "--dry-run"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("would delete nk/run_merged (tip "), "{}", ran.stdout);
    assert!(ran.stdout.contains("would keep   nk/run_worktree") && ran.stdout.contains("checked out in a worktree"), "{}", ran.stdout);
    assert!(ran.stdout.contains("would keep   nk/run_unmerged") && ran.stdout.contains("a dry run does not check"), "{}", ran.stdout);
    assert!(ran.stdout.contains("dry run: nothing was changed (3 run branches)"), "{}", ran.stdout);
    assert_eq!(run_branches(&world), ["nk/run_merged", "nk/run_unmerged", "nk/run_worktree"]);
}

#[test]
fn prune_deletes_only_what_is_safe_and_says_why_it_kept_the_rest() {
    let world = World::new();
    repo_with_run_branches(&world);
    let ran = world.nk(&["prune", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.starts_with("repo: "), "{}", ran.stdout);
    assert!(ran.stdout.contains("deleted nk/run_merged (tip ") && ran.stdout.contains("merged into the default branch"), "{}", ran.stdout);
    assert!(ran.stdout.contains("kept    nk/run_unmerged") && ran.stdout.contains("--force deletes it and them"), "{}", ran.stdout);
    assert!(ran.stdout.contains("kept    nk/run_worktree") && ran.stdout.contains("remove the worktree first"), "{}", ran.stdout);
    assert!(ran.stdout.trim_end().ends_with("1 deleted, 2 kept"), "{}", ran.stdout);
    assert_eq!(run_branches(&world), ["nk/run_unmerged", "nk/run_worktree"]);
    // The branch with unmerged work still has its commit.
    assert_eq!(git(&world.repo(), &["show", "nk/run_unmerged:work.txt"]), "unmerged work");
}

#[test]
fn force_also_deletes_the_unmerged_branch_but_never_one_that_is_checked_out() {
    let world = World::new();
    repo_with_run_branches(&world);
    let ran = world.nk(&["prune", "--repo", world.repo().to_str().unwrap(), "--force"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("deleted nk/run_unmerged") && ran.stdout.contains("forced, its commits may be lost"), "{}", ran.stdout);
    assert!(ran.stdout.contains("kept    nk/run_worktree"), "{}", ran.stdout);
    assert_eq!(run_branches(&world), ["nk/run_worktree"]);
    // Once the worktree is gone, a second prune can take its branch too.
    git(&world.repo(), &["worktree", "remove", "--force", world.path().join("wt").to_str().unwrap()]);
    let again = world.nk(&["prune", "--repo", world.repo().to_str().unwrap()]);
    assert!(again.stdout.contains("deleted nk/run_worktree"), "{}", again.stdout);
    assert!(run_branches(&world).is_empty());
}

#[test]
fn prune_uses_the_current_folder_without_repo_and_says_so_when_there_is_nothing_to_do() {
    let world = World::new();
    let nothing = world.command("claude-all", &[]).current_dir(world.repo()).arg("prune").output().unwrap();
    assert_eq!(nothing.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&nothing.stdout).contains("no run branches to prune"), "{}", String::from_utf8_lossy(&nothing.stdout));
    git(&world.repo(), &["branch", "nk/run_merged"]);
    let cmd_out = world.command("claude-all", &[]).current_dir(world.repo()).arg("prune").output().unwrap();
    assert!(String::from_utf8_lossy(&cmd_out.stdout).contains("deleted nk/run_merged"), "{}", String::from_utf8_lossy(&cmd_out.stdout));
}

#[test]
fn prune_leaves_branches_that_are_not_run_branches_alone_and_refuses_a_folder_that_is_not_a_repo() {
    let world = World::new();
    git(&world.repo(), &["branch", "feature/keep-me"]);
    git(&world.repo(), &["branch", "nk/run_a"]);
    let ran = world.nk(&["prune", "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(git(&world.repo(), &["for-each-ref", "--format=%(refname:short)", "refs/heads/feature/"]), "feature/keep-me");

    let not_repo = world.nk(&["prune", "--repo", world.path().join("missions").to_str().unwrap()]);
    assert_eq!(not_repo.code, 2, "{}", not_repo.stdout);
    assert!(not_repo.stderr.contains("not a git repository"), "{}", not_repo.stderr);
}

#[test]
fn prune_takes_flags_only() {
    let world = World::new();
    let bad = world.nk(&["prune", "extra"]);
    assert_eq!(bad.code, 2);
    assert!(bad.stderr.contains("takes no arguments, only flags"), "{}", bad.stderr);
}

// ------------------------------------------------------------------------------ skills

const WITH_SKILL: &str = "PHASE: build | OBJECTIVE: Create built.txt | SKILLS: golang-testing | CHECK: test -f built.txt\n";

fn make_skill(root: &Path, name: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\ndescription: test skill\n---\nbody\n")).unwrap();
}

/// Runs the mission that names `golang-testing` with the recording fake, and returns the
/// result and what the worker saw in its skills folder (empty when it got none).
fn run_with_skill(world: &World, extra_env: &[(&str, &str)], extra_args: &[&str]) -> (common::Ran, String) {
    let mission = world.write("missions/skill.md", WITH_SKILL);
    let listing = world.path().join("listing.txt");
    let _ = fs::remove_file(&listing);
    let mut env: Vec<(&str, &str)> = vec![("NK_TEST_LISTING", listing.to_str().unwrap())];
    env.extend_from_slice(extra_env);
    let repo = world.repo();
    let mut args = vec!["run", mission.to_str().unwrap(), "--repo", repo.to_str().unwrap()];
    args.extend_from_slice(extra_args);
    let ran = world.nk_env("claude-listing", &env, &args);
    let seen = fs::read_to_string(&listing).unwrap_or_default().trim().to_string();
    (ran, seen)
}

#[test]
fn a_skill_in_the_second_default_folder_is_found() {
    // The case a real eval hit: golang-testing lives in the nanika/.claude/skills folder under home, the second
    // of the two default folders, and ~/.claude/skills does not have it.
    let world = World::new();
    fs::create_dir_all(world.path().join(".claude/skills")).unwrap();
    make_skill(&world.path().join("nanika/.claude/skills"), "golang-testing");
    let (ran, seen) = run_with_skill(&world, &[], &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(seen, "golang-testing");
    assert!(!ran.stderr.contains("was not found"), "{}", ran.stderr);
}

#[test]
fn the_first_default_folder_wins_when_both_have_the_skill() {
    let world = World::new();
    make_skill(&world.path().join(".claude/skills"), "golang-testing");
    make_skill(&world.path().join("nanika/.claude/skills"), "golang-testing");
    let (ran, seen) = run_with_skill(&world, &[], &[]);
    assert_eq!((ran.code, seen.as_str()), (0, "golang-testing"), "{}", ran.stderr);
}

#[test]
fn skills_dir_can_be_repeated_and_replaces_the_defaults() {
    let world = World::new();
    let empty = world.path().join("empty-skills");
    let real = world.path().join("my-skills");
    fs::create_dir_all(&empty).unwrap();
    make_skill(&real, "golang-testing");
    let (ran, seen) = run_with_skill(&world, &[], &["--skills-dir", empty.to_str().unwrap(), "--skills-dir", real.to_str().unwrap()]);
    assert_eq!((ran.code, seen.as_str()), (0, "golang-testing"), "{}", ran.stderr);

    // The defaults are not searched once a flag is given.
    make_skill(&world.path().join(".claude/skills"), "golang-testing");
    let (ran, seen) = run_with_skill(&world, &[], &["--skills-dir", empty.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "a missing skill only warns: {}", ran.stderr);
    assert_eq!(seen, "", "the worker got no skills folder");
    assert!(ran.stderr.contains("warning: skill \"golang-testing\" was not found in"), "{}", ran.stderr);
    assert!(ran.stderr.contains(empty.to_str().unwrap()), "the warning names the folders searched: {}", ran.stderr);
}

#[test]
fn nk_skills_dirs_is_a_colon_separated_list_and_a_missing_folder_in_it_is_skipped() {
    let world = World::new();
    let real = world.path().join("more-skills");
    make_skill(&real, "golang-testing");
    let list = format!("/no/such/skills::{}", real.display());
    let (ran, seen) = run_with_skill(&world, &[("NK_SKILLS_DIRS", &list)], &[]);
    assert_eq!((ran.code, seen.as_str()), (0, "golang-testing"), "{}", ran.stderr);
}

#[test]
fn flags_beat_the_variable() {
    let world = World::new();
    let from_env = world.path().join("env-skills");
    let from_flag = world.path().join("flag-skills");
    make_skill(&from_env, "golang-testing");
    fs::create_dir_all(&from_flag).unwrap();
    let (ran, seen) = run_with_skill(&world, &[("NK_SKILLS_DIRS", from_env.to_str().unwrap())], &["--skills-dir", from_flag.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(seen, "", "the variable was not used because a flag was given");
    assert!(ran.stderr.contains("was not found"), "{}", ran.stderr);
}

#[test]
fn help_lists_prune_serve_and_the_skills_folders() {
    let world = World::new();
    let help = world.nk(&["--help"]);
    for expected in ["nk prune [--repo PATH] [--dry-run] [--force]", "nk serve check [--config FILE]", "--skills-dir", "NK_SKILLS_DIRS", "serve.json"] {
        assert!(help.stdout.contains(expected), "missing `{expected}`:\n{}", help.stdout);
    }
}

#[test]
fn a_branch_whose_run_folder_holds_a_follow_up_mission_is_kept_even_merged_and_force_lets_it_go() {
    let world = World::new();
    git(&world.repo(), &["branch", "nk/run_merged"]);
    git(&world.repo(), &["branch", "nk/run_plain"]);
    fs::create_dir_all(world.runs().join("run_merged")).unwrap();
    fs::write(world.runs().join("run_merged").join("followup.md"), "PHASE: fix | OBJECTIVE: x\n").unwrap();
    let repo = world.repo();
    let repo = repo.to_str().unwrap();

    let dry = world.nk(&["prune", "--repo", repo, "--dry-run"]);
    assert!(dry.stdout.contains("would keep   nk/run_merged") && dry.stdout.contains("the follow-up mission followup.md"), "{}", dry.stdout);
    assert!(dry.stdout.contains("would delete nk/run_plain"), "{}", dry.stdout);

    let ran = world.nk(&["prune", "--repo", repo]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("kept    nk/run_merged") && ran.stdout.contains("starts from it"), "{}", ran.stdout);
    assert!(ran.stdout.contains("deleted nk/run_plain"), "{}", ran.stdout);
    assert!(ran.stdout.trim_end().ends_with("1 deleted, 1 kept"), "{}", ran.stdout);
    assert_eq!(run_branches(&world), ["nk/run_merged"]);

    // Taking the file away, or --force, lets the branch go; --force says what it costs.
    let forced = world.nk(&["prune", "--repo", repo, "--force"]);
    assert!(forced.stdout.contains("deleted nk/run_merged") && forced.stdout.contains("cannot start now"), "{}", forced.stdout);
    assert!(run_branches(&world).is_empty());
}
