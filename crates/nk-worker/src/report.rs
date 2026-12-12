//! What a confined writer may touch, worked out by the one function a real attempt uses.
//!
//! [`plan_for`] is called by `ProcessWorker` at the start of every attempt and by
//! [`confinement_report`], so what `nk doctor` shows a person is, by construction, what a worker
//! started with the same config in the same folder would be given. Nothing here starts a
//! worker or changes any file; it reads the environment, asks `go env` (5 second limit) and
//! `git rev-parse`.

use crate::confine::{self, Plan};
use crate::{ClaudeWriteSandbox, CodexWriteSandbox, WorkerConfig, caches};
use nk_core::Runtime;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The plan for one attempt, and what was refused while making it.
#[derive(Debug, Default)]
pub(crate) struct Planned {
    /// What the attempt is given; empty when it is not confined.
    pub(crate) plan: Plan,
    /// Cache candidates refused as too wide, each with its reason.
    pub(crate) skipped: Vec<String>,
    /// Whether the attempt is confined (a writer whose runtime's sandbox is not `Off`).
    pub(crate) confined: bool,
    /// Whether the first event of the stream must prove a new enough Claude Code.
    pub(crate) check_version: bool,
}

/// Works out what a writing (`may_write`) or read-only attempt of `runtime` in `workdir` is
/// given. A read-only attempt, and a writer whose sandbox is `Off`, get nothing.
pub(crate) fn plan_for(config: &WorkerConfig, runtime: Runtime, may_write: bool, workdir: &Path) -> Planned {
    let claude = runtime == Runtime::Claude && may_write && config.claude_write_sandbox == ClaudeWriteSandbox::Confined;
    let profile = runtime == Runtime::Codex && may_write && config.codex_write_sandbox == CodexWriteSandbox::Profile;
    let workspace_write = runtime == Runtime::Codex && may_write && config.codex_write_sandbox == CodexWriteSandbox::WorkspaceWrite;
    if !claude && !profile && !workspace_write {
        return Planned::default();
    }
    let found = caches::for_attempt(config, workdir);
    // Only what the worker's own `nk room run` writes (`<room>/slots`, `<room>/tickets`), and only for a room that is granted at all.
    let room: Vec<PathBuf> = config.room_grant().map(|grant| grant.write).unwrap_or_default();
    let mut plan =
        Plan { tool_caches: found.dirs, cache_env: found.env, cache_make: found.make, cache_root: found.root, cargo_config: found.cargo_config, cache_keep: found.keep, room, ..Plan::default() };
    if claude {
        plan.temp = confine::temp_folders();
        plan.unreadable = config.unreadable_paths.clone();
        plan.git_deny_write = confine::git_deny_write(workdir);
    }
    if profile {
        plan.temp = confine::temp_folders();
        plan.unreadable = config.unreadable_paths.clone();
        let workspace = workdir.to_path_buf();
        plan.codex_writable =
            confine::resolve_all(std::iter::once(&workspace).chain(&plan.temp).chain(&config.writable_dirs).chain(&plan.tool_caches).chain(&plan.room));
    }
    Planned { plan, skipped: found.skipped, confined: true, check_version: claude }
}

/// What a confined writing worker may touch, for showing to a person. Plain data: it
/// serialises to JSON and back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfinementReport {
    /// Which program the report is for.
    pub runtime: Runtime,
    /// The folder the worker would run in.
    pub workspace: PathBuf,
    /// `"confined"` for Claude Code's sandbox, `"permission-profile"` for a Codex permission
    /// profile, `"workspace-write"` for Codex's own workspace-write sandbox (the fallback), or
    /// `"off"` (the worker can touch anything the person can; every list below is then empty).
    pub sandbox: String,
    /// The system temp folders a Claude writer may write with its shell and its file tools,
    /// and a Codex profile may write. Empty for Codex in `workspace-write`, whose own sandbox
    /// allows `/tmp` and `$TMPDIR` by itself.
    pub temp_folders: Vec<PathBuf>,
    /// The extra folders from `WorkerConfig::writable_dirs`, writable by both the shell and
    /// the file tools (Codex: part of its profile or its writable roots).
    pub writable_folders: Vec<PathBuf>,
    /// The build tools' caches the worker's shell may write (Codex: added to its profile or its
    /// writable roots). Claude's file tools cannot write them.
    pub tool_caches: Vec<PathBuf>,
    /// Cache candidates left out as too wide (`/`, the home folder, a parent of it, or not an
    /// absolute path), each as `"<path> (<why>)"`.
    pub skipped_caches: Vec<String>,
    /// Credential stores the worker cannot read, with its shell (and, for Claude, its file
    /// tools). Empty for Codex in `workspace-write`, which cannot hide files from reads.
    pub unreadable_paths: Vec<PathBuf>,
    /// For a Claude worker in a linked git worktree, the source repository's paths it cannot
    /// write (`refs`, `packed-refs`, `HEAD`); empty for any other folder, and for Codex (whose
    /// profile makes nothing outside the folders above writable anyway).
    pub git_denied_paths: Vec<PathBuf>,
    /// The oldest Claude Code that can enforce the write wall, as `X.Y.Z`.
    pub min_claude_version: String,
    /// Whether a worker of this kind is stopped at its first event if Claude Code is older
    /// than `min_claude_version` (true for a confined Claude writer only; a Codex profile is
    /// protected the other way, by `--strict-config`).
    pub version_checked: bool,
}

