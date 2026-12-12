//! The exact command line for one attempt. It only builds strings from the config, the request and
//! the [`Plan`] that `report::plan_for` worked out for the attempt (and, for Codex, looks up where
//! its program really is).
//!
//! Built against Claude Code 2.1.322 and codex-cli 0.167.0. The prompt always goes in on
//! stdin, so it needs no shell quoting and has no length limit.

use crate::caches;
use crate::confine::{self, Plan};
use crate::{CLAUDE_MEMORY_SWITCH, ClaudeWriteSandbox, CodexWriteSandbox, WorkerConfig};
use nk_core::{Runtime, WorkRequest};
use std::path::{Path, PathBuf};

/// The name of the Codex permission profile built for each confined attempt.
const CODEX_PROFILE: &str = "nk-worker";

/// A program to start, its arguments, the text to write to its stdin, and the environment
/// variables to set for it (on top of what the process already has).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Invocation {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) stdin: String,
    pub(crate) env: Vec<(String, String)>,
}

/// What a read-only Claude worker may still do without being asked: read, search, look at
/// git history, and use the web. Everything else is denied by `dontAsk` mode, and the tools
/// that write are not even offered (see `WorkerConfig::claude_tools_read_only`). A reviewer's
/// verdict is its final message, so nothing here can write.
const CLAUDE_READ_ONLY_ALLOWED: [&str; 13] = [
    "Read",
    "Glob",
    "Grep",
    "WebSearch",
    "WebFetch",
    "Bash(ls)",
    "Bash(ls *)",
    "Bash(git status)",
    "Bash(git status *)",
    "Bash(git diff)",
    "Bash(git diff *)",
    "Bash(git log *)",
    "Bash(git show *)",
];

/// Builds the invocation for `request`, running `model` (empty means the program's own default).
///
/// `skill_dir` is a generated folder holding `.claude/skills/<name>` links (see `skills.rs`);
/// Claude is given the `Skill` tool and that folder. `git_env` is the guard's environment
/// (see `guard.rs`); Codex strips environment variables whose names contain `KEY`, so for
/// Codex the guard is also written into its own environment policy. `plan` is what an attempt
/// is given (temp folders, tool caches, unreadable stores, protected refs, resolved Codex
/// roots); it is empty for an attempt that is not walled.
pub(crate) fn invocation(
    config: &WorkerConfig,
    request: &WorkRequest,
    model: &str,
    skill_dir: Option<&Path>,
    git_env: &[(String, String)],
    plan: &Plan,
) -> Invocation {
    match request.runtime {
        Runtime::Claude => claude(config, request, model, skill_dir, plan),
        Runtime::Codex => codex(config, request, model, git_env, plan),
    }
}

fn claude(config: &WorkerConfig, request: &WorkRequest, model: &str, skill_dir: Option<&Path>, plan: &Plan) -> Invocation {
    let mut args: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose"].map(String::from).to_vec();
    if !model.is_empty() {
        args.extend(["--model".to_string(), model.to_string()]);
    }
    if let Some(effort) = config.claude_effort {
        args.extend(["--effort".to_string(), effort.as_str().to_string()]);
    }
    if let Some(session) = &request.resume_session {
        args.extend(["--resume".to_string(), session.clone()]);
    }
    if let Some(sources) = &config.setting_sources {
        args.extend(["--setting-sources".to_string(), sources.clone()]);
    }
    let mut tools = if request.may_write { config.claude_tools_write.clone() } else { config.claude_tools_read_only.clone() };
    if skill_dir.is_some() && !tools.iter().any(|t| t == "Skill") {
        tools.push("Skill".to_string());
    }
    if !tools.is_empty() {
        args.extend(["--tools".to_string(), tools.join(",")]);
    }
    if request.may_write && config.claude_write_sandbox == ClaudeWriteSandbox::Confined {
        args.extend(["--settings".to_string(), claude_confinement(config, plan)]);
    } else if !request.may_write && !plan.unreadable.is_empty() {
        args.extend(["--settings".to_string(), claude_read_wall(config, plan)]);
    }
    if let Some(dir) = skill_dir {
        args.extend(["--add-dir".to_string(), dir.display().to_string()]);
    }
    if request.may_write {
        args.extend(["--permission-mode".to_string(), "bypassPermissions".to_string()]);
    } else {
        args.extend(["--permission-mode".to_string(), "dontAsk".to_string()]);
        // Variadic, so it goes last.
        args.push("--allowedTools".to_string());
        args.extend(CLAUDE_READ_ONLY_ALLOWED.map(String::from));
    }
    // Claude Code keeps a memory per git repository and loads its index into every session started
    // in that repository or in a worktree of it, whatever `--setting-sources` says. A worker
    // must never get the person's memory, so every `claude` the engine starts has it turned off.
    let (name, value) = CLAUDE_MEMORY_SWITCH;
    Invocation { program: config.claude_program.clone(), args, stdin: prompt_for(config, request), env: vec![(name.to_string(), value.to_string())] }
}

/// Each path once, in order, as text.
fn unique_text<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for path in paths {
        let text = path.display().to_string();
        if !out.contains(&text) {
            out.push(text);
        }
    }
    out
}

/// The `--settings` JSON that confines a writing Claude worker (probed against Claude Code
/// 2.1.322, by hand):
///
/// - `sandbox`: on, and the attempt fails if it cannot start (`failIfUnavailable`); shell
///   commands run inside it without asking; the retry-outside-the-sandbox escape is off. The
///   sandbox lets the shell write in the work directory (and, for a git worktree, the
///   repository's shared `.git` except its `hooks` and `config`) and in `allowWrite`: the temp
///   folders, `WorkerConfig::writable_dirs` and the tool caches. `denyWrite` takes the
///   repository's refs back out of that allowance for a linked worktree. `denyRead` hides the
///   credential stores. It protects `.claude/settings*.json` and `.claude/skills` by itself.
///   Other reads are open. Network: every domain (`*`), because workers install packages.
///   `enableWeakerNetworkIsolation` lets Go programs verify TLS certificates (see
///   `WorkerConfig::claude_tls_trust_service`).
/// - `permissions`: the file tools (`Write`, `Edit`) refuse any path outside the work
///   directory and `additionalDirectories` (`blockWritesOutsideWorkingDirectories`), a call
///   that would need an answer is denied instead of waiting (`denyInsteadOfPrompting`), and
///   `deny` rules stop the file tools (`Read`, `Grep`, `Glob`) and the shell reading the
///   credential stores, in every permission mode.
///
/// The temp folders and `writable_dirs` go in both write lists; the tool caches only in the
/// shell's, so the file tools cannot write a cache.
fn claude_confinement(config: &WorkerConfig, plan: &Plan) -> String {
    let shell_write = unique_text(plan.temp.iter().chain(&config.writable_dirs).chain(&plan.room).chain(&plan.tool_caches));
    let tools_write = unique_text(plan.temp.iter().chain(&config.writable_dirs).chain(&plan.room));
    // What neither the shell nor the file tools may write: the git pointer and folders, and the `.nk-keep` file in
    // each of nk's tool folders, which a worker cannot remove, so it cannot empty, remove or swap the folder.
    let walls: Vec<PathBuf> = plan.git_deny_write.iter().chain(&plan.cache_keep).cloned().collect();
    let mut filesystem = serde_json::json!({ "allowWrite": shell_write });
    if !walls.is_empty() {
        filesystem["denyWrite"] = serde_json::json!(unique_text(&walls));
    }
    if !plan.unreadable.is_empty() {
        filesystem["denyRead"] = serde_json::json!(unique_text(&plan.unreadable));
    }
    let mut sandbox = serde_json::json!({
        "enabled": true,
        "failIfUnavailable": true,
        "autoAllowBashIfSandboxed": true,
        "allowUnsandboxedCommands": false,
        "filesystem": filesystem,
        // Local port binding is off in Claude Code's sandbox unless asked for, and then every test
        // that starts a local server (Go's httptest, a dev server) fails with "operation not
        // permitted" and can hang a worker for minutes (the 2026-11-12 eval: 6 of 27 runs).
        "network": { "allowedDomains": ["*"], "allowLocalBinding": true },
    });
    if config.claude_tls_trust_service {
        sandbox["enableWeakerNetworkIsolation"] = serde_json::json!(true);
    }
    let mut permissions = serde_json::json!({
        "blockWritesOutsideWorkingDirectories": true,
        "denyInsteadOfPrompting": true,
        "additionalDirectories": tools_write,
    });
    // The hidden paths cannot be read by the file tools, and the git pointer's files cannot be written by them:
    // the workspace is the file tools' to write, and `.git` is inside it.
    let mut deny = confine::read_deny_rules(&plan.unreadable);
    deny.extend(confine::write_deny_rules(&walls));
    if !deny.is_empty() {
        permissions["deny"] = serde_json::json!(deny);
    }
    serde_json::json!({ "sandbox": sandbox, "permissions": permissions }).to_string()
}

