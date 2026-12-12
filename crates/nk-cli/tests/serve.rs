//! End-to-end tests for `nk serve` and `nk serve check`. The loop runs for real: the real
//! `nk-serve` loop, the real planner (`nk-plan` through the worker) and a real engine for the
//! mission, against a fake `nika` program (which records every call and answers from files)
//! and a fake `claude`. Nothing reaches a real Nanika server or a real agent.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Kept, World, fakes, git, interrupt, wait_for_exit};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

const MEMBERS: &str = r#"[{"id":"mem_joan","username":"joan","owner_id":null},{"id":"mem_nk","username":"nk","owner_id":"mem_joan"}]"#;

/// One call the fake `nika` recorded.
#[derive(Clone, Debug)]
struct Call {
    args: Vec<String>,
    env: String,
}

impl Call {
    fn verb(&self) -> &str {
        self.args.first().map_or("", String::as_str)
    }
}

impl World {
    fn nika_dir(&self) -> PathBuf {
        self.path().join("crew-fake")
    }

    /// Sets up the fake Nanika: its members and channels, and nothing else.
    fn nika(&self) {
        fs::create_dir_all(self.nika_dir()).unwrap();
        self.write("crew-fake/members.json", MEMBERS);
        self.write("crew-fake/channels.json", r##"[{"channel":{"id":"chan_1","name":"runs"},"unread":0}]"##);
    }

    /// One task in the fake Nanika, made by joan in #runs, and the answer waiting for the question.
    fn task(&self, request: &str, answers: &str) {
        let task = serde_json::json!([{
            "id": "task_1", "channel_id": "chan_1", "thread_root": "msg_root", "source_message_id": "msg_root",
            "requested_by": "mem_joan", "assignee": "mem_nk", "title": "Create the file", "request": request,
            "state": "created", "created_at": 1, "updated_at": 1, "result": null
        }]);
        self.write("crew-fake/tasks.json", &task.to_string());
        self.write("crew-fake/answers", answers);
    }

    /// Writes a settings file; `extra` is more JSON members, like `"budget": 5,`.
    fn settings(&self, extra: &str) -> PathBuf {
        let json = format!(
            r##"{{ "agent": "nk", "crew_program": "{}", "server": "http://crew.test", "token": "tok-agent",
                   "allow": ["joan"], "channels": {{"#runs": "{}"}}, {extra} "poll_seconds": 1,
                   "state_file": "{}" }}"##,
            fakes().path("crew-serve").display(),
            self.repo().display(),
            self.path().join("serve-state.json").display()
        );
        self.write("serve.json", &json)
    }

    fn calls(&self) -> Vec<Call> {
        let raw = fs::read_to_string(self.nika_dir().join("calls.log")).unwrap_or_default();
        raw.split('\x1e')
            .filter(|r| !r.is_empty())
            .map(|record| {
                let mut parts: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                let env = parts.pop().unwrap_or_default();
                Call { args: parts, env }
            })
            .collect()
    }

    fn sends(&self) -> Vec<String> {
        self.calls().iter().filter(|c| c.verb() == "send").map(|c| c.args[2].clone()).collect()
    }

    fn nika_was_called(&self) -> bool {
        !self.calls().is_empty()
    }
}

fn closed_and_idle(calls: &[Call]) -> bool {
    let closes = |c: &Call| c.verb() == "task" && c.args.iter().any(|a| a == "done" || a == "error" || a == "cancelled");
    calls.iter().position(closes).is_some_and(|i| calls[i..].iter().any(|c| c.verb() == "state" && c.args.iter().any(|a| a == "idle")))
}

// ------------------------------------------------------------------------- the loop

