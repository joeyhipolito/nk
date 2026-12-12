//! End-to-end tests for round 6: `nk adopt`, the doctor's Codex settings row, and what
//! `nk status` and `nk timeline` say about how each check stood before the work and about a
//! review's warnings. The real `nk` binary runs in a throwaway world with fake `claude`,
//! `codex` and `nika` programs; no real agent is ever started.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Ran, World, ran};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// A fake planner for `nk adopt`: records its arguments (`$NK_TEST_ARGS`) and the prompt
/// (`$NK_TEST_PROMPT`) when asked, and answers with additions: a check for `build` and the
/// review kind for `look`.
const CLAUDE_ADOPT: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
if [ -n "$NK_TEST_ARGS" ]; then for a in "$@"; do printf '%s\n' "$a"; done > "$NK_TEST_ARGS"; fi
cat > "${NK_TEST_PROMPT:-/dev/null}"
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Here you go.\n```\nPHASE: build | CHECK: test -f built.txt\nPHASE: look | KIND: review\n```","total_cost_usd":0.04,"usage":{"input_tokens":2,"output_tokens":3}}'
"##;

/// A fake `claude` that chats and never answers with a mission.
const CLAUDE_CHAT: &str = r##"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
cat > /dev/null
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"I would be glad to help.","total_cost_usd":0.01}'
"##;

/// A fake `claude` for runs: `--version` works; a review prompt gets a verdict with two
/// warnings (the first has two lines); anything else creates `built.txt`.
const CLAUDE_RUN: &str = r##"#!/bin/sh
if [ "$1" = "--version" ]; then echo "2.1.322 (Claude Code)"; exit 0; fi
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.322"}'
prompt=$(cat)
case "$prompt" in
  *'"blockers": ['*)
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Fine.\n{\"blockers\": [], \"warnings\": [\"rename x\\nbecause it is vague\", \"no test for the empty case\"]}","total_cost_usd":0.02,"usage":{"input_tokens":3,"output_tokens":4}}'
    ;;
  *)
    echo "built by the fake" > built.txt
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":6}}'
    ;;
esac
"##;

/// A fake `codex` for the doctor: `--version` works; with `exec --strict-config` it records its
/// arguments and standard input in `$NK_TEST_CODEX_DIR`, then behaves as `$NK_TEST_CODEX`
/// says: `bad` is a settings error, anything else stops at the missing prompt.
const CODEX: &str = r##"#!/bin/sh
if [ "$1" = "--version" ]; then echo "codex-cli 0.167.0"; exit 0; fi
printf '%s\n' "$@" > "$NK_TEST_CODEX_DIR/args"
cat > "$NK_TEST_CODEX_DIR/stdin"
if [ "$NK_TEST_CODEX" = "bad" ]; then
  echo "Error loading config.toml: unknown configuration field \`shell_zdotdir\`" >&2
  echo "in /home/example/.codex/config.toml:12" >&2
  exit 1
fi
echo "Reading prompt from stdin..." >&2
echo "No prompt provided via stdin." >&2
exit 1
"##;

const NIKA: &str = "#!/bin/sh\ncase \"$1\" in --version) echo 'crew 0.1.0' ;; members) echo '[]' ;; *) echo '{}' ;; esac\n";
const GH: &str = "#!/bin/sh\necho 'gh version 2.51.0 (fake)'\n";

