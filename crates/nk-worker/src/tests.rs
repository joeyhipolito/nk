    use super::*;
    use nk_core::{Event, EventKind, FaultKind, Level, PhaseId, RunId, Worker};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// A sink that keeps every event, optionally failing after a number of them.
    #[derive(Default)]
    struct Collect {
        events: Mutex<Vec<EventKind>>,
        fail_after: Option<usize>,
    }

    impl Collect {
        /// What the stream said. The two `ProcessStarted` marks of an attempt are not part of
        /// it (`after_tests.rs` tests them).
        fn kinds(&self) -> Vec<EventKind> {
            let all = self.events.lock().map(|e| e.clone()).unwrap_or_default();
            all.into_iter().filter(|kind| !matches!(kind, EventKind::ProcessStarted { .. })).collect()
        }
    }

    impl EventSink for Collect {
        fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
            let mut events = self.events.lock().map_err(|_| Fault::internal("poisoned"))?;
            if self.fail_after == Some(events.len()) {
                return Err(Fault::io("disk full"));
            }
            events.push(kind.clone());
            Ok(Event {
                seq: events.len() as u64,
                at_ms: 0,
                run: RunId::from("run_test"),
                phase: phase.cloned(),
                attempt,
                kind,
            })
        }
    }

    /// Writes an executable shell script and returns its path.
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap_or_else(|e| panic!("{e}"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
        path
    }

    fn request(runtime: Runtime, dir: &Path, timeout: Duration) -> WorkRequest {
        WorkRequest {
            run: RunId::from("run_test"),
            phase: PhaseId::from("build"),
            attempt: 1,
            workdir: dir.to_path_buf(),
            prompt: "please build it".into(),
            runtime,
            model: String::new(),
            tier: Tier::Work,
            timeout,
            may_write: true,
            resume_session: None,
            skills: Vec::new(),
        }
    }

    /// The config the lifecycle tests use. They test streams, timeouts, cancel, cost and the
    /// push guard with fake programs that print no Claude `init` line, so Claude's sandbox
    /// (which demands that line, see `confine.rs`) is off here, and nothing host-specific is
    /// looked up. The confined behaviour is tested in `sandbox_tests.rs`, `command.rs`,
    /// `caches.rs`, `confine.rs` and `report.rs`.
    fn quiet() -> WorkerConfig {
        WorkerConfig {
            claude_write_sandbox: ClaudeWriteSandbox::Off,
            discover_tool_caches: false,
            unreadable_paths: Vec::new(),
            ..WorkerConfig::default()
        }
    }

    fn worker(claude: &Path, codex: &Path) -> ProcessWorker {
        ProcessWorker::new(WorkerConfig {
            claude_program: claude.to_path_buf(),
            codex_program: codex.to_path_buf(),
            ..quiet()
        })
    }

    /// Runs a fake `claude` whose body is `body` and returns its result and events.
    fn run_claude(body: &str, timeout: Duration) -> (Outcome<AttemptResult>, Vec<EventKind>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let claude = script(dir.path(), "claude", body);
        let sink = Collect::default();
        let w = worker(&claude, Path::new("/nonexistent/codex"));
        let result = w.run(&request(Runtime::Claude, dir.path(), timeout), &sink, &CancelToken::new());
        (result, sink.kinds(), dir)
    }

    fn alive(pid: &str) -> bool {
        Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
    }

    fn wait_until_gone(pid: &str) -> bool {
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if !alive(pid) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Waits for a fake program to write its child's pid, so a test never acts before the
    /// fake has started that child (a loaded machine can be slow to start a script).
    fn wait_for_pid(pidfile: &Path) -> String {
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            let pid = fs::read_to_string(pidfile).unwrap_or_default();
            if !pid.trim().is_empty() {
                return pid.trim().to_string();
            }
            thread::sleep(Duration::from_millis(20));
        }
        String::new()
    }

    const CLAUDE_SUCCESS: &str = r#"cat > "$0.stdin"
printf '%s\n' "$@" > "$0.args"
cat <<'EOF'
{"type":"system","subtype":"init","session_id":"sess-42","model":"claude-sonnet-5-5"}
{"type":"assistant","message":{"content":[{"type":"text","text":"Looking at the code."},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"src/lib.rs"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"fn main() {}\nsecret file body"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"Finished."}]}}
{"type":"result","subtype":"success","is_error":false,"result":"Finished the build.","session_id":"sess-42","total_cost_usd":0.5,"usage":{"input_tokens":11,"output_tokens":22,"cache_read_input_tokens":33,"cache_creation_input_tokens":44}}
EOF"#;

    #[test]
    fn clean_claude_success_completes_with_events_session_usage_and_cost() {
        let (result, events, dir) = run_claude(CLAUDE_SUCCESS, Duration::from_secs(20));
        let result = result.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        assert_eq!(result.session.as_deref(), Some("sess-42"));
        assert_eq!(result.final_text, "Finished the build.");
        assert_eq!(result.usage.provider, "anthropic");
        assert_eq!(result.usage.model, "claude-sonnet-5-5");
        assert_eq!(result.usage.cost_usd, Some(0.5));
        assert_eq!((result.usage.input_tokens, result.usage.output_tokens), (11, 22));
        assert_eq!(
            events,
            vec![
                EventKind::WorkerText { text: "Looking at the code.".into() },
                EventKind::ToolCall { call_id: "t1".into(), tool: "Read".into(), summary: "src/lib.rs".into() },
                EventKind::ToolResult { call_id: "t1".into(), ok: true, summary: "ok, 2 lines".into() },
                EventKind::WorkerText { text: "Finished.".into() },
            ]
        );
        let all = format!("{events:?}");
        assert!(!all.contains("secret file body"));
        // The prompt arrived on stdin, and the request's model default for the tier was used.
        let stdin = fs::read_to_string(dir.path().join("claude.stdin")).unwrap_or_default();
        // A writer's prompt is followed by the standing rule about heavy commands.
        assert_eq!(stdin, format!("please build it\n\n{}", crate::HEAVY_COMMAND_RULE));
        let args = fs::read_to_string(dir.path().join("claude.args")).unwrap_or_default();
        assert!(args.contains("--model\nsonnet\n"), "{args}");
    }

    #[test]
    fn a_crash_mid_stream_is_crashed_with_the_exit_code_and_stderr() {
        let body = r#"cat > /dev/null
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"starting"}]}}'
echo 'fatal: something broke' >&2
exit 3"#;
        let (result, events, _dir) = run_claude(body, Duration::from_secs(20));
        match result.map(|r| r.exit) {
            Ok(WorkerExit::Crashed { exit_code, detail }) => {
                assert_eq!(exit_code, Some(3));
                assert!(detail.contains("without a final result"), "{detail}");
                assert!(detail.contains("fatal: something broke"), "{detail}");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(events, vec![EventKind::WorkerText { text: "starting".into() }]);
    }

    #[test]
    fn a_non_zero_exit_after_a_success_message_is_still_a_crash() {
        let body = r#"cat > /dev/null
echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'
exit 2"#;
        let (result, _, _dir) = run_claude(body, Duration::from_secs(20));
        match result.map(|r| r.exit) {
            Ok(WorkerExit::Crashed { exit_code: Some(2), detail }) => assert!(detail.contains("reported success"), "{detail}"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn exit_zero_without_a_final_result_is_a_crash_not_a_success() {
        let (result, _, _dir) = run_claude("cat > /dev/null\necho '{\"type\":\"system\",\"subtype\":\"init\"}'", Duration::from_secs(20));
        assert!(matches!(result.map(|r| r.exit), Ok(WorkerExit::Crashed { exit_code: Some(0), .. })));
    }

    #[test]
    fn an_error_result_is_a_crash_carrying_the_reason() {
        let body = r#"cat > /dev/null
echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["API overloaded"]}'
exit 1"#;
        let (result, _, _dir) = run_claude(body, Duration::from_secs(20));
        match result.map(|r| r.exit) {
            Ok(WorkerExit::Crashed { detail, .. }) => assert!(detail.contains("API overloaded"), "{detail}"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_missing_cost_stays_none() {
        let body = r#"cat > /dev/null
echo '{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":5,"output_tokens":6}}'"#;
        let (result, _, _dir) = run_claude(body, Duration::from_secs(20));
        let result = result.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        assert_eq!(result.usage.cost_usd, None);
        assert_eq!(result.usage.input_tokens, 5);
    }

    #[test]
    fn malformed_lines_are_skipped_with_a_note_and_the_run_still_completes() {
        let body = r#"cat > /dev/null
echo 'this is not json'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}'
echo '{broken'
echo '{"type":"result","subtype":"success","is_error":false,"result":"fine"}'"#;
        let (result, events, _dir) = run_claude(body, Duration::from_secs(20));
        assert_eq!(result.map(|r| r.exit), Ok(WorkerExit::Completed));
        let notes = events.iter().filter(|e| matches!(e, EventKind::Note { level: Level::Warn, .. })).count();
        assert_eq!(notes, 2);
        assert!(events.contains(&EventKind::WorkerText { text: "hi".into() }));
    }

    #[test]
    fn a_hang_times_out_and_the_whole_process_group_is_killed() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let pidfile = dir.path().join("child.pid");
        let body = format!(
            "cat > /dev/null\nsleep 300 &\necho $! > '{}'\necho '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"working\"}}]}}}}'\nwait",
            pidfile.display()
        );
        let claude = script(dir.path(), "claude", &body);
        let sink = Collect::default();
        let started = Instant::now();
        let result = worker(&claude, Path::new("/nonexistent"))
            .run(&request(Runtime::Claude, dir.path(), Duration::from_secs(4)), &sink, &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(15));
        assert_eq!(sink.kinds(), vec![EventKind::WorkerText { text: "working".into() }]);
        let pid = wait_for_pid(&pidfile);
        assert!(!pid.is_empty(), "the fake never started its child");
        assert!(wait_until_gone(&pid), "grandchild {pid} is still running");
    }

    #[test]
    fn cancel_stops_a_running_worker_and_leaves_no_orphans() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let pidfile = dir.path().join("child.pid");
        let body = format!("cat > /dev/null\nsleep 300 &\necho $! > '{}'\nwait", pidfile.display());
        let claude = script(dir.path(), "claude", &body);
        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        let watched = pidfile.clone();
        // Cancel only once the fake has started its child.
        let canceller = thread::spawn(move || {
            let pid = wait_for_pid(&watched);
            trigger.cancel();
            pid
        });
        let sink = Collect::default();
        let result = worker(&claude, Path::new("/nonexistent"))
            .run(&request(Runtime::Claude, dir.path(), Duration::from_secs(60)), &sink, &cancel)
            .unwrap_or_else(|e| panic!("{e}"));
        let pid = canceller.join().unwrap_or_default();
        assert_eq!(result.exit, WorkerExit::Cancelled);
        assert!(!pid.is_empty(), "the fake never started its child");
        assert!(wait_until_gone(&pid), "grandchild {pid} is still running");
    }

    #[test]
    fn a_request_cancelled_before_it_starts_never_starts_the_program() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cancel = CancelToken::new();
        cancel.cancel();
        let result = worker(Path::new("/nonexistent/claude"), Path::new("/nonexistent/codex"))
            .run(&request(Runtime::Claude, dir.path(), Duration::from_secs(5)), &Collect::default(), &cancel);
        assert_eq!(result.map(|r| r.exit), Ok(WorkerExit::Cancelled));
    }

    #[test]
    fn a_background_child_holding_the_output_open_does_not_stall_a_finished_run() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let pidfile = dir.path().join("child.pid");
        let body = format!(
            "cat > /dev/null\nsleep 300 &\necho $! > '{}'\necho '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}}'\nexit 0",
            pidfile.display()
        );
        let claude = script(dir.path(), "claude", &body);
        let started = Instant::now();
        let result = worker(&claude, Path::new("/nonexistent"))
            .run(&request(Runtime::Claude, dir.path(), Duration::from_secs(60)), &Collect::default(), &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        assert!(started.elapsed() < Duration::from_secs(15));
        let pid = wait_for_pid(&pidfile);
        assert!(!pid.is_empty());
        assert!(wait_until_gone(&pid), "leftover child {pid} is still running");
    }

    #[test]
    fn codex_stream_completes_with_its_session_and_usage_and_no_cost() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let codex = script(
            dir.path(),
            "codex",
            r#"cat > "$0.stdin"
printf '%s\n' "$@" > "$0.args"
cat <<'EOF'
{"type":"thread.started","thread_id":"th-7"}
{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"ls","status":"in_progress"}}
{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"ls","aggregated_output":"a\n","exit_code":0,"status":"completed"}}
{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"All set."}}
{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":60,"output_tokens":9}}
EOF"#,
        );
        let sink = Collect::default();
        let mut req = request(Runtime::Codex, dir.path(), Duration::from_secs(20));
        req.may_write = false;
        let result = worker(Path::new("/nonexistent"), &codex).run(&req, &sink, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        assert_eq!(result.session.as_deref(), Some("th-7"));
        assert_eq!(result.final_text, "All set.");
        assert_eq!(result.usage.provider, "openai");
        assert_eq!(result.usage.model, "default");
        assert_eq!((result.usage.input_tokens, result.usage.cache_read_tokens, result.usage.output_tokens), (40, 60, 9));
        assert_eq!(result.usage.cost_usd, None);
        assert_eq!(sink.kinds().len(), 3);
        let args = fs::read_to_string(dir.path().join("codex.args")).unwrap_or_default();
        assert!(args.contains("read-only"), "{args}");
        assert_eq!(fs::read_to_string(dir.path().join("codex.stdin")).unwrap_or_default(), "please build it");
    }

    #[test]
    fn codex_turn_failure_is_a_crash() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let codex = script(
            dir.path(),
            "codex",
            "cat > /dev/null\necho '{\"type\":\"turn.failed\",\"error\":{\"message\":\"quota\"}}'\nexit 1",
        );
        let result = worker(Path::new("/nonexistent"), &codex)
            .run(&request(Runtime::Codex, dir.path(), Duration::from_secs(20)), &Collect::default(), &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        match result.exit {
            WorkerExit::Crashed { exit_code: Some(1), detail } => assert!(detail.contains("quota"), "{detail}"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_program_that_cannot_start_is_an_io_fault() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let result = worker(Path::new("/nonexistent/claude"), Path::new("/nonexistent/codex"))
            .run(&request(Runtime::Claude, dir.path(), Duration::from_secs(5)), &Collect::default(), &CancelToken::new());
        match result {
            Err(fault) => {
                assert_eq!(fault.kind, FaultKind::Io);
                assert!(fault.message.contains("cannot start"), "{fault}");
            }
            Ok(r) => panic!("unexpected {r:?}"),
        }
    }

    #[test]
    fn a_missing_work_directory_is_an_invalid_fault() {
        let result = worker(Path::new("/nonexistent/claude"), Path::new("/nonexistent/codex")).run(
            &request(Runtime::Claude, Path::new("/nonexistent/dir"), Duration::from_secs(5)),
            &Collect::default(),
            &CancelToken::new(),
        );
        assert_eq!(result.map_err(|f| f.kind), Err(FaultKind::Invalid));
    }

    #[test]
    fn a_failing_sink_stops_the_worker_and_returns_the_fault() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let claude = script(dir.path(), "claude", CLAUDE_SUCCESS);
        // Two marks of the attempt's program come first (`after_tests.rs`), then the stream.
        let sink = Collect { fail_after: Some(3), ..Collect::default() };
        let result = worker(&claude, Path::new("/nonexistent"))
            .run(&request(Runtime::Claude, dir.path(), Duration::from_secs(20)), &sink, &CancelToken::new());
        assert_eq!(result.map_err(|f| f.message), Err("disk full".to_string()));
        assert_eq!(sink.kinds().len(), 1);
    }

    #[test]
    fn the_request_model_wins_over_the_tier_default() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let claude = script(dir.path(), "claude", CLAUDE_SUCCESS);
        let mut req = request(Runtime::Claude, dir.path(), Duration::from_secs(20));
        req.model = "claude-opus-5-5".into();
        let _ = worker(&claude, Path::new("/nonexistent")).run(&req, &Collect::default(), &CancelToken::new());
        let args = fs::read_to_string(dir.path().join("claude.args")).unwrap_or_default();
        assert!(args.contains("--model\nclaude-opus-5-5\n"), "{args}");
    }

    #[test]
    fn config_defaults_climb_the_tiers_and_can_be_overridden() {
        let mut cfg = WorkerConfig::default();
        assert_eq!(cfg.model_for(Runtime::Claude, Tier::Quick), "haiku");
        assert_eq!(cfg.model_for(Runtime::Claude, Tier::Apex), "opus");
        assert_eq!(cfg.model_for(Runtime::Codex, Tier::Work), "");
        cfg.set_model(Runtime::Codex, Tier::Work, "gpt-x");
        assert_eq!(cfg.model_for(Runtime::Codex, Tier::Work), "gpt-x");
        assert_eq!(cfg.claude_program, PathBuf::from("claude"));
        assert!(cfg.prices.is_empty(), "there must be no built-in prices");
    }

    #[test]
    fn no_tier_of_the_claude_table_names_the_fable_model_and_the_top_of_the_ladder_is_opus() {
        let cfg = WorkerConfig::default();
        for tier in [Tier::Quick, Tier::Work, Tier::Think, Tier::Apex] {
            let name = cfg.model_for(Runtime::Claude, tier);
            assert!(!name.to_lowercase().contains("fable"), "{tier:?} names {name}");
        }
        assert_eq!(cfg.model_for(Runtime::Claude, Tier::Apex), "opus");
        assert_eq!(
            cfg.model_for(Runtime::Claude, Tier::Apex),
            cfg.model_for(Runtime::Claude, Tier::Think),
            "a third attempt repeats Opus"
        );
    }

    #[test]
    fn classify_covers_each_way_a_program_can_end() {
        assert_eq!(classify(&Some(Finish::Success), Some(0), ""), WorkerExit::Completed);
        assert!(matches!(classify(&Some(Finish::Success), None, ""), WorkerExit::Crashed { exit_code: None, .. }));
        assert!(matches!(classify(&None, Some(0), ""), WorkerExit::Crashed { exit_code: Some(0), .. }));
    }

    // ------------------------------------------------------------------ prices

    const PRICE: ModelPrice = ModelPrice { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75 };

    /// 1,000,000 input and 100,000 output tokens, no cost reported, the model named in `init`.
    const CLAUDE_NO_COST: &str = r#"cat > /dev/null