#[test]
fn nk_serve_plans_asks_runs_and_closes_a_task_and_stops_cleanly_on_ctrl_c() {
    let world = World::new();
    world.nika();
    world.task("Create built.txt", "run\n");
    // `"deliver": "never"`: this test is about the loop from task to closed task; what happens
    // to the change afterwards is `nk-serve`'s own tests.
    let config = world.settings(r#""budget": 5, "deliver": "never","#);
    let stderr_file = world.path().join("serve-stderr.txt");

    let mut child = Kept(
        world
            .command("claude-all", &[])
            .args(["serve", "--config", config.to_str().unwrap()])
            .stderr(fs::File::create(&stderr_file).unwrap())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while !closed_and_idle(&world.calls()) {
        assert!(started.elapsed() < Duration::from_secs(90), "the task was never closed; stderr:\n{}", fs::read_to_string(&stderr_file).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(100));
    }
    interrupt(&child);
    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    let log = fs::read_to_string(&stderr_file).unwrap_or_default();
    assert_eq!(status.code(), Some(0), "a Ctrl-C is a clean stop; stderr:\n{log}");

    // The plan was posted in the task's thread, then a question, then the run and its close.
    let sends = world.sends();
    assert!(sends[0].contains("```") && sends[0].contains("PHASE: build | OBJECTIVE: Create built.txt in the repo root"), "{}", sends[0]);
    let calls = world.calls();
    let asks: Vec<&Call> = calls.iter().filter(|c| c.verb() == "ask").collect();
    assert_eq!(asks.len(), 1, "one approval question");
    // The fake planner gives its plan no title, so the mission file's name stands in for it.
    assert_eq!(asks[0].args[1], "Run the plan for \"mission\"?");
    assert!(sends.iter().any(|s| s.starts_with("Run started:")), "{sends:?}");

    // The end of the run is said once, by the loop's closing message, not twice.
    let accepted: Vec<&String> = sends.iter().filter(|s| s.starts_with("Run accepted.")).collect();
    assert_eq!(accepted.len(), 1, "the Nanika link's own end-of-run line must not repeat the closing message: {sends:?}");
    assert!(accepted[0].contains("Branch: nk/run_") && accepted[0].contains("git -C"), "{}", accepted[0]);
    assert!(calls.iter().any(|c| c.verb() == "task" && c.args.iter().any(|a| a == "done")), "the task is closed as done");
    assert!(calls.iter().all(|c| c.env == "ENV=http://crew.test|tok-agent|http://crew.test|tok-agent"), "the server and token reach every call, as both pairs of variables: {calls:#?}");

    // A real run happened: one run log, accepted, and its branch is in the repo.
    let ids = world.run_ids();
    assert_eq!(ids.len(), 1, "{ids:?}");
    let status = world.nk(&["status", &ids[0]]);
    assert!(status.stdout.contains("finished, accepted"), "{}", status.stdout);
    assert!(git(&world.repo(), &["branch", "--list", "nk/*"]).contains("nk/run_"));

    assert!(log.contains("serve: settings from") && log.contains("serve: serving tasks for @nk"), "{log}");
    assert!(!log.contains("tok-agent"), "the token must never be logged:\n{log}");
}

#[test]
fn nk_serve_stopping_before_any_task_exits_0() {
    let world = World::new();
    world.nika();
    world.write("crew-fake/tasks.json", "[]");
    let config = world.settings("");
    let mut child = Kept(world.command("claude-all", &[]).args(["serve", "--config", config.to_str().unwrap()]).stderr(Stdio::null()).spawn().unwrap());
    let started = Instant::now();
    while world.calls().len() < 2 {
        assert!(started.elapsed() < Duration::from_secs(30), "the loop never polled");
        std::thread::sleep(Duration::from_millis(50));
    }
    interrupt(&child);
    assert_eq!(wait_for_exit(&mut child, Duration::from_secs(30)).code(), Some(0));
    assert!(world.run_ids().is_empty(), "nothing was run");
}

#[test]
fn nk_serve_with_wrong_settings_exits_2_and_never_touches_nika() {
    let world = World::new();
    world.nika();
    let config = world.write("serve.json", r#"{"agent": "", "runtime": "gpt"}"#);
    let ran = world.nk(&["serve", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("have problems") && ran.stderr.contains("\"agent\" is missing") && ran.stderr.contains("\"runtime\" must be"), "{}", ran.stderr);
    assert!(!world.nika_was_called());
}

// ----------------------------------------------------------------------- serve check

#[test]
fn serve_check_reads_the_settings_and_proves_it_can_reach_nika_without_starting_anything() {
    let world = World::new();
    world.nika();
    let config = world.settings(r#""budget": 2.5, "runtime": "claude","#);
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    for expected in [
        "settings: ok (",
        "agent:        @nk",
        "server:       http://crew.test",
        "token:        the token in the settings file",
        "who may ask:  @joan",
        "channel:      #runs -> ",
        "budget:       $2.50 per mission",
        "runtime:      claude",
        "stop from Nanika: asked every 3 s",
        // The same one answer says the hold; this fake nika prints no hold, so it is an older one.
        "hold: this nika, or its server, does not report the hold: it is older than the hold, so this loop has no gate of its own",
        "nothing saved yet",
        "reached Nanika as @nk (member mem_nk, owned by @joan)",
    ] {
        assert!(ran.stdout.contains(expected), "missing `{expected}` in:\n{}", ran.stdout);
    }
    assert!(!ran.stdout.contains("tok-agent") && !ran.stderr.contains("tok-agent"), "the token must not be printed");

    // The check also asks once whether this `nika` knows `run control` (the row about a
    // stop from Nanika); nothing else is run.
    let calls = world.calls();
    assert_eq!(calls.iter().map(Call::verb).collect::<Vec<_>>(), ["run", "help", "members"], "one question about stopping, one about what `ask` takes (asked after a stop), and `nika members`");
    assert_eq!(calls[0].args, ["run", "control", "--json"]);
    assert_eq!(calls[2].env, "ENV=http://crew.test|tok-agent|http://crew.test|tok-agent", "it was run as the agent");
    assert!(!world.path().join("serve-state.json").exists(), "no state file is made by a check");
    assert!(world.run_ids().is_empty());
}

#[test]
fn serve_check_says_when_a_stop_from_nika_is_off_and_does_not_ask_nika_about_it() {
    let world = World::new();
    world.nika();
    let config = world.settings(r#""control_poll_seconds": 0,"#);
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("stop from Nanika: off"), "{}", ran.stdout);
    assert_eq!(world.calls().iter().map(Call::verb).collect::<Vec<_>>(), ["help", "members"], "a loop that does not ask about stops is not probed for them (only for what `ask` takes)");
}

#[test]
fn serve_check_names_the_key_the_program_was_read_from() {
    let world = World::new();
    world.nika();
    let program = fakes().path("crew-serve");
    let program = program.display();
    for (settings, says) in [
        (format!(r#"{{"agent": "nk", "nika_program": "{program}"}}"#), "(the \"nika_program\" setting)"),
        (format!(r#"{{"agent": "nk", "crew_program": "{program}"}}"#), "(the old \"crew_program\" setting: rename it to \"nika_program\")"),
        (format!(r#"{{"agent": "nk", "crew_program": "/no/such/old", "nika_program": "{program}"}}"#), "(the \"nika_program\" setting)"),
    ] {
        let config = world.write("serve.json", &settings);
        let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
        assert_eq!(ran.code, 0, "{settings}: {}", ran.stderr);
        assert!(ran.stdout.contains(&format!("nika program: {program} {says}")), "{settings}: missing `{says}` in:\n{}", ran.stdout);
    }
}

#[test]
fn serve_check_says_when_this_nika_has_no_run_control() {
    let world = World::new();
    world.nika();
    // A `nika` that ends the way one does when its server is older: exit status 4 and one sentence.
    // (The token is a realistic one: a launcher masks the token wherever it appears in what it says.)
    let old = world.write(
        "crew-old",
        "#!/bin/sh\ncase \"$2\" in control) echo 'crew: this server does not know \"run control\": it is older than this nika, so it cannot do that yet' >&2; exit 4 ;; esac\ncat \"$CREW_FAKE_DIR/members.json\"\n",
    );
    fs::set_permissions(&old, fs::Permissions::from_mode(0o755)).unwrap();
    let config = world.write("serve.json", &format!(r#"{{"agent": "nk", "crew_program": "{}", "token": "tok-agent-secret"}}"#, old.display()));
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("stop from Nanika: not available (this nika has no \"run control\")"), "{}", ran.stdout);
    assert!(ran.stdout.contains("hold: this nika has no \"run control\", so the hold cannot be read and this loop has no gate of its own"), "{}", ran.stdout);
}

#[test]
fn serve_check_says_whether_questions_name_their_run_by_what_the_nikas_help_says() {
    for (help, expected) in [
        ("Agents: state, ask (--options and/or --text, --run), run create", "questions name their run"),
        ("Agents: state, ask (--options and/or --text), run create", "this nika does not take --run: questions do not name their run"),
    ] {
        let world = World::new();
        world.nika();
        let script = world.write("crew-help", &format!("#!/bin/sh\ncase \"$1\" in help) echo '{help}'; exit 0 ;; esac\ncat \"$CREW_FAKE_DIR/members.json\"\n"));
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let config = world.write("serve.json", &format!(r#"{{"agent": "nk", "crew_program": "{}", "token": "tok-agent-secret"}}"#, script.display()));
        let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(ran.stdout.contains(&format!("questions:    {expected}")), "missing `{expected}` in:\n{}", ran.stdout);
    }
}

#[test]
fn serve_check_says_what_the_server_says_about_the_hold_and_what_the_state_file_saved() {
    let world = World::new();
    world.nika();
    // A nika that reports the hold: held by @joan, change 3, one run let carry on.
    let reports = world.write(
        "crew-hold",
        "#!/bin/sh\ncase \"$2\" in control) echo '{\"stops\":[],\"hold\":{\"seq\":3,\"on\":true,\"by\":\"mem_joan\",\"by_username\":\"joan\",\"at\":5,\"carry_on\":[\"run_a\"]}}'; exit 0 ;; esac\ncat \"$CREW_FAKE_DIR/members.json\"\n",
    );
    fs::set_permissions(&reports, fs::Permissions::from_mode(0o755)).unwrap();
    let state = world.path().join("serve-state.json");
    fs::write(&state, r#"{"tasks":{},"hold":{"seq":2,"on":false,"read_at":50520000},"runner":"nk-abc"}"#).unwrap();
    let config = world.write("serve.json", &format!(r#"{{"agent": "nk", "crew_program": "{}", "token": "tok-agent-secret", "state_file": "{}"}}"#, reports.display(), state.display()));
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let expected = "hold: the server says managed work is held by @joan (change 3, 1 run(s) let carry on); this nika reports the hold; saved: change 2, not held, read 14:02 UTC";
    assert!(ran.stdout.contains(expected), "missing `{expected}` in:\n{}", ran.stdout);
    assert_eq!(fs::read_to_string(&state).unwrap(), r#"{"tasks":{},"hold":{"seq":2,"on":false,"read_at":50520000},"runner":"nk-abc"}"#, "a check changes nothing in the state file");
}

#[test]
fn serve_check_says_when_the_agent_is_not_a_member_of_that_nika() {
    let world = World::new();
    world.nika();
    let config = world.write(
        "serve.json",
        &format!(r#"{{"agent": "ghost", "crew_program": "{}", "token": "t"}}"#, fakes().path("crew-serve").display()),
    );
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert!(ran.stdout.contains("settings: ok"), "{}", ran.stdout);
    assert!(ran.stderr.contains("no member named @ghost") && ran.stderr.contains("the members are @joan, @nk"), "{}", ran.stderr);
}

#[test]
fn serve_check_says_when_the_nika_program_cannot_be_run() {
    let world = World::new();
    let config = world.write("serve.json", r#"{"agent": "nk", "crew_program": "/no/such/crew"}"#);
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert!(ran.stderr.contains("could not run `/no/such/crew members`"), "{}", ran.stderr);
}

#[test]
fn serve_check_lists_every_settings_problem_in_plain_words_before_it_tries_nika() {
    let world = World::new();
    world.nika();
    let token = world.write("crew.token", "secret\n");
    fs::set_permissions(&token, fs::Permissions::from_mode(0o644)).unwrap();
    let config = world.write(
        "serve.json",
        &format!(
            r##"{{"agent": "nk", "token_file": "{}", "runtime": "gpt", "channels": {{"#runs": "/no/such/repo"}}, "budget": 0}}"##,
            token.display()
        ),
    );
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("have problems:"), "{}", ran.stderr);
    assert!(ran.stderr.contains("can be read by other people (permissions 644)") && ran.stderr.contains(&format!("chmod 600 {}", token.display())), "{}", ran.stderr);
    assert!(ran.stderr.contains("\"runtime\" must be \"claude\" or \"codex\", not \"gpt\""), "{}", ran.stderr);
    assert!(ran.stderr.contains("channel #runs") && ran.stderr.contains("/no/such/repo"), "{}", ran.stderr);
    assert!(ran.stderr.contains("\"budget\" is not a positive amount of dollars"), "{}", ran.stderr);
    assert!(ran.stdout.is_empty(), "nothing is printed as ok: {}", ran.stdout);
    assert!(!world.nika_was_called(), "Nanika is not tried while the settings are wrong");
}

#[test]
fn a_token_file_only_the_owner_can_read_is_accepted_and_its_text_is_used() {
    let world = World::new();
    world.nika();
    let token = world.write("crew.token", "  file-token\n");
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    let config = world.write(
        "serve.json",
        &format!(r#"{{"agent": "nk", "crew_program": "{}", "token_file": "{}"}}"#, fakes().path("crew-serve").display(), token.display()),
    );
    let ran = world.nk(&["serve", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("token:        the token file ") && !ran.stdout.contains("file-token"), "{}", ran.stdout);
    assert_eq!(world.calls()[0].env, "ENV=unset|file-token|unset|file-token", "the trimmed file text is the token, and no server was set");
}

#[test]
fn the_settings_file_comes_from_the_flag_then_the_variable_then_the_default_place() {
    let world = World::new();
    world.nika();
    let good = |agent: &str| format!(r#"{{"agent": "{agent}", "crew_program": "{}"}}"#, fakes().path("crew-serve").display());
    world.write(".alluka/engine/serve.json", &good("nk"));
    let default = world.nk(&["serve", "check"]);
    assert_eq!(default.code, 0, "the default place under HOME: {}", default.stderr);

    let by_env_file = world.write("env-serve.json", &good("joan"));
    let by_env = world.nk_env("claude-all", &[("NK_SERVE_CONFIG", by_env_file.to_str().unwrap())], &["serve", "check"]);
    assert!(by_env.stdout.contains("agent:        @joan"), "NK_SERVE_CONFIG: {}", by_env.stdout);

    let flag_file = world.write("flag-serve.json", &good("nk"));
    let by_flag = world.nk_env("claude-all", &[("NK_SERVE_CONFIG", by_env_file.to_str().unwrap())], &["serve", "check", "--config", flag_file.to_str().unwrap()]);
    assert!(by_flag.stdout.contains("agent:        @nk"), "--config beats the variable: {}", by_flag.stdout);

    let missing = world.nk(&["serve", "check", "--config", world.path().join("nope.json").to_str().unwrap()]);
    assert_eq!(missing.code, 2);
    assert!(missing.stderr.contains("cannot be read") && missing.stderr.contains("nope.json"), "{}", missing.stderr);
}

// ------------------------------------------------------------- a restart carries on

/// A fake `claude` that plans, and does the work only once `<world>/go` exists: until then
/// the worker hangs, as a long attempt would.
fn hanging_claude(world: &World) -> PathBuf {
    let script = format!(
        r##"#!/bin/sh
printf '%s\n' '{{"type":"system","subtype":"init","claude_code_version":"2.1.322"}}'
prompt=$(cat)
case "$prompt" in
  *"PHASE: build | OBJECTIVE:"*)
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"Here is the plan.\n```\nPHASE: build | OBJECTIVE: Create built.txt in the repo root | CHECK: test -f built.txt\n```","total_cost_usd":0.03,"usage":{{"input_tokens":2,"output_tokens":3}}}}'
    ;;
  *)
    if [ -f "{go}" ]; then
      echo "built by the fake" > built.txt
      printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.01,"usage":{{"input_tokens":5,"output_tokens":6}}}}'
    else
      sleep 120
    fi
    ;;
esac
"##,
        go = world.path().join("go").display()
    );
    let path = world.write("claude-hanging", &script);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn terminate(child: &std::process::Child) {
    let status = std::process::Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap();
    assert!(status.success());
}

/// The text of the one run's log, once there is one.
fn run_log(world: &World) -> String {
    let ids = world.run_ids();
    ids.first().and_then(|id| fs::read_to_string(world.runs().join(id).join("events.jsonl")).ok()).unwrap_or_default()
}

fn serve_hanging(world: &World, claude: &PathBuf, config: &std::path::Path, stderr_file: &std::path::Path) -> Kept {
    Kept(
        world
            .command("claude-all", &[])
            .env("NK_CLAUDE_BIN", claude)
            .args(["serve", "--config", config.to_str().unwrap()])
            .stderr(fs::File::create(stderr_file).unwrap())
            .spawn()
            .unwrap(),
    )
}

fn wait_until(what: &str, stderr_file: &std::path::Path, limit: Duration, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < limit, "{what}; stderr:\n{}", fs::read_to_string(stderr_file).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_run_stopped_by_sigterm_is_left_resumable_and_the_next_start_carries_it_on_without_rerunning_anything() {
    let world = World::new();
    world.nika();
    world.task("Create built.txt", "run\n");
    let claude = hanging_claude(&world);
    let config = world.settings(r#""deliver": "never","#);
    let first_stderr = world.path().join("first-stderr.txt");

    // First start: the worker hangs; SIGTERM arrives while the run is going.
    let mut child = serve_hanging(&world, &claude, &config, &first_stderr);
    wait_until("the worker never started", &first_stderr, Duration::from_secs(90), || run_log(&world).contains("\"type\":\"attempt_started\""));
    let told = Instant::now();
    terminate(&child);
    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    assert!(told.elapsed() < Duration::from_secs(10), "the loop stops within ten seconds: {:?}", told.elapsed());
    let first_log = fs::read_to_string(&first_stderr).unwrap_or_default();
    assert_eq!(status.code(), Some(0), "a gentle stop is a clean stop; stderr:\n{first_log}");
    assert!(first_log.contains("serve: stopping; 1 task(s) will carry on at the next start"), "{first_log}");

    // It left the run open and its workspace in place, and said nothing in the thread.
    let log = run_log(&world);
    assert!(!log.contains("\"type\":\"run_finished\""), "the run must not be finished in its log:\n{log}");
    assert!(world.run_ids().len() == 1);
    let worktrees: Vec<_> = fs::read_dir(world.path().join("worktrees")).unwrap().collect();
    assert_eq!(worktrees.len(), 1, "the workspace folder is kept");
    let sends = world.sends();
    assert!(!sends.iter().any(|s| s.contains("stopped") || s.contains("Run cancelled") || s.contains("restarted")), "{sends:?}");
    assert!(!world.calls().iter().any(|c| c.verb() == "task" && c.args.iter().any(|a| a == "done" || a == "error" || a == "cancelled")), "the task is not closed");
    let run_id = world.run_ids()[0].clone();
    let said_before = sends.len();

    // Second start: the task is `working` in Nanika, as the first start left it, and the worker
    // can now finish.
    world.write("go", "");
    world.write(
        "crew-fake/tasks.json",
        &fs::read_to_string(world.nika_dir().join("tasks.json")).unwrap().replace("\"state\":\"created\"", "\"state\":\"working\""),
    );
    let second_stderr = world.path().join("second-stderr.txt");
    let mut again = serve_hanging(&world, &claude, &config, &second_stderr);
    wait_until("the task was never closed after the restart", &second_stderr, Duration::from_secs(90), || closed_and_idle(&world.calls()));
    interrupt(&again);
    let status = wait_for_exit(&mut again, Duration::from_secs(30));
    let second_log = fs::read_to_string(&second_stderr).unwrap_or_default();
    assert_eq!(status.code(), Some(0), "{second_log}");
    assert!(second_log.contains("serve: stopping; 0 task(s) will carry on at the next start"), "{second_log}");

    let sends = world.sends();
    assert_eq!(sends[said_before], format!("I was restarted and am carrying on with run {run_id} from phase build."), "{sends:#?}");
    assert_eq!(sends.iter().filter(|s| s.starts_with("The plan for \"mission\": 1 step.")).count(), 1, "the plan was said once: {sends:#?}");
    assert!(sends.iter().any(|s| s.starts_with("Run accepted.")), "{sends:#?}");
    assert_eq!(world.calls().iter().filter(|c| c.verb() == "ask").count(), 1, "nobody was asked about the plan again");
    assert_eq!(world.run_ids(), std::slice::from_ref(&run_id), "no second run was made");
    let status = world.nk(&["status", &run_id]);
    assert!(status.stdout.contains("finished, accepted"), "{}", status.stdout);
    assert!(world.runs().join(&run_id).join("nika.json").is_file(), "a served run that uploads leaves the marker");
    assert!(git(&world.repo(), &["branch", "--list", "nk/*"]).contains("nk/run_"));
}

#[test]
fn a_second_signal_ends_the_program_at_once_with_130() {
    let world = World::new();
    world.nika();
    world.task("Create built.txt", "run\n");
    let claude = hanging_claude(&world);
    let config = world.settings(r#""deliver": "never","#);
    let stderr_file = world.path().join("stderr.txt");
    let mut child = serve_hanging(&world, &claude, &config, &stderr_file);
    wait_until("the worker never started", &stderr_file, Duration::from_secs(90), || run_log(&world).contains("\"type\":\"attempt_started\""));
    terminate(&child);
    terminate(&child);
    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    assert_eq!(status.code(), Some(130), "{}", fs::read_to_string(&stderr_file).unwrap_or_default());
}

#[test]
fn a_served_run_that_uploads_leaves_the_marker_and_one_that_does_not_upload_leaves_none() {
    for (upload, expected) in [(true, true), (false, false)] {
        let world = World::new();
        world.nika();
        world.task("Create built.txt", "run\n");
        world.write("go", "");
        let claude = hanging_claude(&world);
        let config = world.settings(&format!(r#""deliver": "never", "upload": {upload},"#));
        let stderr_file = world.path().join("stderr.txt");
        let mut child = serve_hanging(&world, &claude, &config, &stderr_file);
        wait_until("the task was never closed", &stderr_file, Duration::from_secs(90), || closed_and_idle(&world.calls()));
        interrupt(&child);
        wait_for_exit(&mut child, Duration::from_secs(30));
        let run_id = world.run_ids()[0].clone();
        assert_eq!(world.runs().join(&run_id).join("nika.json").is_file(), expected, "upload = {upload}");
    }
}

#[test]
fn the_agents_screen_is_updated_through_nika_screen_put_while_a_task_runs() {
    let world = World::new();
    world.nika();
    world.task("Create built.txt", "run\n");
    world.write("go", "");
    let claude = hanging_claude(&world);
    let config = world.settings(r#""deliver": "never","#);
    let stderr_file = world.path().join("stderr.txt");
    let mut child = serve_hanging(&world, &claude, &config, &stderr_file);
    wait_until("the task was never closed", &stderr_file, Duration::from_secs(90), || closed_and_idle(&world.calls()));
    interrupt(&child);
    wait_for_exit(&mut child, Duration::from_secs(30));
    let screens: Vec<Call> = world.calls().into_iter().filter(|c| c.verb() == "screen").collect();
    assert!(!screens.is_empty(), "the screen was updated at least once");
    // The fake records a call with several writes, and the screen is updated from its own thread
    // while the loop calls `nika` too, so a record can be interleaved with another: one clean
    // record is what is asked for.
    assert!(screens.iter().any(|c| c.args == ["screen", "put"] && c.env == "ENV=http://crew.test|tok-agent|http://crew.test|tok-agent"), "{screens:?}");
}