fn fake(world: &World, name: &str, body: &str) -> PathBuf {
    let path = world.path().join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn nk_with(world: &World, claude: &Path, env: &[(&str, &str)], args: &[&str]) -> Ran {
    let mut all = vec![("NK_CLAUDE_BIN", claude.to_str().unwrap())];
    all.extend_from_slice(env);
    ran(world.command("claude-all", &all).args(args))
}

/// The old-orchestrator style: no checks anywhere, success stated in the objective.
const OLD: &str = "---\ntitle: Old style\n---\n\
PHASE: build | OBJECTIVE: Create built.txt in the repo root. Success = built.txt exists | PERSONA: dev\n\
PHASE: look | OBJECTIVE: Judge the change in built.txt | PERSONA: judge | DEPENDS: build\n";

// ---------------------------------------------------------------------------- nk adopt

#[test]
fn adopt_prints_the_adopted_mission_and_its_closing_line_and_never_runs_it() {
    let world = World::new();
    let claude = fake(&world, "claude-adopt", CLAUDE_ADOPT);
    let old = world.write("missions/old.md", OLD);
    let prompt = world.path().join("prompt.txt");
    let args = world.path().join("args.txt");
    let ran = nk_with(
        &world,
        &claude,
        &[("NK_TEST_PROMPT", prompt.to_str().unwrap()), ("NK_TEST_ARGS", args.to_str().unwrap())],
        &["adopt", old.to_str().unwrap(), "--repo", world.repo().to_str().unwrap()],
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("PHASE: build | OBJECTIVE: Create built.txt in the repo root. Success = built.txt exists"), "the objective is kept word for word:\n{}", ran.stdout);
    assert!(ran.stdout.contains("CHECK: test -f built.txt") && ran.stdout.contains("KIND: review"), "{}", ran.stdout);
    let last = ran.stderr.lines().last().unwrap();
    assert!(last.starts_with("adopted in 1 try, $0.0400: added 1 check to 1 phase, 1 became a review, "), "{}", ran.stderr);
    assert!(last.ends_with(" concerns") || last.ends_with(" concern"), "{last}");

    // What was printed is a mission `nk check` accepts; the original is unchanged; nothing ran.
    let adopted = world.write("missions/adopted.md", &ran.stdout);
    let checked = world.nk(&["check", adopted.to_str().unwrap()]);
    assert_eq!(checked.code, 0, "{}", checked.stderr);
    assert_eq!(fs::read_to_string(&old).unwrap(), OLD, "the original is not touched");
    assert!(fs::read_dir(world.runs()).unwrap().next().is_none(), "adopting must not create a run");
    assert_eq!(fs::read_dir(world.path().join("worktrees")).unwrap().count(), 0);

    // The planner is read-only: no writing tool, and the permission mode that denies the rest.
    let seen = fs::read_to_string(&args).unwrap();
    assert!(seen.lines().any(|l| l == "dontAsk"), "{seen}");
    let tools = seen.lines().skip_while(|l| *l != "--tools").nth(1).unwrap_or("");
    assert!(!tools.contains("Edit") && !tools.contains("Write"), "read-only tools: {tools}");
    assert!(fs::read_to_string(&prompt).unwrap().contains("Judge the change in built.txt"), "the worker is shown the whole original");
}

#[test]
fn adopt_with_out_saves_the_file_prints_no_mission_and_names_where_it_went() {
    let world = World::new();
    let claude = fake(&world, "claude-adopt", CLAUDE_ADOPT);
    let old = world.write("missions/old.md", OLD);
    let out = world.path().join("missions/new.md");
    let ran = nk_with(&world, &claude, &[], &["adopt", old.to_str().unwrap(), "--out", out.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.is_empty(), "the mission goes to --out, not to the screen: {}", ran.stdout);
    let saved = fs::read_to_string(&out).unwrap();
    assert!(saved.contains("CHECK: test -f built.txt") && saved.contains("Success = built.txt exists"), "{saved}");
    let lines: Vec<&str> = ran.stderr.lines().collect();
    assert_eq!(lines[lines.len() - 2], format!("saved to {}", out.display()), "{lines:?}");
    assert!(lines[lines.len() - 1].starts_with("adopted in 1 try"), "the closing line is last: {lines:?}");
    assert_eq!(world.nk(&["check", out.to_str().unwrap()]).code, 0);
}

#[test]
fn adopt_never_overwrites_a_file_unless_forced_and_never_the_original_without_force() {
    let world = World::new();
    let claude = fake(&world, "claude-adopt", CLAUDE_ADOPT);
    let old = world.write("missions/old.md", OLD);
    let other = world.write("missions/other.md", "keep me\n");

    let to_other = nk_with(&world, &claude, &[], &["adopt", old.to_str().unwrap(), "--out", other.to_str().unwrap()]);
    assert_eq!(to_other.code, 2, "{}", to_other.stderr);
    assert!(to_other.stderr.contains("already exists") && to_other.stderr.contains("--force"), "{}", to_other.stderr);
    assert_eq!(fs::read_to_string(&other).unwrap(), "keep me\n");

    let onto_original = nk_with(&world, &claude, &[], &["adopt", old.to_str().unwrap(), "--out", old.to_str().unwrap()]);
    assert_eq!(onto_original.code, 2, "{}", onto_original.stderr);
    assert!(onto_original.stderr.contains("is the mission being adopted"), "{}", onto_original.stderr);
    assert_eq!(fs::read_to_string(&old).unwrap(), OLD);
    assert!(onto_original.stdout.is_empty());

    let forced = nk_with(&world, &claude, &[], &["adopt", old.to_str().unwrap(), "--out", other.to_str().unwrap(), "--force"]);
    assert_eq!(forced.code, 0, "{}", forced.stderr);
    assert!(fs::read_to_string(&other).unwrap().contains("CHECK: test -f built.txt"));

    let in_place = nk_with(&world, &claude, &[], &["adopt", old.to_str().unwrap(), "--out", old.to_str().unwrap(), "--force"]);
    assert_eq!(in_place.code, 0, "--force allows replacing the original: {}", in_place.stderr);
    assert!(fs::read_to_string(&old).unwrap().contains("CHECK: test -f built.txt"));
}

#[test]
fn adopt_exits_2_for_a_bad_request_and_1_when_no_valid_adoption_comes_back() {
    let world = World::new();
    let claude = fake(&world, "claude-adopt", CLAUDE_ADOPT);
    let chat = fake(&world, "claude-chat", CLAUDE_CHAT);
    let old = world.write("missions/old.md", OLD);

    assert_eq!(nk_with(&world, &claude, &[], &["adopt"]).code, 2, "no file named");
    let missing = nk_with(&world, &claude, &[], &["adopt", "/no/such/mission.md"]);
    assert_eq!(missing.code, 2);
    assert!(missing.stderr.contains("cannot read"), "{}", missing.stderr);
    let no_repo = nk_with(&world, &claude, &[], &["adopt", old.to_str().unwrap(), "--repo", "/no/such/repo"]);
    assert_eq!(no_repo.code, 2);
    assert!(no_repo.stderr.contains("is not a folder"), "{}", no_repo.stderr);
    let broken = world.write("missions/broken.md", "PHASE: a | OBJECTIVE: Do something useful | DEPENDS: ghost\n");
    let invalid = nk_with(&world, &claude, &[], &["adopt", broken.to_str().unwrap()]);
    assert_eq!(invalid.code, 2, "{}", invalid.stderr);
    assert!(invalid.stderr.contains("is not a valid mission") && invalid.stderr.contains("ghost"), "{}", invalid.stderr);
    assert!(invalid.stdout.is_empty());

    let chatty = nk_with(&world, &chat, &[], &["adopt", old.to_str().unwrap(), "--repo", world.repo().to_str().unwrap()]);
    assert_eq!(chatty.code, 1, "{}", chatty.stderr);
    assert!(chatty.stderr.contains("could not adopt the mission"), "{}", chatty.stderr);
    assert!(chatty.stderr.contains("adopt: "), "each rejected try is reported: {}", chatty.stderr);
    assert!(chatty.stdout.is_empty(), "{}", chatty.stdout);
}

// --------------------------------------------------------------------- nk doctor: codex

struct Doctor {
    world: World,
    env: Vec<(String, String)>,
    claude: PathBuf,
    codex_dir: PathBuf,
}

fn doctor_world(codex_mode: &str) -> Doctor {
    let world = World::new();
    let claude = fake(&world, "fake-claude", CLAUDE_RUN);
    let codex = fake(&world, "fake-codex", CODEX);
    let nika = fake(&world, "fake-crew", NIKA);
    let gh = fake(&world, "fake-gh", GH);
    let codex_dir = world.path().join("codex-record");
    fs::create_dir_all(&codex_dir).unwrap();
    let env = vec![
        ("NK_CODEX_BIN".to_string(), codex.to_str().unwrap().to_string()),
        ("NK_CREW_BIN".to_string(), nika.to_str().unwrap().to_string()),
        ("NK_GH_BIN".to_string(), gh.to_str().unwrap().to_string()),
        ("NK_TEST_CODEX_DIR".to_string(), codex_dir.to_str().unwrap().to_string()),
        ("NK_TEST_CODEX".to_string(), codex_mode.to_string()),
    ];
    Doctor { world, env, claude, codex_dir }
}

impl Doctor {
    /// `nk doctor` with `extra` arguments after `--repo`; plain text unless `extra` has `--json`.
    fn nk(&self, extra: &[&str]) -> Ran {
        let env: Vec<(&str, &str)> = self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let repo = self.world.repo();
        let mut args = vec!["doctor", "--repo", repo.to_str().unwrap()];
        args.extend_from_slice(extra);
        nk_with(&self.world, &self.claude, &env, &args)
    }
}

fn row<'a>(rows: &'a Value, name: &str) -> Option<&'a Value> {
    rows.as_array().unwrap().iter().find(|r| r["name"] == name)
}