/// The `--settings` JSON that gives a read-only Claude worker (a reviewer, the planner) the same
/// hidden list as a writer, and nothing else:
///
/// - `sandbox`: on and failing closed, so its shell commands (`git diff --no-index` can read any
///   file) cannot read what `denyRead` hides, but `autoAllowBashIfSandboxed` is off, so a shell
///   command is still allowed only when it matches the short allow-list. Nothing is made
///   writable.
/// - `permissions.deny`: the same `Read(...)` rules as a writer's, for the file tools.
///
/// It is built from `plan.unreadable`, which is empty (and this is not called) when the person
/// turned the sandbox off or no sign-in path exists.
fn claude_read_wall(config: &WorkerConfig, plan: &Plan) -> String {
    let mut sandbox = serde_json::json!({
        "enabled": true,
        "failIfUnavailable": true,
        "autoAllowBashIfSandboxed": false,
        "allowUnsandboxedCommands": false,
        "filesystem": { "denyRead": unique_text(&plan.unreadable) },
        "network": { "allowedDomains": ["*"], "allowLocalBinding": true },
    });
    if config.claude_tls_trust_service {
        sandbox["enableWeakerNetworkIsolation"] = serde_json::json!(true);
    }
    let permissions = serde_json::json!({ "deny": confine::read_deny_rules(&plan.unreadable) });
    serde_json::json!({ "sandbox": sandbox, "permissions": permissions }).to_string()
}

/// The inline TOML table for `permissions.nk-worker.filesystem` (codex-cli 0.167.0): the
/// platform defaults and everything else readable, the folders in `plan.codex_writable` writable,
/// and the credential stores denied. Where one path is named twice the strongest wins
/// (`deny` over `write` over `read`), because a duplicate key is an error in Codex. Codex
/// resolves a narrower rule over a wider one, so a denied folder inside a writable one stays
/// denied (probed with `codex sandbox`). A read-only worker has nothing in `codex_writable`, so
/// its table makes nothing writable.
///
/// `program` is Codex's own program, as it is started (see [`codex`]): it is made readable by name,
/// because Codex runs it again under the sandbox to load AGENTS.md and the installer keeps it in
/// `~/.codex/packages`, which the hidden list covers. The grant is the one file, never its folder.
fn codex_filesystem(plan: &Plan, program: Option<&Path>) -> String {
    fn rank(access: &str) -> u8 {
        match access {
            "deny" => 3,
            "write" => 2,
            _ => 1,
        }
    }
    let mut entries: Vec<(String, &'static str)> = vec![(":minimal".to_string(), "read"), ("/".to_string(), "read")];
    let mut put = |path: String, access: &'static str| match entries.iter_mut().find(|(key, _)| *key == path) {
        Some(entry) if rank(access) > rank(entry.1) => entry.1 = access,
        Some(_) => {}
        None => entries.push((path, access)),
    };
    if let Some(program) = program {
        put(program.display().to_string(), "read");
    }
    for path in unique_text(&plan.codex_writable) {
        put(path, "write");
    }
    for path in unique_text(&plan.unreadable) {
        put(path, "deny");
    }
    let pairs: Vec<String> = entries.iter().map(|(path, access)| format!("{}={}", toml_string(path), toml_string(access))).collect();
    format!("{{{}}}", pairs.join(","))
}

/// The arguments that run a Codex attempt in the permission profile built from `plan`. With
/// `network` the profile turns the network on (writers); without it Codex keeps its own default,
/// which is off (read-only workers). `--strict-config` makes a Codex that does not know one of
/// these keys stop with an error: without it the key would be ignored and the person's own
/// `sandbox_mode` would apply.
fn codex_profile_args(args: &mut Vec<String>, plan: &Plan, network: bool, program: Option<&Path>) {
    args.push("--strict-config".to_string());
    args.extend(["-c".to_string(), format!("default_permissions={}", toml_string(CODEX_PROFILE))]);
    args.extend(["-c".to_string(), format!("permissions.{CODEX_PROFILE}.filesystem={}", codex_filesystem(plan, program))]);
    if network {
        args.extend(["-c".to_string(), format!("permissions.{CODEX_PROFILE}.network.enabled=true")]);
    }
    args.extend(["-c".to_string(), "approval_policy=\"never\"".to_string()]);
}