cat <<'EOF'
{"type":"system","subtype":"init","session_id":"s","model":"claude-sonnet-5-5"}
{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":1000000,"output_tokens":100000}}
EOF"#;

    /// The same, but the program never names its model.
    const CLAUDE_NO_COST_NO_MODEL: &str = r#"cat > /dev/null
cat <<'EOF'
{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":1000000,"output_tokens":100000}}
EOF"#;

    /// Runs a fake program of `runtime` and returns the attempt's usage.
    fn priced_usage(runtime: Runtime, body: &str, requested_model: &str, prices: &[(&str, ModelPrice)]) -> Usage {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let program = script(dir.path(), "fake", body);
        let mut cfg = WorkerConfig { claude_program: program.clone(), codex_program: program, ..quiet() };
        for (model, price) in prices {
            cfg.set_price(*model, *price);
        }
        let mut req = request(runtime, dir.path(), Duration::from_secs(20));
        req.model = requested_model.to_string();
        let result = ProcessWorker::new(cfg)
            .run(&req, &Collect::default(), &CancelToken::new())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        result.usage
    }

    fn close(cost: Option<f64>, want: f64) -> bool {
        cost.is_some_and(|c| (c - want).abs() < 1e-9)
    }

    #[test]
    fn a_cost_the_program_reports_wins_over_the_price_table() {
        let body = r#"cat > /dev/null
cat <<'EOF'
{"type":"system","subtype":"init","session_id":"s","model":"claude-sonnet-5-5"}
{"type":"result","subtype":"success","is_error":false,"result":"ok","total_cost_usd":0.5,"usage":{"input_tokens":1000000,"output_tokens":100000}}
EOF"#;
        let usage = priced_usage(Runtime::Claude, body, "sonnet", &[("claude-sonnet-5-5", PRICE)]);
        assert_eq!(usage.cost_usd, Some(0.5));
    }

    #[test]
    fn a_missing_cost_is_computed_from_the_price_of_the_model_the_program_reported() {
        let usage = priced_usage(Runtime::Claude, CLAUDE_NO_COST, "sonnet", &[("claude-sonnet-5-5", PRICE)]);
        assert!(close(usage.cost_usd, 4.5), "{:?}", usage.cost_usd);
        assert_eq!(usage.model, "claude-sonnet-5-5");
    }

    #[test]
    fn a_model_without_a_price_keeps_the_cost_empty() {
        let usage = priced_usage(Runtime::Claude, CLAUDE_NO_COST, "sonnet", &[("some-other-model", PRICE)]);
        assert_eq!(usage.cost_usd, None);
        let usage = priced_usage(Runtime::Claude, CLAUDE_NO_COST, "sonnet", &[]);
        assert_eq!(usage.cost_usd, None);
    }

    #[test]
    fn the_reported_model_name_is_the_lookup_key_not_the_requested_one() {
        // Only the requested alias is priced; the program reported the full name.
        let usage = priced_usage(Runtime::Claude, CLAUDE_NO_COST, "sonnet", &[("sonnet", PRICE)]);
        assert_eq!(usage.cost_usd, None);
    }

    #[test]
    fn the_requested_model_is_the_lookup_key_when_the_program_names_none() {
        let usage = priced_usage(Runtime::Claude, CLAUDE_NO_COST_NO_MODEL, "my-model", &[("my-model", PRICE)]);
        assert!(close(usage.cost_usd, 4.5), "{:?}", usage.cost_usd);
        assert_eq!(usage.model, "my-model");
    }

    #[test]
    fn codex_cost_is_computed_from_its_tokens_with_cached_ones_priced_as_cache_reads() {
        let body = r#"cat > /dev/null
echo '{"type":"turn.completed","usage":{"input_tokens":1100000,"cached_input_tokens":100000,"output_tokens":100000}}'"#;
        let usage = priced_usage(Runtime::Codex, body, "gpt-x", &[("gpt-x", PRICE)]);
        // 1,000,000 fresh input + 100,000 cache reads + 100,000 output.
        assert!(close(usage.cost_usd, 3.0 + 0.03 + 1.5), "{:?}", usage.cost_usd);
    }

    #[test]
    fn codex_with_no_model_name_anywhere_has_no_price_to_look_up() {
        let body = r#"cat > /dev/null
echo '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":10}}'"#;
        let usage = priced_usage(Runtime::Codex, body, "", &[("default", PRICE)]);
        assert_eq!(usage.cost_usd, None);
    }

    #[test]
    fn load_prices_reads_a_file_and_adds_to_the_table() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("prices.json");
        fs::write(&path, r#"{"m1": {"input": 3, "output": 15, "cache_read": 0.3, "cache_write": 3.75}}"#).unwrap_or_else(|e| panic!("{e}"));
        let mut cfg = WorkerConfig::default();
        cfg.set_price("kept", ModelPrice { input: 1.0, output: 1.0, cache_read: 1.0, cache_write: 1.0 });
        assert_eq!(cfg.load_prices(&path), Ok(()));
        assert_eq!(cfg.price_for("m1"), Some(&PRICE));
        assert!(cfg.price_for("kept").is_some());
        assert_eq!(cfg.price_for("nope"), None);
    }

    #[test]
    fn a_bad_or_missing_price_file_is_an_invalid_fault_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let bad = dir.path().join("bad.json");
        fs::write(&bad, r#"{"m1": {"input": 3}}"#).unwrap_or_else(|e| panic!("{e}"));
        let mut cfg = WorkerConfig::default();
        assert_eq!(cfg.load_prices(&bad).map_err(|f| f.kind), Err(FaultKind::Invalid));
        assert_eq!(cfg.load_prices(dir.path().join("missing.json")).map_err(|f| f.kind), Err(FaultKind::Invalid));
        assert!(cfg.prices.is_empty());
    }

    // ------------------------------------------------- round 4: lean, guarded workers

    /// A fake program that only records its arguments, its stdin and its `GIT_` variables, then succeeds.
    const RECORD_AND_SUCCEED: &str = r#"cat > "$0.stdin"
printf '%s\n' "$@" > "$0.args"
env | grep '^GIT_' | sort > "$0.env"
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'"#;

    fn recorded(dir: &Path, program: &str, ext: &str) -> String {
        fs::read_to_string(dir.join(format!("{program}.{ext}"))).unwrap_or_default()
    }

    fn run_recording(runtime: Runtime, may_write: bool, cfg: WorkerConfig) -> (AttemptResult, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let program = script(dir.path(), if runtime == Runtime::Claude { "claude" } else { "codex" }, RECORD_AND_SUCCEED);
        let cfg = WorkerConfig { claude_program: program.clone(), codex_program: program, ..cfg };
        let mut req = request(runtime, dir.path(), Duration::from_secs(20));
        req.may_write = may_write;
        let result = ProcessWorker::new(cfg).run(&req, &Collect::default(), &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        (result, dir)
    }

    #[test]
    fn claude_is_started_lean_with_project_settings_and_the_short_tool_list() {
        let (_, dir) = run_recording(Runtime::Claude, true, quiet());
        let args = recorded(dir.path(), "claude", "args");
        assert!(args.contains("--setting-sources\nproject\n"), "{args}");
        assert!(args.contains("--tools\nBash,Read,Edit,Write,Glob,Grep,WebSearch,WebFetch\n"), "{args}");
        assert!(!args.contains("Skill"), "{args}");
        let (_, dir) = run_recording(Runtime::Claude, false, quiet());
        let args = recorded(dir.path(), "claude", "args");
        assert!(args.contains("--tools\nBash,Read,Glob,Grep,WebSearch,WebFetch\n"), "{args}");
        assert!(!args.contains(".nk"), "{args}");
    }

    #[test]
    fn the_child_gets_a_git_environment_that_cannot_push_and_never_prompts() {
        let (_, dir) = run_recording(Runtime::Claude, true, quiet());
        let env = recorded(dir.path(), "claude", "env");
        assert!(env.contains("GIT_TERMINAL_PROMPT=0"), "{env}");
        assert!(env.contains("=url.nk-push-blocked://.pushInsteadOf"), "{env}");
        assert!(env.contains("GIT_CONFIG_COUNT="), "{env}");
    }

    #[test]
    fn with_the_guard_switched_off_only_the_prompt_switch_is_set() {
        let cfg = WorkerConfig { block_git_push: false, ..quiet() };
        let (_, dir) = run_recording(Runtime::Claude, true, cfg);
        let env = recorded(dir.path(), "claude", "env");
        assert!(env.contains("GIT_TERMINAL_PROMPT=0"), "{env}");
        assert!(!env.contains("nk-push-blocked"), "{env}");
    }

    /// A fake `claude` that tries every kind of push, then fetches and commits, in the work
    /// directory, and records each exit code. The push guard is exercised through the real
    /// spawn path, not just the pure function.
    #[test]
    fn a_worker_run_through_the_real_spawn_path_cannot_push_but_can_fetch_and_commit() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let remote = root.path().join("remote.git");
        let work = root.path().join("work");
        let tools = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        for d in [&remote, &work] {
            fs::create_dir_all(d).unwrap_or_else(|e| panic!("{e}"));
        }
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap_or_else(|e| panic!("{e}"));
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&remote, &["init", "--bare", "-q", "-b", "main"]);
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["remote", "add", "origin", &remote.display().to_string()]);
        fs::write(work.join("a.txt"), "a").unwrap_or_else(|e| panic!("{e}"));
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "one"]);
        git(&work, &["push", "-q", "-u", "origin", "main"]);
        let before = git(&remote, &["rev-parse", "main"]);

        let body = format!(
            r#"cat > /dev/null
echo b > b.txt
git add b.txt >/dev/null 2>&1
git -c user.name=t -c user.email=t@t commit -q -m two >/dev/null 2>&1; echo $? > '{d}/commit.rc'
git push >/dev/null 2>&1; echo $? > '{d}/push1.rc'
git push origin HEAD >/dev/null 2>&1; echo $? > '{d}/push2.rc'
git push '{remote}' HEAD >/dev/null 2>&1; echo $? > '{d}/push3.rc'
git fetch origin >/dev/null 2>&1; echo $? > '{d}/fetch.rc'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"done"}}'"#,
            d = tools.path().display(),
            remote = remote.display()
        );
        let claude = script(tools.path(), "claude", &body);
        let req = request(Runtime::Claude, &work, Duration::from_secs(30));
        let result = worker(&claude, Path::new("/nonexistent")).run(&req, &Collect::default(), &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        let rc = |name: &str| fs::read_to_string(tools.path().join(name)).unwrap_or_default().trim().to_string();
        assert_eq!(rc("commit.rc"), "0", "commit must work");
        assert_eq!(rc("fetch.rc"), "0", "fetch must work");
        for push in ["push1.rc", "push2.rc", "push3.rc"] {
            assert!(!rc(push).is_empty() && rc(push) != "0", "{push} was not stopped (exit {:?})", rc(push));
        }
        assert_eq!(git(&remote, &["rev-parse", "main"]), before, "the remote must not have moved");
    }

    #[test]
    fn named_skills_are_made_usable_for_claude_only_and_the_folder_is_gone_afterwards() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let skill_dir = home.path().join("kb");
        fs::create_dir_all(&skill_dir).unwrap_or_else(|e| panic!("{e}"));
        fs::write(skill_dir.join("SKILL.md"), "---\nname: kb\ndescription: d\n---\nbody").unwrap_or_else(|e| panic!("{e}"));
        // The fake lists what is in the folder it was given while it is running.
        let program = script(
            dir.path(),
            "claude",
            r#"cat > /dev/null
printf '%s\n' "$@" > "$0.args"
prev=""
for a in "$@"; do
  if [ "$prev" = "--add-dir" ]; then echo "$a" > "$0.folder"; ls "$a/.claude/skills" > "$0.listing"; fi
  prev="$a"
done
echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'"#,
        );
        let cfg = WorkerConfig {
            claude_program: program.clone(),
            codex_program: program,
            user_skills_dirs: vec![home.path().to_path_buf()],
            ..quiet()
        };
        let sink = Collect::default();
        let req = request(Runtime::Claude, work.path(), Duration::from_secs(20));
        let names = vec!["kb".to_string(), "ghost".to_string()];
        let result = ProcessWorker::new(cfg.clone()).run_with_skills(&req, &names, &sink, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        let args = recorded(dir.path(), "claude", "args");
        assert!(args.contains("--tools\nBash,Read,Edit,Write,Glob,Grep,WebSearch,WebFetch,Skill\n"), "{args}");
        assert_eq!(recorded(dir.path(), "claude", "listing").trim(), "kb");
        let folder = PathBuf::from(recorded(dir.path(), "claude", "folder").trim());
        assert!(!folder.as_os_str().is_empty() && !folder.exists(), "the generated folder was left behind: {folder:?}");
        assert!(!folder.starts_with(work.path()));
        // Nothing was written in the workspace.
        assert_eq!(fs::read_dir(work.path()).map(|d| d.count()).unwrap_or(9), 0);
        // The missing skill is a warning on the sink, not a failure.
        let warns: Vec<String> = sink
            .kinds()
            .into_iter()
            .filter_map(|k| match k {
                EventKind::Note { level: Level::Warn, message } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("ghost"), "{warns:?}");

        // No named skills: no folder, no Skill tool.
        let none = ProcessWorker::new(cfg.clone()).run_with_skills(&req, &[], &Collect::default(), &CancelToken::new());
        assert_eq!(none.map(|r| r.exit), Ok(WorkerExit::Completed));
        assert!(!recorded(dir.path(), "claude", "args").contains("--add-dir"));

        // Codex is left alone: its prompt already names the skills.
        let codex = script(dir.path(), "codex", RECORD_AND_SUCCEED);
        let cfg = WorkerConfig { codex_program: codex, ..cfg };
        let creq = request(Runtime::Codex, work.path(), Duration::from_secs(20));
        let csink = Collect::default();
        let _ = ProcessWorker::new(cfg).run_with_skills(&creq, &names, &csink, &CancelToken::new());
        assert!(!recorded(dir.path(), "codex", "args").contains("--add-dir"));
        assert!(csink.kinds().iter().all(|k| !matches!(k, EventKind::Note { .. })));
    }

    #[test]
    fn a_skill_that_lives_in_the_second_of_several_skill_folders_is_made_usable() {
        // The case a real eval hit: the skill was in the second folder of the list.
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let first = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let second = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let skill_dir = second.path().join("golang-testing");
        fs::create_dir_all(&skill_dir).unwrap_or_else(|e| panic!("{e}"));
        fs::write(skill_dir.join("SKILL.md"), "---\nname: golang-testing\ndescription: d\n---\nbody").unwrap_or_else(|e| panic!("{e}"));
        let program = script(
            dir.path(),
            "claude",
            r#"cat > /dev/null
prev=""
for a in "$@"; do
  if [ "$prev" = "--add-dir" ]; then ls "$a/.claude/skills" > "$0.listing"; fi
  prev="$a"
done
echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'"#,
        );
        let cfg = WorkerConfig {
            claude_program: program.clone(),
            codex_program: program,
            user_skills_dirs: vec![first.path().to_path_buf(), second.path().to_path_buf()],
            ..quiet()
        };
        let sink = Collect::default();
        let req = request(Runtime::Claude, work.path(), Duration::from_secs(20));
        let names = vec!["golang-testing".to_string()];
        let result = ProcessWorker::new(cfg).run_with_skills(&req, &names, &sink, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.exit, WorkerExit::Completed);
        assert_eq!(recorded(dir.path(), "claude", "listing").trim(), "golang-testing");
        assert!(sink.kinds().iter().all(|k| !matches!(k, EventKind::Note { .. })), "no warning expected: {:?}", sink.kinds());
    }

    #[test]
    fn the_default_skills_folders_are_the_persons_claude_skills_when_there_is_a_home() {
        let cfg = WorkerConfig::default();
        match std::env::var_os("HOME") {
            Some(home) => assert_eq!(cfg.user_skills_dirs, vec![PathBuf::from(home).join(".claude").join("skills")]),
            None => assert!(cfg.user_skills_dirs.is_empty()),
        }
    }

    #[test]
    fn a_sink_that_fails_on_a_skill_warning_stops_the_attempt_before_the_program_starts() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let sink = Collect { fail_after: Some(0), ..Collect::default() };
        let req = request(Runtime::Claude, work.path(), Duration::from_secs(5));
        let cfg = WorkerConfig { claude_program: "/nonexistent/claude".into(), user_skills_dirs: Vec::new(), ..quiet() };
        let result = ProcessWorker::new(cfg).run_with_skills(&req, &["ghost".to_string()], &sink, &CancelToken::new());
        assert_eq!(result.map_err(|f| f.message), Err("disk full".to_string()));
    }

    #[test]
    fn codex_writers_run_in_a_permission_profile_by_default_with_the_old_sandbox_and_none_as_choices() {
        // Default: a permission profile, with the push guard still passed to the shell.
        let (_, dir) = run_recording(Runtime::Codex, true, quiet());
        let args = recorded(dir.path(), "codex", "args");
        assert!(args.contains("default_permissions=\"nk-worker\""), "{args}");
        assert!(args.contains("permissions.nk-worker.network.enabled=true"), "{args}");
        assert!(args.contains("approval_policy=\"never\""), "{args}");
        assert!(args.contains("--strict-config"), "{args}");
        assert!(!args.contains("workspace-write") && !args.contains("bypass") && !args.contains("sandbox_mode"), "{args}");
        assert!(args.contains("shell_environment_policy.set.GIT_CONFIG_KEY_0=\"url.nk-push-blocked://.pushInsteadOf\""), "{args}");
        // The old workspace-write sandbox stays available by name.
        let cfg = WorkerConfig { codex_write_sandbox: CodexWriteSandbox::WorkspaceWrite, writable_dirs: vec!["/shared/target".into()], ..quiet() };
        let (_, dir) = run_recording(Runtime::Codex, true, cfg);
        let args = recorded(dir.path(), "codex", "args");
        assert!(args.contains("-s\nworkspace-write\n") && args.contains("sandbox_workspace_write.network_access=true"), "{args}");
        assert!(args.contains("sandbox_workspace_write.writable_roots=[\"/shared/target\"]"), "{args}");
        assert!(!args.contains("default_permissions") && !args.contains("--strict-config"), "{args}");
        // And so does no sandbox at all.
        let cfg = WorkerConfig { codex_write_sandbox: CodexWriteSandbox::Off, writable_dirs: vec!["/shared".into()], ..quiet() };
        let (_, dir) = run_recording(Runtime::Codex, true, cfg);
        let args = recorded(dir.path(), "codex", "args");
        assert!(args.contains("--dangerously-bypass-approvals-and-sandbox"), "{args}");
        assert!(!args.contains("writable_roots") && !args.contains("workspace-write") && !args.contains("default_permissions"), "{args}");
    }

    #[test]
    fn round_four_config_defaults_are_the_lean_guarded_ones() {
        let cfg = WorkerConfig::default();
        assert_eq!(cfg.setting_sources.as_deref(), Some("project"));
        assert_eq!(cfg.claude_tools_write.join(","), "Bash,Read,Edit,Write,Glob,Grep,WebSearch,WebFetch");
        assert_eq!(cfg.claude_tools_read_only.join(","), "Bash,Read,Glob,Grep,WebSearch,WebFetch");
        assert!(cfg.block_git_push);
        assert_eq!(cfg.codex_write_sandbox, CodexWriteSandbox::Profile);
        assert_eq!(CodexWriteSandbox::default(), CodexWriteSandbox::Profile);
        assert!(cfg.writable_dirs.is_empty());
    }