#[test]
fn doctor_says_codex_accepts_its_settings_and_gives_it_no_prompt() {
    let d = doctor_world("ok");
    let ran = d.nk(&["--json"]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let rows: Value = serde_json::from_str(&ran.stdout).unwrap();
    let codex = row(&rows, "codex settings").unwrap_or_else(|| panic!("no codex settings row in {rows}"));
    assert_eq!(codex["status"], "ok", "{codex}");
    // The command had exactly two arguments and an empty standard input: no prompt can reach a model.
    assert_eq!(fs::read_to_string(d.codex_dir.join("args")).unwrap(), "exec\n--strict-config\n");
    assert_eq!(fs::read(d.codex_dir.join("stdin")).unwrap().len(), 0);
}

#[test]
fn doctor_reports_a_codex_settings_error_as_a_problem_with_its_first_line_and_exits_1() {
    let d = doctor_world("bad");
    let ran = d.nk(&["--json"]);
    assert_eq!(ran.code, 1, "{}\n{}", ran.stdout, ran.stderr);
    let rows: Value = serde_json::from_str(&ran.stdout).unwrap();
    let codex = row(&rows, "codex settings").unwrap();
    assert_eq!(codex["status"], "problem", "{codex}");
    let detail = codex["detail"].as_str().unwrap();
    assert!(detail.contains("unknown configuration field `shell_zdotdir`") && !detail.contains(":12"), "{detail}");
    assert!(codex["advice"].as_str().unwrap().contains("--sandbox off for Codex missions"), "{codex}");
    let text = d.nk(&[]).stdout;
    assert!(text.contains("PROBLEM  codex settings"), "{text}");
}

#[test]
fn doctor_does_not_ask_codex_when_the_sandbox_is_off_or_codex_is_missing() {
    let d = doctor_world("bad");
    let off = d.nk(&["--json", "--sandbox", "off"]);
    let rows: Value = serde_json::from_str(&off.stdout).unwrap();
    assert!(row(&rows, "codex settings").is_none(), "{rows}");
    assert!(!d.codex_dir.join("args").exists(), "codex was not started");

    let mut gone = doctor_world("bad");
    gone.env.retain(|(k, _)| k != "NK_CODEX_BIN");
    gone.env.push(("NK_CODEX_BIN".to_string(), gone.world.path().join("no-codex").to_str().unwrap().to_string()));
    let ran = gone.nk(&["--json"]);
    let rows: Value = serde_json::from_str(&ran.stdout).unwrap();
    assert!(row(&rows, "codex settings").is_none(), "{rows}");
    assert_eq!(row(&rows, "codex").unwrap()["status"], "warn");
}

// ------------------------------------------------- status and timeline on real runs

const WORKING: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n";
const ALREADY_PASSING: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f README.md\n";
const WITH_REVIEW: &str = "PHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n\
PHASE: look | OBJECTIVE: Review the change | PERSONA: staff-code-reviewer | DEPENDS: build\n";

fn run_mission(world: &World, claude: &Path, text: &str) -> String {
    let mission = world.write("missions/m.md", text);
    let ran = nk_with(world, claude, &[], &["run", mission.to_str().unwrap(), "--repo", world.repo().to_str().unwrap(), "--quiet"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    world.run_ids().last().unwrap().clone()
}

#[test]
fn status_and_timeline_say_a_check_failed_before_the_work() {
    let world = World::new();
    let claude = fake(&world, "fake-claude", CLAUDE_RUN);
    let id = run_mission(&world, &claude, WORKING);

    let status = world.nk(&["status", &id]);
    assert!(status.stdout.lines().any(|l| l.starts_with("      check-1: passed (") && l.ends_with(") (failed before the work)")), "{}", status.stdout);
    assert!(!status.stdout.contains("proved nothing"), "{}", status.stdout);

    let timeline = world.nk(&["timeline", &id]);
    assert!(timeline.stdout.lines().any(|l| l.contains("check check-1: passed, ") && l.ends_with("(failed before the work)")), "{}", timeline.stdout);
    let tree: Value = serde_json::from_str(&world.nk(&["timeline", &id, "--json"]).stdout).unwrap();
    let check = &tree["children"][0]["children"][0]["children"][1];
    assert_eq!((check["kind"].as_str(), check["baseline"].as_str()), (Some("check"), Some("failed")), "{check}");
    assert_eq!(tree["children"][0]["checks_proved_nothing"], false);
}

#[test]
fn a_phase_accepted_with_every_check_already_passing_is_said_to_have_proved_nothing() {
    let world = World::new();
    let claude = fake(&world, "fake-claude", CLAUDE_RUN);
    let id = run_mission(&world, &claude, ALREADY_PASSING);

    let status = world.nk(&["status", &id]);
    let lines: Vec<&str> = status.stdout.lines().collect();
    let at = lines.iter().position(|l| l.starts_with("      check-1: passed (") && l.ends_with(") (already passed before the work)")).unwrap_or_else(|| panic!("{}", status.stdout));
    assert_eq!(lines[at + 1], "      its checks proved nothing: every one already passed before the work", "right under the checks:\n{}", status.stdout);
    assert_eq!(status.stdout.matches("proved nothing").count(), 1);

    let timeline = world.nk(&["timeline", &id]);
    assert!(timeline.stdout.contains("(already passed before the work)"), "{}", timeline.stdout);
    assert_eq!(timeline.stdout.lines().last().unwrap(), "   └─ its checks proved nothing: every one already passed before the work", "{}", timeline.stdout);
    let tree: Value = serde_json::from_str(&world.nk(&["timeline", &id, "--json"]).stdout).unwrap();
    assert_eq!(tree["children"][0]["checks_proved_nothing"], true);
}

#[test]
fn status_counts_a_reviews_warnings_on_the_phase_line_and_lists_each_cut_to_one_line() {
    let world = World::new();
    let claude = fake(&world, "fake-claude", CLAUDE_RUN);
    let id = run_mission(&world, &claude, WITH_REVIEW);

    let status = world.nk(&["status", &id]);
    assert!(status.stdout.lines().any(|l| l.starts_with("  look   passed   review  1 attempt, 2 warnings")), "{}", status.stdout);
    assert!(status.stdout.contains("      review: passed, 2 warnings\n        warning: rename x\n        warning: no test for the empty case"), "{}", status.stdout);
    assert!(!status.stdout.contains("because it is vague"), "only the first line of a warning:\n{}", status.stdout);

    let timeline = world.nk(&["timeline", &id]);
    assert!(timeline.stdout.contains("review: passed, 2 warnings, verdict read "), "{}", timeline.stdout);
    assert!(timeline.stdout.contains("├─ warning: rename x\n") && timeline.stdout.contains("└─ warning: no test for the empty case"), "{}", timeline.stdout);
    assert!(!timeline.stdout.contains("because it is vague"), "{}", timeline.stdout);
}