fn codex(config: &WorkerConfig, request: &WorkRequest, model: &str, git_env: &[(String, String)], plan: &Plan) -> Invocation {
    // Started by its real path: Codex runs its own program again, under the sandbox, by the path it
    // was started with, and a link into a folder the profile hides cannot be read there.
    // Not found: the name as the person set it, so that the error says what they set.
    let program = confine::resolve_program(&config.codex_program, std::env::var_os("PATH").as_deref());
    let resume = request.resume_session.is_some();
    let mut args: Vec<String> = vec!["exec".to_string()];
    if resume {
        args.push("resume".to_string());
    }
    args.extend(["--json", "--skip-git-repo-check"].map(String::from));
    if !resume {
        // `resume` has no `-C`; the process is started in the work directory anyway.
        args.extend(["-C".to_string(), request.workdir.display().to_string()]);
    }
    if !model.is_empty() {
        args.extend(["-m".to_string(), model.to_string()]);
    }
    match (request.may_write, config.codex_write_sandbox) {
        (true, CodexWriteSandbox::Off) => args.push("--dangerously-bypass-approvals-and-sandbox".to_string()),
        // A permission profile replaces `sandbox_mode` (Codex refuses both).
        (true, CodexWriteSandbox::Profile) => codex_profile_args(&mut args, plan, true, program.as_deref()),
        (true, CodexWriteSandbox::WorkspaceWrite) => {
            // `resume` has no `-s`, so the same setting goes through `-c`.
            if resume {
                args.extend(["-c".to_string(), "sandbox_mode=\"workspace-write\"".to_string()]);
            } else {
                args.extend(["-s".to_string(), "workspace-write".to_string()]);
            }
            args.extend(["-c".to_string(), "approval_policy=\"never\"".to_string()]);
            args.extend(["-c".to_string(), "sandbox_workspace_write.network_access=true".to_string()]);
            // Codex has one list for everything: the extra folders and the tool caches.
            let roots: Vec<String> = unique_text(config.writable_dirs.iter().chain(&plan.room).chain(&plan.tool_caches)).iter().map(|d| toml_string(d)).collect();
            if !roots.is_empty() {
                args.extend(["-c".to_string(), format!("sandbox_workspace_write.writable_roots=[{}]", roots.join(","))]);
            }
        }
        // A read-only worker with sign-in paths to hide runs in a profile that makes nothing
        // writable: Codex's `read-only` sandbox cannot hide a file from reads.
        (false, CodexWriteSandbox::Profile) if !plan.unreadable.is_empty() => codex_profile_args(&mut args, plan, false, program.as_deref()),
        (false, _) if resume => args.extend(["-c".to_string(), "sandbox_mode=\"read-only\"".to_string()]),
        (false, _) => args.extend(["-s".to_string(), "read-only".to_string()]),
    }
    for (name, value) in git_env {
        args.extend(["-c".to_string(), format!("shell_environment_policy.set.{name}={}", toml_string(value))]);
    }
    // The cache variables go the same way: a person's Codex config with
    // `shell_environment_policy.inherit = "core"` would otherwise drop them from the commands Codex runs, and the tools would
    // fall back to the person's caches, which the shell cannot write.
    // Only nk's own words go on the command line: a process's arguments can be read by other
    // processes and the dry-run report prints them, and the person's own `MAVEN_OPTS` or `MAVEN_ARGS` may hold a proxy password.
    // The person's words are in the process's own environment, which is where the variable is set in full.
    for (name, value) in &plan.cache_env {
        args.extend(["-c".to_string(), format!("shell_environment_policy.set.{name}={}", toml_string(caches::nk_words_only(name, value)))]);
    }
    if let Some(session) = &request.resume_session {
        args.push(session.clone());
    }
    args.push("-".to_string());
    Invocation { program: program.unwrap_or_else(|| config.codex_program.clone()), args, stdin: prompt_for(config, request), env: Vec::new() }
}

/// The standing rule that every worker which may build or test is started with: heavy
/// commands take turns on this Mac, and `nk room run` is how a worker waits for its turn. Under a
/// phase's CHECK the room is already held (`NK_ROOM_HELD`), so the rule passes straight through.
pub const HEAVY_COMMAND_RULE: &str = "## Standing rule: heavy commands\n\n- Run a build or a test suite as `nk room run --wait-secs 90 -- <command>` (for example `nk room run --wait-secs 90 -- cargo test`), because heavy commands take turns on this Mac and one that starts beside others slows every one of them; the wait is capped at 90 seconds because your tool's own time limit is shorter than a long wait, and after it the command runs anyway.\n";

/// What goes in on the program's stdin: the prompt the engine built and, for a worker that may
/// change files (it may build and test), the standing rule about heavy commands after it. A
/// read-only worker cannot write the room's folder, so it is not told.
fn prompt_for(config: &WorkerConfig, request: &WorkRequest) -> String {
    if !request.may_write || !config.heavy_command_rule {
        return request.prompt.clone();
    }
    let gap = if request.prompt.ends_with("\n\n") {
        ""
    } else if request.prompt.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{}{gap}{HEAVY_COMMAND_RULE}", request.prompt)
}