/// What a writing worker of `runtime`, started with `config` in `workspace`, may touch. Read-only:
/// it starts no worker and changes nothing. It computes the answer with the same function a real
/// attempt uses ([`plan_for`]), so it is exactly what that attempt would be given.
pub fn confinement_report(config: &WorkerConfig, workspace: &Path, runtime: Runtime) -> ConfinementReport {
    let planned = plan_for(config, runtime, true, workspace);
    let sandbox = match (runtime, planned.confined, config.codex_write_sandbox) {
        (_, false, _) => "off",
        (Runtime::Claude, true, _) => "confined",
        (Runtime::Codex, true, CodexWriteSandbox::Profile) => "permission-profile",
        (Runtime::Codex, true, _) => "workspace-write",
    };
    let v = confine::MIN_CLAUDE_VERSION;
    ConfinementReport {
        runtime,
        workspace: workspace.to_path_buf(),
        sandbox: sandbox.to_string(),
        temp_folders: planned.plan.temp,
        writable_folders: if planned.confined { config.writable_dirs.iter().chain(&planned.plan.room).cloned().collect() } else { Vec::new() },
        // (`planned.plan.room` is `<room>/slots` and `<room>/tickets`: the settings file beside them is not writable.)
        tool_caches: planned.plan.tool_caches,
        skipped_caches: planned.skipped,
        unreadable_paths: planned.plan.unreadable,
        git_denied_paths: planned.plan.git_deny_write,
        min_claude_version: format!("{}.{}.{}", v[0], v[1], v[2]),
        version_checked: planned.check_version,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command;
    use nk_core::{CancelToken, Event, EventKind, EventSink, Fault, Outcome, PhaseId, RunId, Tier, WorkRequest, Worker};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::sync::Mutex;
    use std::time::Duration;

    fn quiet() -> WorkerConfig {
        WorkerConfig { discover_tool_caches: false, unreadable_paths: Vec::new(), ..WorkerConfig::default() }
    }

    fn request(runtime: Runtime, dir: &Path, may_write: bool) -> WorkRequest {
        WorkRequest {
            run: RunId::from("run_test"),
            phase: PhaseId::from("build"),
            attempt: 1,
            workdir: dir.to_path_buf(),
            prompt: "p".into(),
            runtime,
            model: String::new(),
            tier: Tier::Work,
            timeout: Duration::from_secs(20),
            may_write,
            resume_session: None,
            skills: Vec::new(),
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A repository with a linked worktree; returns (root guard, repo, worktree).
    fn worktree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let repo = root.path().join("repo");
        let work = root.path().join("work");
        fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a"), "a").unwrap_or_else(|e| panic!("{e}"));
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        git(&repo, &["worktree", "add", "-q", &work.display().to_string(), "-b", "nk/run"]);
        (root, repo, work)
    }

    fn strings(v: &serde_json::Value) -> Vec<String> {
        v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
    }

    fn texts(paths: &[PathBuf]) -> Vec<String> {
        paths.iter().map(|p| p.display().to_string()).collect()
    }

    /// What the `permissions.nk-worker.filesystem` table of a Codex command line says, as
    /// `(path, access)` pairs. Enough for the paths used in these tests (no quotes or commas).
    fn profile_entries(args: &[String]) -> Vec<(String, String)> {
        let table = args.iter().find_map(|a| a.strip_prefix("permissions.nk-worker.filesystem=")).unwrap_or("");
        table
            .trim_start_matches('{')
            .trim_end_matches('}')
            .split(',')
            .filter_map(|pair| pair.split_once("\"=\""))
            .map(|(k, v)| (k.trim_start_matches('"').to_string(), v.trim_end_matches('"').to_string()))
            .collect()
    }

    fn with_access(entries: &[(String, String)], access: &str) -> Vec<String> {
        entries.iter().filter(|(_, a)| a == access).map(|(k, _)| k.clone()).collect()
    }

    /// The lists on the real command line of an attempt built from the same plan.
    struct Lists {
        shell_write: Vec<String>,
        tools_write: Vec<String>,
        deny_read: Vec<String>,
        deny_write: Vec<String>,
        args: Vec<String>,
    }

    fn command_lists(cfg: &WorkerConfig, runtime: Runtime, work: &Path) -> Lists {
        let planned = plan_for(cfg, runtime, true, work);
        let inv = command::invocation(cfg, &request(runtime, work, true), "", None, &[], &planned.plan);
        let at = inv.args.iter().position(|a| a == "--settings").and_then(|i| inv.args.get(i + 1)).cloned().unwrap_or_default();
        let s: serde_json::Value = serde_json::from_str(&at).unwrap_or(serde_json::Value::Null);
        Lists {
            shell_write: strings(&s["sandbox"]["filesystem"]["allowWrite"]),
            tools_write: strings(&s["permissions"]["additionalDirectories"]),
            deny_read: strings(&s["sandbox"]["filesystem"]["denyRead"]),
            deny_write: strings(&s["sandbox"]["filesystem"]["denyWrite"]),
            args: inv.args,
        }
    }

    #[test]
    fn a_confined_claude_writer_report_lists_everything_it_may_touch_and_not_touch() {
        let (_root, _repo, work) = worktree();
        let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cfg = WorkerConfig {
            writable_dirs: vec!["/shared/target".into()],
            extra_cache_dirs: vec![cache.path().to_path_buf(), "/".into()],
            unreadable_paths: vec!["/h/.ssh".into(), "/h/.npmrc".into()],
            ..quiet()
        };
        let r = confinement_report(&cfg, &work, Runtime::Claude);
        assert_eq!(r.runtime, Runtime::Claude);
        assert_eq!(r.workspace, work);
        assert_eq!(r.sandbox, "confined");
        assert!(r.version_checked);
        assert_eq!(r.min_claude_version, "2.1.314");
        assert!(!r.temp_folders.is_empty() && r.temp_folders.iter().all(|t| t.is_dir()), "{:?}", r.temp_folders);
        assert_eq!(r.writable_folders, [PathBuf::from("/shared/target")]);
        assert_eq!(r.tool_caches, [cache.path().to_path_buf()]);
        assert_eq!(r.skipped_caches, ["/ (the root folder)"]);
        assert_eq!(r.unreadable_paths, [PathBuf::from("/h/.ssh"), PathBuf::from("/h/.npmrc")]);
        let tail: Vec<String> = r.git_denied_paths.iter().map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()).collect();
        // The workspace's `.git`, its git folder (named after the workspace), then the whole shared folder.
        assert_eq!(tail, [".git", "work", ".git"]);
    }

    #[test]
    fn a_codex_profile_report_says_what_the_profile_gives() {
        let (_root, _repo, work) = worktree();
        let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cfg = WorkerConfig {
            writable_dirs: vec!["/shared/target".into()],
            extra_cache_dirs: vec![cache.path().to_path_buf(), "/".into()],
            unreadable_paths: vec!["/h/.ssh".into(), "/h/.npmrc".into()],
            ..quiet()
        };
        let r = confinement_report(&cfg, &work, Runtime::Codex);
        assert_eq!(r.runtime, Runtime::Codex);
        assert_eq!(r.sandbox, "permission-profile");
        assert!(!r.version_checked);
        assert!(!r.temp_folders.is_empty(), "{r:?}");
        assert_eq!(r.writable_folders, [PathBuf::from("/shared/target")]);
        assert_eq!(r.tool_caches, [cache.path().to_path_buf()]);
        assert_eq!(r.skipped_caches, ["/ (the root folder)"]);
        assert_eq!(r.unreadable_paths, [PathBuf::from("/h/.ssh"), PathBuf::from("/h/.npmrc")]);
        assert!(r.git_denied_paths.is_empty(), "{r:?}");
    }

    #[test]
    fn the_codex_workspace_write_fallback_is_named_and_has_no_secrets_wall() {
        let plain = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cfg = WorkerConfig {
            codex_write_sandbox: CodexWriteSandbox::WorkspaceWrite,
            writable_dirs: vec!["/shared".into()],
            unreadable_paths: vec!["/h/.ssh".into()],
            ..quiet()
        };
        let r = confinement_report(&cfg, plain.path(), Runtime::Codex);
        assert_eq!(r.sandbox, "workspace-write");
        assert!(r.temp_folders.is_empty() && r.unreadable_paths.is_empty() && r.git_denied_paths.is_empty(), "{r:?}");
        assert_eq!(r.writable_folders, [PathBuf::from("/shared")]);
        // A plain folder has nothing denied in git either.
        let r = confinement_report(&quiet(), plain.path(), Runtime::Claude);
        assert!(r.git_denied_paths.is_empty());
    }

    #[test]
    fn with_the_sandbox_off_the_report_says_so_and_every_list_is_empty() {
        let (_root, _repo, work) = worktree();
        let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let base = WorkerConfig {
            writable_dirs: vec!["/shared".into()],
            extra_cache_dirs: vec![cache.path().to_path_buf()],
            unreadable_paths: vec!["/h/.ssh".into()],
            ..quiet()
        };
        let claude = WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Off, ..base.clone() };
        let r = confinement_report(&claude, &work, Runtime::Claude);
        assert_eq!(r.sandbox, "off");
        assert!(r.temp_folders.is_empty() && r.writable_folders.is_empty() && r.tool_caches.is_empty(), "{r:?}");
        assert!(r.unreadable_paths.is_empty() && r.git_denied_paths.is_empty() && r.skipped_caches.is_empty(), "{r:?}");
        assert!(!r.version_checked);
        let codex = WorkerConfig { codex_write_sandbox: CodexWriteSandbox::Off, ..base };
        let r = confinement_report(&codex, &work, Runtime::Codex);
        assert_eq!(r.sandbox, "off");
        assert!(r.writable_folders.is_empty() && r.tool_caches.is_empty() && r.temp_folders.is_empty() && r.unreadable_paths.is_empty(), "{r:?}");
        // The minimum version is always stated, so a doctor can show it whatever the mode.
        assert_eq!(r.min_claude_version, "2.1.314");
    }

    #[test]
    fn the_report_is_plain_serialisable_data() {
        let plain = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cfg = WorkerConfig { unreadable_paths: vec!["/h/.ssh".into()], ..quiet() };
        let r = confinement_report(&cfg, plain.path(), Runtime::Claude);
        let json = serde_json::to_string(&r).unwrap_or_default();
        assert!(json.contains("\"sandbox\":\"confined\"") && json.contains("\"min_claude_version\":\"2.1.314\""), "{json}");
        assert!(json.contains("\"runtime\":\"claude\""), "{json}");
        let back: ConfinementReport = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
        assert_eq!(back, r);
        let codex = confinement_report(&cfg, plain.path(), Runtime::Codex);
        assert!(serde_json::to_string(&codex).unwrap_or_default().contains("\"sandbox\":\"permission-profile\""));
    }

    #[test]
    fn the_report_changes_nothing_and_starts_no_worker() {
        let (_root, repo, work) = worktree();
        let count = |p: &Path| fs::read_dir(p).map(|d| d.count()).unwrap_or(0);
        let (a, b) = (count(&work), count(&repo));
        let cfg = WorkerConfig { claude_program: "/nonexistent/claude".into(), codex_program: "/nonexistent/codex".into(), ..quiet() };
        let _ = confinement_report(&cfg, &work, Runtime::Claude);
        let _ = confinement_report(&cfg, &work, Runtime::Codex);
        assert_eq!((count(&work), count(&repo)), (a, b));
    }

    #[test]
    fn the_report_is_exactly_what_the_command_line_of_a_real_claude_attempt_carries() {
        let (_root, _repo, work) = worktree();
        let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cfg = WorkerConfig {
            writable_dirs: vec!["/shared/target".into()],
            extra_cache_dirs: vec![cache.path().to_path_buf()],
            unreadable_paths: vec!["/h/.ssh".into()],
            ..quiet()
        };
        let r = confinement_report(&cfg, &work, Runtime::Claude);
        let l = command_lists(&cfg, Runtime::Claude, &work);
        assert_eq!(l.shell_write, texts(&[r.temp_folders.clone(), r.writable_folders.clone(), r.tool_caches.clone()].concat()));
        assert_eq!(l.tools_write, texts(&[r.temp_folders.clone(), r.writable_folders.clone()].concat()));
        assert_eq!(l.deny_read, texts(&r.unreadable_paths));
        assert_eq!(l.deny_write, texts(&r.git_denied_paths));
    }

    #[test]
    fn the_report_is_exactly_what_the_command_line_of_a_real_codex_attempt_carries() {
        let (_root, _repo, work) = worktree();
        let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let shared = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cfg = WorkerConfig {
            writable_dirs: vec![shared.path().to_path_buf()],
            extra_cache_dirs: vec![cache.path().to_path_buf()],
            unreadable_paths: vec!["/h/.ssh".into(), "/h/.npmrc".into()],
            ..quiet()
        };
        let r = confinement_report(&cfg, &work, Runtime::Codex);
        let args = command_lists(&cfg, Runtime::Codex, &work).args;
        let entries = profile_entries(&args);
        // Everything the report lists as writable is in the profile as `write`, symlinks resolved
        // and each folder once, together with the workspace; nothing else is writable.
        let writable: Vec<PathBuf> = [vec![work.clone()], r.temp_folders.clone(), r.writable_folders.clone(), r.tool_caches.clone()].concat();
        assert_eq!(with_access(&entries, "write"), texts(&confine::resolve_all(&writable)));
        // Everything unreadable is `deny`, as the report names it; reads are open otherwise.
        assert_eq!(with_access(&entries, "deny"), texts(&r.unreadable_paths));
        // Reads: the platform defaults and everything else, and Codex's own program, by
        // its real path, when it is found: Codex runs it again under the sandbox at start.
        let mut reads = vec![":minimal".to_string(), "/".to_string()];
        reads.extend(confine::resolve_program(&cfg.codex_program, std::env::var_os("PATH").as_deref()).map(|p| p.display().to_string()));
        assert_eq!(with_access(&entries, "read"), reads);
        assert!(args.contains(&"default_permissions=\"nk-worker\"".to_string()), "{args:?}");
        assert!(args.contains(&"permissions.nk-worker.network.enabled=true".to_string()), "{args:?}");
        assert!(args.contains(&"--strict-config".to_string()), "{args:?}");
        assert!(!args.iter().any(|a| a == "-s" || a.contains("sandbox_mode") || a.contains("sandbox_workspace_write")), "{args:?}");
        // The fallback names the same writable folders as roots instead.
        let fallback = WorkerConfig { codex_write_sandbox: CodexWriteSandbox::WorkspaceWrite, ..cfg };
        let rf = confinement_report(&fallback, &work, Runtime::Codex);
        let args = command_lists(&fallback, Runtime::Codex, &work).args;
        let roots = texts(&[rf.writable_folders.clone(), rf.tool_caches.clone()].concat());
        let quoted: Vec<String> = roots.iter().map(|t| format!("\"{t}\"")).collect();
        let want = format!("sandbox_workspace_write.writable_roots=[{}]", quoted.join(","));
        assert!(args.contains(&want), "{args:?}");
    }

    /// A sink that accepts everything.
    struct Null(Mutex<()>);

    impl EventSink for Null {
        fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
            let _guard = self.0.lock().map_err(|_| Fault::internal("poisoned"))?;
            Ok(Event { seq: 1, at_ms: 0, run: RunId::from("run_test"), phase: phase.cloned(), attempt, kind })
        }
    }

    fn fake(dir: &Path, name: &str, lines: &str) -> PathBuf {
        let program = dir.join(name);
        let body = format!("#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' \"$@\" > \"$0.args\"\n{lines}\n");
        fs::write(&program, body).unwrap_or_else(|e| panic!("{e}"));
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
        program
    }

    #[test]
    fn the_report_matches_the_settings_a_real_claude_run_hands_to_the_program() {
        let (root, _repo, work) = worktree();
        let tools = root.path().join("bin");
        fs::create_dir_all(&tools).unwrap_or_else(|e| panic!("{e}"));
        let lines = "echo '{\"type\":\"system\",\"subtype\":\"init\",\"claude_code_version\":\"2.1.322\"}'\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'";
        let program = fake(&tools, "claude", lines);
        let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cfg = WorkerConfig {
            claude_program: program,
            writable_dirs: vec!["/shared/target".into()],
            extra_cache_dirs: vec![cache.path().to_path_buf()],
            unreadable_paths: vec!["/h/.ssh".into()],
            ..quiet()
        };
        let r = confinement_report(&cfg, &work, Runtime::Claude);
        let run = crate::ProcessWorker::new(cfg)
            .run(&request(Runtime::Claude, &work, true), &Null(Mutex::new(())), &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run.exit, nk_core::WorkerExit::Completed);
        let args = fs::read_to_string(tools.join("claude.args")).unwrap_or_default();
        let json = args.split("--settings\n").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_default();
        let s: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
        assert_eq!(strings(&s["sandbox"]["filesystem"]["denyRead"]), texts(&r.unreadable_paths));
        assert_eq!(strings(&s["sandbox"]["filesystem"]["denyWrite"]), texts(&r.git_denied_paths));
        assert_eq!(
            strings(&s["sandbox"]["filesystem"]["allowWrite"]),
            texts(&[r.temp_folders.clone(), r.writable_folders.clone(), r.tool_caches.clone()].concat())
        );
    }

    /// The settings a real Claude writer is started with deny Write and Edit on the workspace's `.git` and on
    /// everything under `<common>/worktrees/<id>/`, and the shell cannot write them either.
    #[test]
    fn a_writer_in_a_linked_worktree_is_started_with_the_git_pointer_walled_from_the_file_tools_and_the_shell() {
        let (root, _repo, work) = worktree();
        let tools = root.path().join("bin");
        fs::create_dir_all(&tools).unwrap_or_else(|e| panic!("{e}"));
        let lines = "echo '{\"type\":\"system\",\"subtype\":\"init\",\"claude_code_version\":\"2.1.322\"}'\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'";
        let program = fake(&tools, "claude", lines);
        let cfg = WorkerConfig { claude_program: program, ..quiet() };
        let run = crate::ProcessWorker::new(cfg)
            .run(&request(Runtime::Claude, &work, true), &Null(Mutex::new(())), &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run.exit, nk_core::WorkerExit::Completed);
        let args = fs::read_to_string(tools.join("claude.args")).unwrap_or_default();
        let json = args.split("--settings\n").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_default();
        let s: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);

        // What the pointer is, read from the folder itself and not from the code under test.
        let dotgit = fs::read_to_string(work.join(".git")).unwrap_or_default();
        let gitdir = dotgit.trim().strip_prefix("gitdir: ").unwrap_or_default().to_string();
        assert!(gitdir.contains("/worktrees/"), "{dotgit}");
        let common = Path::new(&gitdir).parent().and_then(Path::parent).map(|p| p.display().to_string()).unwrap_or_default();
        let deny = strings(&s["permissions"]["deny"]);
        for tool in ["Write", "Edit"] {
            for rule in [
                format!("{tool}(/{})", work.join(".git").display()),
                format!("{tool}(/{gitdir})"),
                format!("{tool}(/{gitdir}/**)"),
                // The whole common folder, so another run's `worktrees/<id>/HEAD` and the shared
                // `index` are walled too, not only a list of names.
                format!("{tool}(/{common})"),
                format!("{tool}(/{common}/**)"),
            ] {
                assert!(deny.contains(&rule), "{rule} missing from {deny:?}");
            }
        }
        let shell_deny = strings(&s["sandbox"]["filesystem"]["denyWrite"]);
        for path in [work.join(".git").display().to_string(), gitdir.clone(), common.clone()] {
            assert!(shell_deny.contains(&path), "{path} missing from {shell_deny:?}");
        }
        // The file tools write the workspace and the temp folders, so the walls above are the only thing between them and `.git`.
        assert!(!strings(&s["permissions"]["additionalDirectories"]).iter().any(|d| d.contains(".git")), "{s}");
    }

    /// The writable list of a real writer holds nk's caches and none of the person's; each tool is pointed at nk's
    /// folder by the environment the program is started with; the folders exist and the person's cargo config is copied into
    /// nk's cargo home with no credentials. The home is a fake one: nothing of the real home is written.
    #[test]
    fn a_writer_is_given_nks_caches_through_its_environment_and_none_of_the_persons() {
        let (root, _repo, work) = worktree();
        let tools = root.path().join("bin");
        fs::create_dir_all(&tools).unwrap_or_else(|e| panic!("{e}"));
        let lines = "echo '{\"type\":\"system\",\"subtype\":\"init\",\"claude_code_version\":\"2.1.322\"}'\nenv > \"$0.env\"\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'";
        let program = fake(&tools, "claude", lines);
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        for person in [".cargo/registry", ".cargo/git", ".npm", "go/pkg/mod", "Library/Caches/pip", ".cache/uv", "Library/Caches/ms-playwright", ".gradle/caches", ".m2/repository"] {
            fs::create_dir_all(h.join(person)).unwrap_or_else(|e| panic!("{e}"));
        }
        let nk_root = h.join(".alluka/engine/caches");
        let cfg = WorkerConfig { claude_program: program, discover_tool_caches: true, nk_caches_dir: Some(nk_root.clone()), ..quiet() };
        let report = confinement_report(&cfg, &work, Runtime::Claude);
        let run = crate::ProcessWorker::new(cfg)
            .run(&request(Runtime::Claude, &work, true), &Null(Mutex::new(())), &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run.exit, nk_core::WorkerExit::Completed);
        let args = fs::read_to_string(tools.join("claude.args")).unwrap_or_default();
        let json = args.split("--settings\n").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_default();
        let s: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
        let shell = strings(&s["sandbox"]["filesystem"]["allowWrite"]);
        // (The person's `CARGO_TARGET_DIR` is not listed.)
        let in_nk = |list: Vec<String>| list.into_iter().filter(|d| d.starts_with(&nk_root.display().to_string())).collect::<Vec<_>>();
        assert_eq!(in_nk(texts(&report.tool_caches)), in_nk(shell.clone()), "the report says what the worker was given");
        for tool in ["cargo", "go", "uv", "pip", "npm", "playwright", "gradle", "maven", "maven-home"] {
            assert!(shell.contains(&nk_root.join(tool).display().to_string()), "{tool} missing from {shell:?}");
            assert!(nk_root.join(tool).is_dir(), "{tool} was not made");
            // Each tool folder holds nk's `.nk-keep`, which the worker may not write.
            let keep = nk_root.join(tool).join(".nk-keep").display().to_string();
            assert!(nk_root.join(tool).join(".nk-keep").is_file(), "{tool} has no .nk-keep");
            assert!(strings(&s["sandbox"]["filesystem"]["denyWrite"]).contains(&keep), "{keep} is not denied to the shell");
            assert!(strings(&s["permissions"]["deny"]).contains(&format!("Edit(/{keep})")), "{keep} is not denied to the file tools");
        }
        assert!(!shell.iter().any(|d| d.starts_with(&h.display().to_string()) && !d.starts_with(&nk_root.display().to_string())), "something of the person's is writable: {shell:?}");
        // The file tools never get a cache.
        assert!(!strings(&s["permissions"]["additionalDirectories"]).iter().any(|d| d.starts_with(&nk_root.display().to_string())), "{s}");

        // The program was started with each tool pointed at nk's folder, whatever the process's own environment says.
        let env = fs::read_to_string(tools.join("claude.env")).unwrap_or_default();
        for (name, tool) in [("CARGO_HOME", "cargo"), ("GOMODCACHE", "go/mod"), ("GOCACHE", "go/build"), ("UV_CACHE_DIR", "uv"), ("PIP_CACHE_DIR", "pip"), ("npm_config_cache", "npm"), ("PLAYWRIGHT_BROWSERS_PATH", "playwright"), ("GRADLE_USER_HOME", "gradle")] {
            assert!(env.lines().any(|l| *l == format!("{name}={}", nk_root.join(tool).display())), "{name} is not nk's: {env}");
        }
        // The package managers that keep a cache of their own are pointed at nk's folders too, and the
        // person's own build folder is not given (B3).
        // The Maven Wrapper's own folder.
        for (name, tool) in [("YARN_GLOBAL_FOLDER", "yarn"), ("npm_config_cache_dir", "pnpm-cache"), ("MAVEN_USER_HOME", "maven-home")] {
            assert!(env.lines().any(|l| *l == format!("{name}={}", nk_root.join(tool).display())), "{name} is not nk's: {env}");
        }
        let maven = format!("-Dmaven.repo.local={}", nk_root.join("maven").display());
        assert!(env.lines().any(|l| l.starts_with(&format!("MAVEN_OPTS={maven}"))), "{env}");
        assert!(env.lines().any(|l| l.starts_with(&format!("MAVEN_ARGS={maven}"))), "{env}");
        assert!(!env.lines().any(|l| l.starts_with("CARGO_TARGET_DIR=")), "the worker has the person's CARGO_TARGET_DIR: {env}");
    }

    /// With `CARGO_TARGET_DIR` in the engine's environment, the worker's has none (the rule that makes
    /// the worker's environment, with a parent that has it).
    #[test]
    fn the_workers_environment_has_no_cargo_target_dir_when_the_engines_has_one() {
        use std::ffi::OsString;
        let parent = vec![
            (OsString::from("CARGO_TARGET_DIR"), OsString::from("/home/example/shared-target")),
            (OsString::from("CARGO_HOME"), OsString::from("/home/example/.cargo")),
            (OsString::from("LANG"), OsString::from("en_US.UTF-8")),
        ];
        let made = crate::worker_env(parent, Runtime::Claude, &[]);
        let names: Vec<String> = made.iter().map(|(name, _)| name.to_string_lossy().into_owned()).collect();
        assert!(!names.iter().any(|n| n == "CARGO_TARGET_DIR"), "{names:?}");
        assert!(names.iter().any(|n| n == "LANG"), "the rest is inherited as before: {names:?}");
    }

    #[test]
    fn the_report_matches_the_profile_a_real_codex_run_hands_to_the_program() {
        let (root, _repo, work) = worktree();
        let tools = root.path().join("bin");
        fs::create_dir_all(&tools).unwrap_or_else(|e| panic!("{e}"));
        let lines = "echo '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'";
        let program = fake(&tools, "codex", lines);
        let cache = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cfg = WorkerConfig {
            codex_program: program,
            writable_dirs: vec!["/shared/target".into()],
            extra_cache_dirs: vec![cache.path().to_path_buf()],
            unreadable_paths: vec!["/h/.ssh".into()],
            ..quiet()
        };
        let r = confinement_report(&cfg, &work, Runtime::Codex);
        let run = crate::ProcessWorker::new(cfg)
            .run(&request(Runtime::Codex, &work, true), &Null(Mutex::new(())), &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run.exit, nk_core::WorkerExit::Completed);
        let args: Vec<String> = fs::read_to_string(tools.join("codex.args")).unwrap_or_default().lines().map(str::to_string).collect();
        let entries = profile_entries(&args);
        let writable: Vec<PathBuf> = [vec![work.clone()], r.temp_folders.clone(), r.writable_folders.clone(), r.tool_caches.clone()].concat();
        assert_eq!(with_access(&entries, "write"), texts(&confine::resolve_all(&writable)));
        assert_eq!(with_access(&entries, "deny"), texts(&r.unreadable_paths));
        assert!(args.contains(&"--strict-config".to_string()), "{args:?}");
    }

    /// Not a test: writes the exact command line (a JSON array of arguments, the prompt not
    /// included) a confined writer of `NK_PROBE_RUNTIME` (`claude` or `codex`, default
    /// `claude`) would be started with for the folder in `NK_PROBE_WORKDIR`, with the default
    /// config and the real environment, to the file in `NK_PROBE_OUT`. The live checks,
    /// done by hand, run `claude -p` or `codex exec` with it:
    /// `NK_PROBE_WORKDIR=<worktree> NK_PROBE_OUT=<file> cargo test -p nk-worker --
    /// --ignored write_the_command_line_for_a_live_probe`.
    #[test]
    #[ignore = "writes a file for a live probe; run by hand"]
    fn write_the_command_line_for_a_live_probe() {
        let (Some(work), Some(out)) = (std::env::var_os("NK_PROBE_WORKDIR"), std::env::var_os("NK_PROBE_OUT")) else {
            return;
        };
        let runtime = if std::env::var("NK_PROBE_RUNTIME").is_ok_and(|r| r == "codex") { Runtime::Codex } else { Runtime::Claude };
        let work = PathBuf::from(work);
        let args = command_lists(&WorkerConfig::default(), runtime, &work).args;
        fs::write(out, serde_json::to_string(&args).unwrap_or_default()).unwrap_or_else(|e| panic!("{e}"));
    }
}