/// A TOML basic string for `value`, as `codex -c key=value` parses it.
fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::Tier;
    use std::time::Duration;

    fn request(runtime: Runtime, may_write: bool, resume: Option<&str>) -> WorkRequest {
        WorkRequest {
            run: nk_core::RunId::from("run_1"),
            phase: "build".into(),
            attempt: 1,
            workdir: "/work/space".into(),
            prompt: "do the thing".into(),
            runtime,
            model: String::new(),
            tier: Tier::Work,
            timeout: Duration::from_secs(5),
            may_write,
            resume_session: resume.map(str::to_string),
            skills: Vec::new(),
        }
    }

    fn build(cfg: &WorkerConfig, req: &WorkRequest, model: &str) -> Invocation {
        invocation(cfg, req, model, None, &[], &Plan::default())
    }

    fn build_with(cfg: &WorkerConfig, req: &WorkRequest, plan: &Plan) -> Invocation {
        invocation(cfg, req, "", None, &[], plan)
    }

    /// The config for the Codex fallback sandbox, which several older tests are about.
    fn fallback() -> WorkerConfig {
        WorkerConfig { codex_write_sandbox: CodexWriteSandbox::WorkspaceWrite, ..WorkerConfig::default() }
    }

    fn has_pair(args: &[String], a: &str, b: &str) -> bool {
        args.windows(2).any(|w| w[0] == a && w[1] == b)
    }

    fn after(args: &[String], flag: &str) -> String {
        args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned().unwrap_or_default()
    }

    fn full_plan() -> Plan {
        Plan {
            temp: vec!["/tmp".into(), "/var/T".into()],
            tool_caches: vec!["/h/.npm".into(), "/h/go/pkg/mod".into()],
            unreadable: vec!["/h/.ssh".into(), "/h/.npmrc".into()],
            git_deny_write: vec!["/r/.git/refs".into(), "/r/.git/packed-refs".into(), "/r/.git/HEAD".into()],
            codex_writable: vec!["/w".into(), "/private/tmp".into(), "/shared".into(), "/h/.npm".into()],
            room: Vec::new(),
            cache_env: Vec::new(),
            cache_make: Vec::new(),
            cache_root: None,
            cargo_config: None,
            cache_keep: Vec::new(),
        }
    }

    /// A config whose Codex program is not there, so the table has no grant for it and the exact
    /// tables below do not depend on where the machine's Codex is installed.
    fn no_codex_here() -> WorkerConfig {
        WorkerConfig { codex_program: "/no/such/place/codex".into(), ..WorkerConfig::default() }
    }

    /// What a read-only worker is given: the hidden list and nothing writable.
    fn wall_only() -> Plan {
        Plan { unreadable: vec!["/h/.ssh".into(), "/h/.claude/projects".into()], ..Plan::default() }
    }

    fn settings_of(inv: &Invocation) -> serde_json::Value {
        serde_json::from_str(&after(&inv.args, "--settings")).unwrap_or(serde_json::Value::Null)
    }

    fn strings(v: &serde_json::Value) -> Vec<String> {
        v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
    }

    #[test]
    fn claude_write_mode_streams_json_and_takes_the_prompt_on_stdin() {
        let cfg = WorkerConfig::default();
        let inv = build(&cfg, &request(Runtime::Claude, true, None), "sonnet");
        // A writer's prompt is followed by the standing rule about heavy commands (see `room_heavy_commands_tests.rs`).
        assert_eq!(inv.stdin, format!("do the thing\n\n{}", crate::HEAVY_COMMAND_RULE));
        assert_eq!(&inv.args[..4], ["-p", "--output-format", "stream-json", "--verbose"]);
        assert!(has_pair(&inv.args, "--model", "sonnet"));
        assert!(has_pair(&inv.args, "--permission-mode", "bypassPermissions"));
        assert!(!inv.args.iter().any(|a| a == "do the thing"), "prompt must not be an argument");
    }

    #[test]
    fn every_claude_command_carries_the_switch_that_turns_the_persons_memory_off() {
        let switch = vec![("CLAUDE_CODE_DISABLE_AUTO_MEMORY".to_string(), "1".to_string())];
        let cfg = WorkerConfig::default();
        // A confined writer, an unconfined one, a resumed one, a read-only worker with and
        // without a wall, and the planner's shape: read-only, a model named, nothing else.
        assert_eq!(build_with(&cfg, &request(Runtime::Claude, true, None), &full_plan()).env, switch);
        let off = WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Off, ..WorkerConfig::default() };
        assert_eq!(build(&off, &request(Runtime::Claude, true, None), "").env, switch);
        assert_eq!(build(&cfg, &request(Runtime::Claude, true, Some("sess-1")), "").env, switch);
        assert_eq!(build(&cfg, &request(Runtime::Claude, false, None), "").env, switch);
        assert_eq!(build_with(&cfg, &request(Runtime::Claude, false, None), &wall_only()).env, switch);
        assert_eq!(build(&cfg, &request(Runtime::Claude, false, None), "haiku").env, switch);
        // The variable is not an argument, and Codex has no use for it.
        assert!(!build(&cfg, &request(Runtime::Claude, true, None), "").args.iter().any(|a| a.contains("AUTO_MEMORY")));
        assert!(build(&cfg, &request(Runtime::Codex, true, None), "").env.is_empty());
    }

    #[test]
    fn claude_starts_lean_with_project_settings_only_and_the_writers_tool_list() {
        let cfg = WorkerConfig::default();
        let inv = build(&cfg, &request(Runtime::Claude, true, None), "sonnet");
        assert!(has_pair(&inv.args, "--setting-sources", "project"));
        assert_eq!(after(&inv.args, "--tools"), "Bash,Read,Edit,Write,Glob,Grep,WebSearch,WebFetch");
    }

    #[test]
    fn claude_setting_sources_and_tools_can_be_changed_or_left_out() {
        let cfg = WorkerConfig { setting_sources: None, claude_tools_write: Vec::new(), ..WorkerConfig::default() };
        let inv = build(&cfg, &request(Runtime::Claude, true, None), "sonnet");
        assert!(!inv.args.iter().any(|a| a == "--setting-sources" || a == "--tools"), "{:?}", inv.args);
        let cfg = WorkerConfig { setting_sources: Some("user,project".into()), ..WorkerConfig::default() };
        let inv = build(&cfg, &request(Runtime::Claude, true, None), "sonnet");
        assert!(has_pair(&inv.args, "--setting-sources", "user,project"));
    }

    #[test]
    fn claude_writers_are_confined_by_default_and_never_stop_to_ask() {
        let inv = build(&WorkerConfig::default(), &request(Runtime::Claude, true, None), "sonnet");
        let s = settings_of(&inv);
        assert_eq!(s["sandbox"]["enabled"], true, "{:?}", inv.args);
        assert_eq!(s["sandbox"]["failIfUnavailable"], true);
        assert_eq!(s["sandbox"]["allowUnsandboxedCommands"], false);
        assert_eq!(s["sandbox"]["autoAllowBashIfSandboxed"], true);
        assert_eq!(s["sandbox"]["network"]["allowedDomains"], serde_json::json!(["*"]));
        // A worker can run tests that start a local server.
        assert_eq!(s["sandbox"]["network"]["allowLocalBinding"], true);
        assert_eq!(s["permissions"]["blockWritesOutsideWorkingDirectories"], true);
        assert_eq!(s["permissions"]["denyInsteadOfPrompting"], true);
        // Nothing is asked: the permission mode still never prompts.
        assert!(has_pair(&inv.args, "--permission-mode", "bypassPermissions"));
    }

    #[test]
    fn the_shell_gets_the_tool_caches_and_the_file_tools_do_not() {
        let cfg = WorkerConfig { writable_dirs: vec!["/shared/target".into()], ..WorkerConfig::default() };
        let s = settings_of(&build_with(&cfg, &request(Runtime::Claude, true, None), &full_plan()));
        let shell = strings(&s["sandbox"]["filesystem"]["allowWrite"]);
        let tools = strings(&s["permissions"]["additionalDirectories"]);
        assert_eq!(shell, ["/tmp", "/var/T", "/shared/target", "/h/.npm", "/h/go/pkg/mod"]);
        assert_eq!(tools, ["/tmp", "/var/T", "/shared/target"]);
        assert!(!tools.iter().any(|t| t.contains(".npm") || t.contains("go/pkg")), "{tools:?}");
    }

    #[test]
    fn credential_stores_are_hidden_from_the_shell_and_denied_to_the_file_tools() {
        let s = settings_of(&build_with(&WorkerConfig::default(), &request(Runtime::Claude, true, None), &full_plan()));
        assert_eq!(strings(&s["sandbox"]["filesystem"]["denyRead"]), ["/h/.ssh", "/h/.npmrc"]);
        let deny = strings(&s["permissions"]["deny"]);
        assert_eq!(deny[..4], ["Read(//h/.ssh)", "Read(//h/.ssh/**)", "Read(//h/.npmrc)", "Read(//h/.npmrc/**)"]);
        // After the reads come the writes the file tools may not make (the git pointer's files).
        assert!(deny[4..].iter().all(|rule| rule.starts_with("Edit(") || rule.starts_with("Write(")), "{deny:?}");
        // No list, no wall: the keys are left out, not written empty.
        let s = settings_of(&build(&WorkerConfig::default(), &request(Runtime::Claude, true, None), ""));
        assert!(s["sandbox"]["filesystem"].get("denyRead").is_none(), "{s}");
        assert!(s["permissions"].get("deny").is_none(), "{s}");
    }

    /// The file tools are walled from the git pointer as the shell is, with the rule form the read wall uses.
    #[test]
    fn the_file_tools_are_denied_the_git_pointer_with_edit_and_write_rules() {
        let plan = Plan { git_deny_write: vec!["/w/.git".into(), "/r/.git/worktrees/run_1".into(), "/r/.git".into()], ..full_plan() };
        let s = settings_of(&build_with(&WorkerConfig::default(), &request(Runtime::Claude, true, None), &plan));
        let deny = strings(&s["permissions"]["deny"]);
        for rule in [
            "Edit(//w/.git)",
            "Write(//w/.git)",
            "Edit(//r/.git/worktrees/run_1)",
            "Edit(//r/.git/worktrees/run_1/**)",
            "Write(//r/.git/worktrees/run_1)",
            "Write(//r/.git/worktrees/run_1/**)",
            // The whole common folder (review W4), for the file tools as for the shell.
            "Edit(//r/.git)",
            "Edit(//r/.git/**)",
            "Write(//r/.git/**)",
        ] {
            assert!(deny.contains(&rule.to_string()), "{rule} missing from {deny:?}");
        }
        assert_eq!(strings(&s["sandbox"]["filesystem"]["denyWrite"]), ["/w/.git", "/r/.git/worktrees/run_1", "/r/.git"]);
        // A plan with no linked worktree has no write rules, and a plan with neither list has no `deny` key.
        let plain = Plan { git_deny_write: Vec::new(), unreadable: Vec::new(), ..full_plan() };
        let s = settings_of(&build_with(&WorkerConfig::default(), &request(Runtime::Claude, true, None), &plain));
        assert!(s["permissions"].get("deny").is_none(), "{s}");
    }

    /// The shell's writable list is nk's caches (as the plan names them) and nothing of the person's.
    #[test]
    fn the_writable_list_of_a_writer_holds_the_nk_caches_and_not_the_persons() {
        let plan = Plan { tool_caches: vec!["/h/.alluka/engine/caches/cargo".into(), "/h/.alluka/engine/caches/go".into()], ..full_plan() };
        let s = settings_of(&build_with(&WorkerConfig::default(), &request(Runtime::Claude, true, None), &plan));
        let shell = strings(&s["sandbox"]["filesystem"]["allowWrite"]);
        assert_eq!(shell, ["/tmp", "/var/T", "/h/.alluka/engine/caches/cargo", "/h/.alluka/engine/caches/go"]);
        assert!(!shell.iter().any(|d| d.contains(".cargo") || d.contains(".npm") || d.contains("go/pkg")), "{shell:?}");
    }

    /// A Codex worker gets the cache variables through its environment policy, which its own config
    /// cannot strip, as it gets the git guard.
    #[test]
    fn a_codex_worker_gets_the_cache_variables_through_its_shell_environment_policy() {
        let plan = Plan {
            cache_env: vec![("GOMODCACHE".into(), "/h/.alluka/engine/caches/go/mod".into()), ("MAVEN_OPTS".into(), "-Dmaven.repo.local=/h/m -Xmx1g".into())],
            ..full_plan()
        };
        for may_write in [true, false] {
            let inv = build_with(&WorkerConfig::default(), &request(Runtime::Codex, may_write, None), &plan);
            assert!(has_pair(&inv.args, "-c", "shell_environment_policy.set.GOMODCACHE=\"/h/.alluka/engine/caches/go/mod\""), "{:?}", inv.args);
            // Only nk's own word: the person's (`-Xmx1g`, and whatever else follows) stays out of the command line (re-review N5).
            assert!(has_pair(&inv.args, "-c", "shell_environment_policy.set.MAVEN_OPTS=\"-Dmaven.repo.local=/h/m\""), "{:?}", inv.args);
            assert!(!inv.args.iter().any(|a| a.contains("-Xmx1g")), "the person's own words are on Codex's command line: {:?}", inv.args);
        }
    }

    /// A proxy password in the person's `MAVEN_OPTS` or `MAVEN_ARGS` is not written to Codex's
    /// arguments (which other processes can read and the dry-run report prints).
    #[test]
    fn the_persons_words_of_maven_opts_and_maven_args_are_not_on_codexs_command_line() {
        let plan = Plan {
            cache_env: vec![
                ("MAVEN_OPTS".into(), "-Dmaven.repo.local=/h/m -Dhttps.proxyPassword=hunter2".into()),
                ("MAVEN_ARGS".into(), "-Dmaven.repo.local=/h/m --settings /h/s.xml -Dtoken=abc123".into()),
                ("GOCACHE".into(), "/h/.alluka/engine/caches/go/build".into()),
            ],
            ..full_plan()
        };
        let inv = build_with(&WorkerConfig::default(), &request(Runtime::Codex, true, None), &plan);
        assert!(!inv.args.iter().any(|a| a.contains("hunter2") || a.contains("abc123") || a.contains("s.xml")), "{:?}", inv.args);
        assert!(has_pair(&inv.args, "-c", "shell_environment_policy.set.MAVEN_OPTS=\"-Dmaven.repo.local=/h/m\""), "{:?}", inv.args);
        assert!(has_pair(&inv.args, "-c", "shell_environment_policy.set.MAVEN_ARGS=\"-Dmaven.repo.local=/h/m\""), "{:?}", inv.args);
        assert!(has_pair(&inv.args, "-c", "shell_environment_policy.set.GOCACHE=\"/h/.alluka/engine/caches/go/build\""), "{:?}", inv.args);
    }

    /// The `.nk-keep` file of each tool folder is on the shell's `denyWrite` and denied to the file
    /// tools, next to the git walls and not instead of them.
    #[test]
    fn the_deny_list_holds_each_tool_folders_nk_keep_file() {
        let home = std::path::Path::new("/h");
        let config = WorkerConfig { nk_caches_dir: Some("/h/.alluka/engine/caches".into()), ..WorkerConfig::default() };
        let found = caches::find(&config, &|_| None, Some(home));
        assert!(found.keep.len() >= 16, "{:?}", found.keep);
        let plan = Plan { tool_caches: found.dirs, cache_keep: found.keep.clone(), ..full_plan() };
        let s = settings_of(&build_with(&WorkerConfig::default(), &request(Runtime::Claude, true, None), &plan));
        let deny_write = strings(&s["sandbox"]["filesystem"]["denyWrite"]);
        let rules = strings(&s["permissions"]["deny"]);
        for file in &found.keep {
            let text = file.display().to_string();
            assert!(text.ends_with("/.nk-keep"), "{text}");
            assert!(deny_write.contains(&text), "{text} missing from {deny_write:?}");
            for tool in ["Edit", "Write"] {
                assert!(rules.contains(&format!("{tool}(/{text})")), "{tool} rule for {text} missing from {rules:?}");
            }
        }
        for tool in ["cargo", "go", "maven", "maven-home", "yarn"] {
            assert!(deny_write.contains(&format!("/h/.alluka/engine/caches/{tool}/.nk-keep")), "{tool}: {deny_write:?}");
        }
        // The git walls are still there.
        assert!(deny_write.contains(&"/r/.git/refs".to_string()), "{deny_write:?}");
        // And the shell may still write the folders themselves, which is what the file is for.
        let shell = strings(&s["sandbox"]["filesystem"]["allowWrite"]);
        assert!(shell.contains(&"/h/.alluka/engine/caches/cargo".to_string()), "{shell:?}");
    }

    #[test]
    fn a_linked_worktrees_refs_are_taken_out_of_the_writable_git_folder() {
        let s = settings_of(&build_with(&WorkerConfig::default(), &request(Runtime::Claude, true, None), &full_plan()));
        assert_eq!(strings(&s["sandbox"]["filesystem"]["denyWrite"]), ["/r/.git/refs", "/r/.git/packed-refs", "/r/.git/HEAD"]);
        let s = settings_of(&build(&WorkerConfig::default(), &request(Runtime::Claude, true, None), ""));
        assert!(s["sandbox"]["filesystem"].get("denyWrite").is_none(), "{s}");
    }

    #[test]
    fn the_tls_trust_service_is_allowed_by_default_for_go_and_can_be_switched_off() {
        let s = settings_of(&build(&WorkerConfig::default(), &request(Runtime::Claude, true, None), ""));
        assert_eq!(s["sandbox"]["enableWeakerNetworkIsolation"], true);
        let cfg = WorkerConfig { claude_tls_trust_service: false, ..WorkerConfig::default() };
        let s = settings_of(&build(&cfg, &request(Runtime::Claude, true, None), ""));
        assert!(s["sandbox"].get("enableWeakerNetworkIsolation").is_none(), "{s}");
    }

    #[test]
    fn a_folder_in_two_lists_is_written_once() {
        let cfg = WorkerConfig { writable_dirs: vec!["/tmp".into(), "/h/.npm".into()], ..WorkerConfig::default() };
        let s = settings_of(&build_with(&cfg, &request(Runtime::Claude, true, None), &full_plan()));
        assert_eq!(strings(&s["sandbox"]["filesystem"]["allowWrite"]), ["/tmp", "/var/T", "/h/.npm", "/h/go/pkg/mod"]);
    }

    #[test]
    fn the_confinement_json_is_on_one_line() {
        let json = claude_confinement(&WorkerConfig::default(), &full_plan());
        assert!(!json.contains('\n'));
        assert!(serde_json::from_str::<serde_json::Value>(&json).is_ok());
    }

    #[test]
    fn the_confinement_can_be_switched_off_and_the_read_only_wall_follows_the_plan() {
        let cfg = WorkerConfig { claude_write_sandbox: ClaudeWriteSandbox::Off, ..WorkerConfig::default() };
        let inv = build_with(&cfg, &request(Runtime::Claude, true, None), &full_plan());
        assert!(!inv.args.iter().any(|a| a == "--settings" || a.contains("sandbox")), "{:?}", inv.args);
        assert!(has_pair(&inv.args, "--permission-mode", "bypassPermissions"));
        // A read-only worker with nothing to hide carries no settings at all.
        let inv = build(&WorkerConfig::default(), &request(Runtime::Claude, false, None), "");
        assert!(!inv.args.iter().any(|a| a == "--settings"), "{:?}", inv.args);
        // The Claude sandbox does not touch Codex's line.
        let inv = build_with(&WorkerConfig::default(), &request(Runtime::Codex, true, None), &full_plan());
        assert!(!inv.args.iter().any(|a| a == "--settings"));
    }

    #[test]
    fn a_read_only_claude_worker_is_given_the_full_hidden_list_and_nothing_writable() {
        // This replaces the test that said a read-only worker carries no sandbox settings: a
        // reviewer and the planner get the same hidden list as a writer.
        let inv = build_with(&WorkerConfig::default(), &request(Runtime::Claude, false, None), &full_plan());
        let s = settings_of(&inv);
        assert_eq!(strings(&s["sandbox"]["filesystem"]["denyRead"]), ["/h/.ssh", "/h/.npmrc"], "{:?}", inv.args);
        assert_eq!(strings(&s["permissions"]["deny"]), ["Read(//h/.ssh)", "Read(//h/.ssh/**)", "Read(//h/.npmrc)", "Read(//h/.npmrc/**)"]);
        // The sandbox is on and fails closed but does not allow a shell command by itself.
        assert_eq!(s["sandbox"]["enabled"], true);
        assert_eq!(s["sandbox"]["failIfUnavailable"], true);
        assert_eq!(s["sandbox"]["autoAllowBashIfSandboxed"], false);
        assert_eq!(s["sandbox"]["allowUnsandboxedCommands"], false);
        // Nothing is writable, nothing else is walled: no write lists, no git paths, no write block.
        assert!(s["sandbox"]["filesystem"].get("allowWrite").is_none() && s["sandbox"]["filesystem"].get("denyWrite").is_none(), "{s}");
        assert!(s["permissions"].get("additionalDirectories").is_none() && s["permissions"].get("blockWritesOutsideWorkingDirectories").is_none(), "{s}");
        // Still dontAsk, still no writing tool, the allow-list still last.
        assert!(has_pair(&inv.args, "--permission-mode", "dontAsk"));
        assert!(!inv.args.iter().any(|a| a.contains("bypass")));
        let at = inv.args.iter().position(|a| a == "--allowedTools").unwrap_or(0);
        assert_eq!(inv.args.len() - at - 1, CLAUDE_READ_ONLY_ALLOWED.len());
        assert!(at > inv.args.iter().position(|a| a == "--settings").unwrap_or(usize::MAX), "the settings come before the variadic allow-list");
        // The TLS switch follows the config, as for writers.
        let cfg = WorkerConfig { claude_tls_trust_service: false, ..WorkerConfig::default() };
        assert!(settings_of(&build_with(&cfg, &request(Runtime::Claude, false, None), &wall_only()))["sandbox"].get("enableWeakerNetworkIsolation").is_none());
    }

    #[test]
    fn claude_read_only_mode_offers_no_writing_tool_and_no_nk_folder_rules() {
        let cfg = WorkerConfig::default();
        let inv = build(&cfg, &request(Runtime::Claude, false, None), "sonnet");
        assert!(has_pair(&inv.args, "--permission-mode", "dontAsk"));
        assert_eq!(after(&inv.args, "--tools"), "Bash,Read,Glob,Grep,WebSearch,WebFetch");
        let at = inv.args.iter().position(|a| a == "--allowedTools");
        let allowed = at.map(|i| inv.args[i + 1..].to_vec()).unwrap_or_default();
        assert!(allowed.iter().any(|t| t == "Read"));
        assert!(allowed.iter().any(|t| t == "WebFetch") && allowed.iter().any(|t| t == "WebSearch"));
        assert!(!allowed.iter().any(|t| t.contains("Write") || t.contains("Edit") || t.contains(".nk") || t == "Bash"), "{allowed:?}");
        assert!(!inv.args.iter().any(|a| a.contains("bypass")));
        // The allow-list is the last thing on the line, because it is variadic.
        assert_eq!(at.map(|i| inv.args.len() - i - 1), Some(allowed.len()));
    }

    #[test]
    fn claude_resume_passes_the_session_and_an_empty_model_means_the_default() {
        let cfg = WorkerConfig::default();
        let inv = build(&cfg, &request(Runtime::Claude, true, Some("sess-1")), "");
        assert!(has_pair(&inv.args, "--resume", "sess-1"));
        assert!(!inv.args.iter().any(|a| a == "--model"));
        // A resumed writer is confined too.
        assert!(inv.args.iter().any(|a| a == "--settings"));
    }

    #[test]
    fn a_skill_folder_adds_the_skill_tool_and_the_folder_once() {
        let cfg = WorkerConfig::default();
        let dir = Path::new("/tmp/nk-skills-1");
        let plan = Plan::default();
        let inv = invocation(&cfg, &request(Runtime::Claude, true, None), "sonnet", Some(dir), &[], &plan);
        assert_eq!(after(&inv.args, "--tools"), "Bash,Read,Edit,Write,Glob,Grep,WebSearch,WebFetch,Skill");
        assert!(has_pair(&inv.args, "--add-dir", "/tmp/nk-skills-1"));
        // A list that already has it is not given a second one.
        let cfg = WorkerConfig { claude_tools_write: vec!["Read".into(), "Skill".into()], ..WorkerConfig::default() };
        let inv = invocation(&cfg, &request(Runtime::Claude, true, None), "sonnet", Some(dir), &[], &plan);
        assert_eq!(after(&inv.args, "--tools"), "Read,Skill");
        // Read-only workers get it too, and the allow-list is still last.
        let inv = invocation(&WorkerConfig::default(), &request(Runtime::Claude, false, None), "sonnet", Some(dir), &[], &plan);
        assert_eq!(after(&inv.args, "--tools"), "Bash,Read,Glob,Grep,WebSearch,WebFetch,Skill");
        let add = inv.args.iter().position(|a| a == "--add-dir").unwrap_or(usize::MAX);
        let allowed = inv.args.iter().position(|a| a == "--allowedTools").unwrap_or(0);
        assert!(add < allowed);
        // Codex never gets a folder: its prompt already names the skills.
        let inv = invocation(&WorkerConfig::default(), &request(Runtime::Codex, true, None), "", Some(dir), &[], &plan);
        assert!(!inv.args.iter().any(|a| a == "--add-dir" || a.contains("nk-skills")));
    }

    #[test]
    fn codex_fresh_run_uses_json_events_a_read_only_sandbox_and_stdin() {
        let cfg = WorkerConfig::default();
        let inv = build(&cfg, &request(Runtime::Codex, false, None), "gpt-x");
        assert_eq!(inv.args[0], "exec");
        assert!(inv.args.contains(&"--json".to_string()));
        assert!(has_pair(&inv.args, "-C", "/work/space"));
        assert!(has_pair(&inv.args, "-m", "gpt-x"));
        assert!(has_pair(&inv.args, "-s", "read-only"));
        assert_eq!(inv.args.last().map(String::as_str), Some("-"));
        // With nothing to hide, reviewers keep the read-only sandbox whatever the writers' choice is.
        assert!(!inv.args.iter().any(|a| a.contains("default_permissions") || a == "--strict-config"), "{:?}", inv.args);
    }

    #[test]
    fn a_read_only_codex_worker_with_a_hidden_list_runs_in_a_profile_that_makes_nothing_writable() {
        let inv = build_with(&no_codex_here(), &request(Runtime::Codex, false, None), &wall_only());
        assert!(has_pair(&inv.args, "-c", "default_permissions=\"nk-worker\""), "{:?}", inv.args);
        assert!(inv.args.contains(&"--strict-config".to_string()));
        assert!(has_pair(&inv.args, "-c", "approval_policy=\"never\""));
        let table = inv.args.iter().find(|a| a.starts_with("permissions.nk-worker.filesystem=")).cloned().unwrap_or_default();
        assert_eq!(table, "permissions.nk-worker.filesystem={\":minimal\"=\"read\",\"/\"=\"read\",\"/h/.ssh\"=\"deny\",\"/h/.claude/projects\"=\"deny\"}");
        // No sandbox mode next to the profile, and the network stays at Codex's default (off).
        assert!(!inv.args.iter().any(|a| a == "-s" || a.contains("sandbox_mode") || a.contains("network.enabled")), "{:?}", inv.args);
        assert_eq!(&inv.args[inv.args.len() - 1..], ["-"]);
        // A resumed one keeps the profile too.
        let inv = build_with(&WorkerConfig::default(), &request(Runtime::Codex, false, Some("th-1")), &wall_only());
        assert!(has_pair(&inv.args, "-c", "default_permissions=\"nk-worker\""));
        assert!(!inv.args.iter().any(|a| a.contains("sandbox_mode")), "{:?}", inv.args);
        assert_eq!(&inv.args[inv.args.len() - 2..], ["th-1", "-"]);
        // The older sandboxes cannot hide files, so they keep `read-only`.
        let inv = build_with(&fallback(), &request(Runtime::Codex, false, None), &wall_only());
        assert!(has_pair(&inv.args, "-s", "read-only") && !inv.args.iter().any(|a| a.contains("default_permissions")), "{:?}", inv.args);
    }

    #[test]
    fn codex_writers_get_a_permission_profile_by_default_with_no_approvals_and_the_network_on() {
        let inv = build_with(&WorkerConfig::default(), &request(Runtime::Codex, true, None), &full_plan());
        assert!(has_pair(&inv.args, "-c", "default_permissions=\"nk-worker\""), "{:?}", inv.args);
        assert!(has_pair(&inv.args, "-c", "permissions.nk-worker.network.enabled=true"));
        assert!(has_pair(&inv.args, "-c", "approval_policy=\"never\""));
        // Unknown keys must stop the run, not be ignored (the person's own sandbox_mode would apply).
        assert!(inv.args.contains(&"--strict-config".to_string()));
        // A profile and a sandbox mode cannot both be set.
        assert!(!inv.args.iter().any(|a| a == "-s" || a.contains("sandbox_mode") || a.contains("sandbox_workspace_write") || a.contains("bypass")), "{:?}", inv.args);
        assert!(has_pair(&inv.args, "-C", "/work/space"));
        assert_eq!(inv.args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn the_codex_profile_table_lists_reads_then_writes_then_denies() {
        let inv = build_with(&no_codex_here(), &request(Runtime::Codex, true, None), &full_plan());
        let table = after(&inv.args.iter().filter(|a| a.starts_with("permissions.nk-worker.filesystem=")).fold(vec!["-c".to_string()], |mut v, a| {
            v.push(a.clone());
            v
        }), "-c");
        assert_eq!(
            table,
            "permissions.nk-worker.filesystem={\":minimal\"=\"read\",\"/\"=\"read\",\"/w\"=\"write\",\"/private/tmp\"=\"write\",\"/shared\"=\"write\",\"/h/.npm\"=\"write\",\"/h/.ssh\"=\"deny\",\"/h/.npmrc\"=\"deny\"}"
        );
    }

    #[test]
    fn a_path_named_as_both_writable_and_unreadable_is_denied_once() {
        let plan = Plan { codex_writable: vec!["/w".into(), "/h/.npm".into()], unreadable: vec!["/h/.npm".into(), "/h/.npm".into()], ..Plan::default() };
        assert_eq!(codex_filesystem(&plan, None), "{\":minimal\"=\"read\",\"/\"=\"read\",\"/w\"=\"write\",\"/h/.npm\"=\"deny\"}");
        // Nothing to name: still the reads, and no duplicate key.
        assert_eq!(codex_filesystem(&Plan::default(), None), "{\":minimal\"=\"read\",\"/\"=\"read\"}");
        let plan = Plan { codex_writable: vec!["/".into()], ..Plan::default() };
        assert_eq!(codex_filesystem(&plan, None), "{\":minimal\"=\"read\",\"/\"=\"write\"}");
        // Odd characters in a path are escaped for TOML.
        let plan = Plan { codex_writable: vec!["/a \"b\"".into()], ..Plan::default() };
        assert!(codex_filesystem(&plan, None).contains("\"/a \\\"b\\\"\"=\"write\""), "{}", codex_filesystem(&plan, None));
    }

    #[test]
    fn a_resumed_codex_writer_keeps_its_profile_and_has_no_working_directory_flag() {
        let inv = build_with(&WorkerConfig::default(), &request(Runtime::Codex, true, Some("th-1")), &full_plan());
        assert_eq!(&inv.args[..2], ["exec", "resume"]);
        assert!(has_pair(&inv.args, "-c", "default_permissions=\"nk-worker\""));
        assert!(inv.args.contains(&"--strict-config".to_string()));
        assert!(!inv.args.iter().any(|a| a == "-s" || a == "-C" || a.contains("sandbox_mode")), "{:?}", inv.args);
        assert_eq!(&inv.args[inv.args.len() - 2..], ["th-1", "-"]);
    }

    #[test]
    fn the_codex_workspace_write_fallback_is_the_old_command_line() {
        let inv = build(&fallback(), &request(Runtime::Codex, true, None), "");
        assert!(has_pair(&inv.args, "-s", "workspace-write"));
        assert!(has_pair(&inv.args, "-c", "approval_policy=\"never\""));
        assert!(has_pair(&inv.args, "-c", "sandbox_workspace_write.network_access=true"));
        assert!(!inv.args.iter().any(|a| a.contains("bypass") || a.contains("writable_roots") || a.contains("default_permissions") || a == "--strict-config"));
        assert!(!inv.args.iter().any(|a| a == "-m"));
    }

    #[test]
    fn codex_extra_writable_folders_come_from_the_config_list_in_the_fallback() {
        let cfg = WorkerConfig {
            writable_dirs: vec!["/shared/target".into(), "/with \"quote\"".into()],
            ..fallback()
        };
        let inv = build(&cfg, &request(Runtime::Codex, true, None), "");
        assert!(
            has_pair(&inv.args, "-c", "sandbox_workspace_write.writable_roots=[\"/shared/target\",\"/with \\\"quote\\\"\"]"),
            "{:?}",
            inv.args
        );
    }

    #[test]
    fn the_fallback_gets_the_tool_caches_as_extra_writable_roots_after_the_configured_ones() {
        let cfg = WorkerConfig { writable_dirs: vec!["/shared/target".into()], ..fallback() };
        let inv = build_with(&cfg, &request(Runtime::Codex, true, None), &full_plan());
        assert!(
            has_pair(&inv.args, "-c", "sandbox_workspace_write.writable_roots=[\"/shared/target\",\"/h/.npm\",\"/h/go/pkg/mod\"]"),
            "{:?}",
            inv.args
        );
        // Only caches, no configured folders: still one list.
        let inv = build_with(&fallback(), &request(Runtime::Codex, true, None), &full_plan());
        assert!(has_pair(&inv.args, "-c", "sandbox_workspace_write.writable_roots=[\"/h/.npm\",\"/h/go/pkg/mod\"]"), "{:?}", inv.args);
        // Nothing from the Claude-only or profile-only parts of the plan.
        assert!(!inv.args.iter().any(|a| a.contains(".ssh") || a.contains("refs") || a.contains("/var/T") || a.contains("/private/tmp")), "{:?}", inv.args);
        // A read-only Codex worker and an unsandboxed one carry no roots.
        let inv = build_with(&cfg, &request(Runtime::Codex, false, None), &full_plan());
        assert!(!inv.args.iter().any(|a| a.contains("writable_roots")));
        let off = WorkerConfig { codex_write_sandbox: CodexWriteSandbox::Off, ..WorkerConfig::default() };
        let inv = build_with(&off, &request(Runtime::Codex, true, None), &full_plan());
        assert!(!inv.args.iter().any(|a| a.contains("writable_roots")));
    }

    #[test]
    fn codex_write_mode_can_still_run_without_a_sandbox() {
        let cfg = WorkerConfig { codex_write_sandbox: CodexWriteSandbox::Off, ..WorkerConfig::default() };
        let inv = build_with(&cfg, &request(Runtime::Codex, true, None), &full_plan());
        assert!(inv.args.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        assert!(!inv.args.iter().any(|a| a == "-s" || a.contains("workspace_write") || a.contains("approval_policy") || a.contains("default_permissions") || a == "--strict-config"));
    }

    #[test]
    fn codex_resume_keeps_each_fallback_sandbox_through_a_config_override() {
        let cfg = fallback();
        let inv = build(&cfg, &request(Runtime::Codex, false, Some("th-1")), "");
        assert_eq!(&inv.args[..2], ["exec", "resume"]);
        assert!(has_pair(&inv.args, "-c", "sandbox_mode=\"read-only\""));
        assert!(!inv.args.iter().any(|a| a == "-s" || a == "-C"));
        assert_eq!(&inv.args[inv.args.len() - 2..], ["th-1", "-"]);
        let inv = build(&cfg, &request(Runtime::Codex, true, Some("th-1")), "");
        assert!(has_pair(&inv.args, "-c", "sandbox_mode=\"workspace-write\""));
        assert!(!inv.args.iter().any(|a| a == "-s" || a == "--add-dir"));
        assert_eq!(&inv.args[inv.args.len() - 2..], ["th-1", "-"]);
    }

    #[test]
    fn codex_gets_the_git_guard_through_its_own_environment_policy_so_it_is_not_stripped() {
        let env = vec![("GIT_CONFIG_KEY_0".to_string(), "url.x://.pushInsteadOf".to_string()), ("GIT_CONFIG_VALUE_0".to_string(), String::new())];
        let plan = Plan::default();
        let inv = invocation(&WorkerConfig::default(), &request(Runtime::Codex, true, None), "", None, &env, &plan);
        assert!(has_pair(&inv.args, "-c", "shell_environment_policy.set.GIT_CONFIG_KEY_0=\"url.x://.pushInsteadOf\""));
        assert!(has_pair(&inv.args, "-c", "shell_environment_policy.set.GIT_CONFIG_VALUE_0=\"\""));
        // Claude's line has none of this.
        let inv = invocation(&WorkerConfig::default(), &request(Runtime::Claude, true, None), "", None, &env, &plan);
        assert!(!inv.args.iter().any(|a| a.contains("shell_environment_policy")));
    }

    #[test]
    fn toml_strings_escape_what_toml_requires() {
        assert_eq!(toml_string("a\\b\"c\nd"), "\"a\\\\b\\\"c\\nd\"");
        assert_eq!(toml_string(""), "\"\"");
    }
}
