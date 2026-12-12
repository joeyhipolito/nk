//! The engine writes down the programs its checker starts, and a start
//! ends what an engine that died left running. The last tests start real programs (shell
//! scripts) and look at real processes.

use super::*;
use nk_core::ProcessRole;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Instant;

// ---------------------------------------------------------------- the checker's programs

/// A checker that tells about its program the way `nk-check` does: the tag alone before it
/// starts, then all three numbers.
struct Marking;

impl Checker for Marking {
    fn run(&self, _check: &CheckSpec, _workdir: &Path, _cancel: &CancelToken) -> Outcome<CheckResult> {
        Ok(passing())
    }
    fn run_marked(&self, check: &CheckSpec, workdir: &Path, cancel: &CancelToken, started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        started(0, 0, 7)?;
        started(4242, 99, 7)?;
        self.run(check, workdir, cancel)
    }
}

fn engine_with(h: &Harness, checker: Arc<dyn Checker>, policy: Policy, sink: Arc<dyn EventSink>) -> Engine {
    let log = h.dir.path().join("events.jsonl");
    Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: h.workspaces.clone(),
        checker,
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy,
        personas: Box::new(|_| None),
    })
}

fn marks(events: &[Event]) -> Vec<(usize, &Event)> {
    events.iter().enumerate().filter(|(_, e)| matches!(e.kind, EventKind::ProcessStarted { .. })).collect()
}

fn position(events: &[Event], wanted: &str) -> usize {
    events.iter().position(|e| label(e).starts_with(wanted)).unwrap_or_else(|| panic!("no {wanted} in {:?}", events.iter().map(label).collect::<Vec<_>>()))
}

#[test]
fn a_checks_program_is_written_down_between_the_checks_start_and_its_end_with_the_attempt() {
    let h = Harness::new();
    let engine = engine_with(&h, Arc::new(Marking), h.policy.clone(), h.sink.clone());
    let summary = engine.run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Accepted);

    let events = h.events();
    let found = marks(&events);
    assert_eq!(found.len(), 2, "told twice: {:?}", events.iter().map(label).collect::<Vec<_>>());
    let (first, second) = (found[0], found[1]);
    assert_eq!(first.1.kind, EventKind::ProcessStarted { pid: 0, started: 0, tag: 7, role: ProcessRole::Check });
    assert_eq!(second.1.kind, EventKind::ProcessStarted { pid: 4242, started: 99, tag: 7, role: ProcessRole::Check });
    for (_, event) in &found {
        assert_eq!(event.phase.as_ref().map(PhaseId::as_str), Some("build"));
        assert_eq!(event.attempt, Some(1), "with the attempt the check ran for");
    }
    assert!(position(&events, "check_started") < first.0 && second.0 < position(&events, "check_finished"));
}

#[test]
fn a_baseline_checks_program_is_written_down_with_no_attempt_before_the_baseline_result() {
    let h = Harness::new();
    let policy = Policy { baseline: Baseline::Record, ..h.policy.clone() };
    let engine = engine_with(&h, Arc::new(Marking), policy, h.sink.clone());
    engine.run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();

    let events = h.events();
    let found = marks(&events);
    assert_eq!(found.len(), 4, "two for the baseline check, two for the attempt's: {:?}", events.iter().map(label).collect::<Vec<_>>());
    for (_, event) in &found[..2] {
        assert_eq!(event.attempt, None, "a baseline check belongs to no attempt");
        assert_eq!(event.phase.as_ref().map(PhaseId::as_str), Some("build"));
        assert!(matches!(event.kind, EventKind::ProcessStarted { role: ProcessRole::Check, .. }));
    }
    assert!(found[1].0 < position(&events, "baseline_finished"), "before the baseline result");
    assert!(position(&events, "baseline_finished") < position(&events, "attempt_started"), "and before any attempt");
    assert_eq!(found[2].1.attempt, Some(1));
}

#[test]
fn a_log_that_refuses_the_mark_stops_the_run_with_the_fault() {
    let h = Harness::new();
    // run_started, workspace_ready, (place), phase_started, attempt_started, attempt_finished,
    // check_started: the first mark is the next write. Find where, from an unlimited run.
    let probe = Harness::new();
    let engine = engine_with(&probe, Arc::new(Marking), probe.policy.clone(), probe.sink.clone());
    engine.run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();
    let at = position(&probe.events(), "process_started");

    let limited = Harness::build(Some(at), None, false);
    let engine = engine_with(&limited, Arc::new(Marking), limited.policy.clone(), limited.sink.clone());
    let fault = engine.run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap_err();
    assert_eq!(fault, Fault::io("disk full"));
    drop(h);
}

// ---------------------------------------------------------------- what is open in a log

fn event(seq: u64, phase: Option<&str>, attempt: Option<u32>, kind: EventKind) -> Event {
    Event { seq, at_ms: 0, run: RunId::from("run_test"), phase: phase.map(PhaseId::from), attempt, kind }
}

fn started(seq: u64, phase: &str, attempt: Option<u32>, pid: u32, start: u64, tag: u64, role: ProcessRole) -> Event {
    event(seq, Some(phase), attempt, EventKind::ProcessStarted { pid, started: start, tag, role })
}

fn attempt_finished(seq: u64, phase: &str, attempt: u32) -> Event {
    let result = AttemptResult { exit: WorkerExit::Completed, usage: Usage::default(), session: None, final_text: String::new() };
    event(seq, Some(phase), Some(attempt), EventKind::AttemptFinished { result })
}

fn check_finished(seq: u64, phase: &str, attempt: u32) -> Event {
    event(seq, Some(phase), Some(attempt), EventKind::CheckFinished { check: "tests".into(), passed: true, exit_code: Some(0), duration_ms: 1, output_tail: String::new(), place: None })
}

fn baseline_finished(seq: u64, phase: &str) -> Event {
    event(seq, Some(phase), None, EventKind::BaselineFinished { check: "tests".into(), passed: true, exit_code: Some(0), duration_ms: 1, output_tail: String::new(), place: None })
}

#[test]
fn the_two_records_of_one_program_are_one_open_program_with_the_later_numbers() {
    let events = vec![
        started(1, "build", Some(1), 0, 0, 5, ProcessRole::Worker),
        started(2, "build", Some(1), 600, 12345, 5, ProcessRole::Worker),
    ];
    let open = open_programs(&events);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!((open[0].pid, open[0].started, open[0].tag, open[0].role), (600, 12345, 5, ProcessRole::Worker));
    assert_eq!((open[0].phase.as_ref().map(PhaseId::as_str), open[0].attempt), (Some("build"), Some(1)));
}

#[test]
fn a_program_written_down_with_its_tag_alone_stays_open_with_no_numbers() {
    let open = open_programs(&[started(1, "build", Some(1), 0, 0, 5, ProcessRole::Worker)]);
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].pid, open[0].started), (0, 0));
}

#[test]
fn an_attempt_that_finished_closes_its_worker_and_only_its_own() {
    let events = vec![
        started(1, "build", Some(1), 600, 1, 5, ProcessRole::Worker),
        attempt_finished(2, "build", 1),
        started(3, "build", Some(2), 700, 2, 6, ProcessRole::Worker),
        started(4, "review", Some(2), 800, 3, 8, ProcessRole::Worker),
        attempt_finished(5, "build", 1),
    ];
    let tags: Vec<u64> = open_programs(&events).iter().map(|p| p.tag).collect();
    assert_eq!(tags, [6, 8], "attempt 2 of build and the review are still open; attempt 1 closed");
}

#[test]
fn a_finished_check_closes_its_program_and_a_baseline_finish_closes_only_a_baseline_program() {
    let events = vec![
        started(1, "build", None, 600, 1, 5, ProcessRole::Check),
        check_finished(2, "build", 1),
        started(3, "build", Some(1), 700, 2, 6, ProcessRole::Check),
        baseline_finished(4, "build"),
    ];
    let tags: Vec<u64> = open_programs(&events).iter().map(|p| p.tag).collect();
    assert_eq!(tags, [6], "the baseline program is closed by the baseline result and the attempt's check is still open");
    let closed = vec![events[0].clone(), baseline_finished(2, "build"), events[2].clone(), check_finished(4, "build", 1)];
    assert!(open_programs(&closed).is_empty());
}

#[test]
fn a_worker_is_not_closed_by_a_check_and_a_check_is_not_closed_by_an_attempt() {
    let events = vec![
        started(1, "build", Some(1), 600, 1, 5, ProcessRole::Worker),
        started(2, "build", Some(1), 700, 2, 6, ProcessRole::Check),
        check_finished(3, "build", 1),
    ];
    assert_eq!(open_programs(&events).iter().map(|p| p.tag).collect::<Vec<_>>(), [5]);
    let events = vec![
        started(1, "build", Some(1), 600, 1, 5, ProcessRole::Worker),
        started(2, "build", Some(1), 700, 2, 6, ProcessRole::Check),
        attempt_finished(3, "build", 1),
    ];
    assert_eq!(open_programs(&events).iter().map(|p| p.tag).collect::<Vec<_>>(), [6]);
}

#[test]
fn a_log_with_no_programs_says_nothing() {
    assert_eq!(end_leftovers(&[]), Leftovers { programs: 0, ended: 0, left: 0, looked: true });
    assert_eq!(end_leftovers(&[]).note(), None);
}

#[test]
fn the_note_says_what_was_ended_what_is_left_and_what_could_not_be_looked_at() {
    let ended = Leftovers { programs: 2, ended: 3, left: 0, looked: true }.note().unwrap();
    assert_eq!(ended.0, Level::Warn);
    assert!(ended.1.contains("2 program") && ended.1.contains("ended 3"), "{}", ended.1);
    let nothing = Leftovers { programs: 1, ended: 0, left: 0, looked: true }.note().unwrap();
    assert_eq!(nothing.0, Level::Info);
    assert!(nothing.1.contains("nothing was ended") && nothing.1.contains("another program"), "{}", nothing.1);
    let left = Leftovers { programs: 1, ended: 1, left: 2, looked: true }.note().unwrap();
    assert!(left.1.contains("2 still show"), "{}", left.1);
    let blind = Leftovers { programs: 1, ended: 1, left: 0, looked: false }.note().unwrap();
    assert!(blind.1.contains("could not be read"), "{}", blind.1);
}

// ---------------------------------------------------------------- real programs

/// A program the way the worker starts one: owned, in a session of its own, with a command it
/// started in a session of its own (the system's own `sleep`, which shows no tag). Dropped, it
/// ends whatever is still its. A thread reaps it, so that an ended program is not a zombie.
struct Stand {
    owned: nk_proc::Owned,
    /// The `sleep` that the command in a session of its own left running, and that command.
    others: Vec<u32>,
}

impl Stand {
    fn start() -> Stand {
        let script = r#"perl -MPOSIX -e 'setsid(); exec "/bin/sh", "-c", "sleep 300 </dev/null >/dev/null 2>&1 & echo \$!; wait"' </dev/null 2>/dev/null &
echo $!
sleep 300"#;
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        let (mut child, owned) = nk_proc::start_owned(&mut command).unwrap();
        let out = child.stdout.take().unwrap();
        let others: Vec<u32> = BufReader::new(out).lines().take(2).filter_map(|line| line.ok()?.trim().parse().ok()).collect();
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        assert_eq!(others.len(), 2, "the stand-in told the pids of its commands: {others:?}");
        std::thread::sleep(Duration::from_millis(300));
        let stand = Stand { owned, others };
        assert!(stand.all_alive(), "all of it runs before the end");
        stand
    }

    fn pids(&self) -> Vec<u32> {
        self.others.iter().copied().chain([self.owned.pid]).collect()
    }

    fn all_alive(&self) -> bool {
        self.pids().iter().all(|&pid| alive(pid))
    }

    /// The records an engine that died while it ran would have left in its log.
    fn records(&self, phase: &str, attempt: Option<u32>, role: ProcessRole, first_seq: u64) -> Vec<Event> {
        vec![
            started(first_seq, phase, attempt, 0, 0, self.owned.tag, role),
            started(first_seq + 1, phase, attempt, self.owned.pid, self.owned.started, self.owned.tag, role),
        ]
    }
}

impl Drop for Stand {
    fn drop(&mut self) {
        let _ = nk_proc::end_owned(&self.owned);
    }
}

fn alive(pid: u32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

fn all_gone(pids: &[u32]) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if pids.iter().all(|&pid| !alive(pid)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

#[test]
fn a_worker_an_engine_left_running_is_ended_with_a_command_it_started_in_a_session_of_its_own() {
    let stand = Stand::start();
    let mut events = vec![event(1, None, None, EventKind::Note { level: Level::Info, message: "start".into() })];
    events.extend(stand.records("build", Some(1), ProcessRole::Worker, 2));

    let found = end_leftovers(&events);

    assert_eq!(found.programs, 1);
    assert!(found.looked && found.left == 0 && found.ended >= 3, "{found:?}");
    assert!(all_gone(&stand.pids()), "the agent, its command and what that left are gone: {:?}", stand.pids());
}

#[test]
fn a_check_program_an_engine_left_running_is_ended_too() {
    let stand = Stand::start();
    let events = stand.records("build", Some(2), ProcessRole::Check, 1);

    let found = end_leftovers(&events);

    assert!(found.ended >= 3 && found.left == 0, "{found:?}");
    assert!(all_gone(&stand.pids()));
}

#[test]
fn a_program_with_its_end_written_in_the_log_is_not_touched() {
    let stand = Stand::start();
    let mut events = stand.records("build", Some(1), ProcessRole::Worker, 1);
    events.push(attempt_finished(3, "build", 1));

    let found = end_leftovers(&events);

    assert_eq!(found, Leftovers { programs: 0, ended: 0, left: 0, looked: true });
    assert!(stand.all_alive(), "nothing was ended: the engine that wrote the end had ended what it left");
}

#[test]
fn a_record_whose_number_names_another_program_by_now_ends_nothing_and_the_note_says_so() {
    // The program that was written down is long gone; its number is now somebody else's.
    let other = Stand::start();
    let events = vec![
        started(1, "build", Some(1), 0, 0, 0x5eed_0000_0000_0001, ProcessRole::Worker),
        started(2, "build", Some(1), other.owned.pid, other.owned.started + 1, 0x5eed_0000_0000_0001, ProcessRole::Worker),
    ];

    let found = end_leftovers(&events);

    assert_eq!(found.programs, 1);
    assert_eq!(found.ended, 0, "{found:?}");
    assert!(other.all_alive(), "the program that has the number now was left alone");
    let (level, text) = found.note().unwrap();
    assert_eq!(level, Level::Info);
    assert!(text.contains("nothing was ended") && text.contains("another program"), "{text}");
}

#[test]
fn a_note_in_the_log_says_what_a_start_ended() {
    let stand = Stand::start();
    let events = stand.records("build", Some(1), ProcessRole::Worker, 1);
    let sink = Recorder { events: Mutex::default(), fail_after: None };

    let found = end_leftovers_and_say(&events, &sink).unwrap();

    let written = sink.events.lock().unwrap().clone();
    assert_eq!(written.len(), 1, "one note");
    assert!(matches!(&written[0].kind, EventKind::Note { level: Level::Warn, message } if message.contains("ended")), "{:?}", written[0].kind);
    assert!(found.ended >= 3);
    assert!(all_gone(&stand.pids()));
}

// ---------------------------------------------------------------- a resume ends them first

/// A worker that says whether the programs of a dead engine still ran when it was started.
struct Probe {
    pids: Vec<u32>,
    running_when_started: Mutex<Vec<bool>>,
}

impl Worker for Probe {
    fn run(&self, _request: &WorkRequest, _sink: &dyn EventSink, _cancel: &CancelToken) -> Outcome<AttemptResult> {
        let running = self.pids.iter().any(|&pid| alive(pid));
        self.running_when_started.lock().unwrap().push(running);
        Ok(AttemptResult { exit: WorkerExit::Completed, usage: Usage::default(), session: None, final_text: "done".into() })
    }
}

/// Workspaces that say whether the programs of a dead engine still ran when the workspace was
/// released.
struct ProbeWorkspaces {
    inner: Arc<FakeWorkspaces>,
    pids: Vec<u32>,
    running_when_released: Mutex<Vec<bool>>,
}

impl Workspaces for ProbeWorkspaces {
    fn prepare(&self, run: &RunId, spec: &MissionSpec) -> Outcome<Workspace> {
        self.inner.prepare(run, spec)
    }
    fn record(&self, workspace: &Workspace, message: &str) -> Outcome<Option<nk_core::Change>> {
        self.inner.record(workspace, message)
    }
    fn release(&self, workspace: &Workspace, discard: bool) -> Outcome<()> {
        let running = self.pids.iter().any(|&pid| alive(pid));
        self.running_when_released.lock().unwrap().push(running);
        self.inner.release(workspace, discard)
    }
    fn discard_changes(&self, workspace: &Workspace) -> Outcome<bool> {
        self.inner.discard_changes(workspace)
    }
    fn tracked_changed(&self, workspace: &Workspace) -> Outcome<bool> {
        self.inner.tracked_changed(workspace)
    }
}

/// A run that died while its worker ran, with the stand-in as that worker.
fn dead_run_with(stand: &Stand) -> (Harness, Vec<Event>) {
    let spec = mission(vec![work("build", &[])]);
    let h = Harness::new();
    h.run(&spec);
    let mut events: Vec<Event> = h.events().into_iter().take_while(|e| label(e) != "attempt_finished:build").collect();
    let at = events.iter().position(|e| label(e) == "attempt_started:build").unwrap() + 1;
    for (i, record) in stand.records("build", Some(1), ProcessRole::Worker, 0).into_iter().enumerate() {
        events.insert(at + i, record);
    }
    for (i, e) in events.iter_mut().enumerate() {
        e.seq = i as u64 + 1;
    }
    (h, events)
}

#[test]
fn a_resume_ends_what_the_dead_engine_left_before_the_first_new_attempt_begins() {
    let stand = Stand::start();
    let (h, old) = dead_run_with(&stand);
    let probe = Arc::new(Probe { pids: stand.pids(), running_when_started: Mutex::default() });
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let log = h.dir.path().join("events.jsonl");
    let engine = Engine::new(EngineParts {
        worker: probe.clone(),
        workspaces: h.workspaces.clone(),
        checker: h.checker.clone(),
        gate: None,
        sinks: Box::new(|_| Err(Fault::internal("unused"))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });

    let summary = engine.resume(&old, sink.clone(), log, &CancelToken::new()).unwrap();

    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let new: Vec<Event> = sink.events.lock().unwrap()[old.len()..].to_vec();
    let labels = new.iter().map(label).collect::<Vec<_>>();
    assert_eq!(labels[0], "note", "the first thing written says what was ended: {labels:?}");
    assert!(matches!(&new[0].kind, EventKind::Note { message, .. } if message.contains("earlier start")), "{:?}", new[0].kind);
    assert!(matches!(&new[1].kind, EventKind::Note { message, .. } if message == "resumed after interruption"), "{:?}", new[1].kind);
    assert_eq!(*probe.running_when_started.lock().unwrap(), [false], "none of them ran when the new attempt began");
    assert!(all_gone(&stand.pids()));
}

#[test]
fn a_run_that_was_stopped_has_its_leftovers_gone_before_its_workspace_is_released() {
    let stand = Stand::start();
    let (h, old) = dead_run_with(&stand);
    let spied = Arc::new(ProbeWorkspaces { inner: h.workspaces.clone(), pids: stand.pids(), running_when_released: Mutex::default() });
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: spied.clone(),
        checker: h.checker.clone(),
        gate: None,
        sinks: Box::new(|_| Err(Fault::internal("unused"))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    let stopped = CancelToken::new();
    stopped.cancel_by("@joan in Nanika");

    // The harness ran the whole mission once to make the dead run's log: count from here.
    let before = h.worker.requests.lock().unwrap().len();
    let summary = engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &stopped).unwrap();

    assert_eq!(summary.outcome, RunOutcome::Cancelled);
    assert_eq!(*spied.running_when_released.lock().unwrap(), [false], "the workspace was released with nothing of the old engine running in it");
    assert_eq!(h.worker.requests.lock().unwrap().len(), before, "no worker was started");
    assert!(all_gone(&stand.pids()));
}

#[test]
fn a_resume_of_a_log_with_no_programs_writes_no_extra_note() {
    let spec = mission(vec![work("build", &[])]);
    let h = die_after_here(&spec);
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let engine = h.engine(sink.clone());
    engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new()).unwrap();
    let new = sink.events.lock().unwrap()[old.len()..].to_vec();
    let notes = new.iter().filter(|e| matches!(&e.kind, EventKind::Note { message, .. } if message.contains("earlier start"))).count();
    assert_eq!(notes, 0);
}

/// A run that died right after its first attempt started.
fn die_after_here(spec: &MissionSpec) -> Harness {
    let dry = Harness::new();
    dry.run(spec);
    let at = dry.seq().iter().position(|s| s == "attempt_started:build").unwrap();
    let h = Harness::build(Some(at + 1), None, false);
    let _ = h.run_with(spec, &CancelToken::new());
    h
}

#[test]
fn a_resume_that_is_refused_ends_what_the_dead_engine_left_but_writes_nothing_to_the_log() {
    // Round 2: the refusal of an altered mission leaves the log exactly as it was (a test of
    // `nk-cli` pins it), so the note about what was ended is only written for a run that is
    // carried on. The programs are ended either way: nothing may run on in a refused run's workspace.
    let stand = Stand::start();
    let (h, old) = dead_run_with(&stand);
    let log = h.dir.path().join("events.jsonl");
    std::fs::write(&log, "{\"type\":\"run_started\",\"mission_altered\":true}\n").unwrap();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });

    let refused = h.engine(sink.clone()).resume(&old, sink.clone(), log, &CancelToken::new()).unwrap_err();

    assert!(refused.message.contains("start the run again"), "{refused}");
    assert_eq!(sink.events.lock().unwrap().len(), old.len(), "nothing was written to the log");
    assert!(all_gone(&stand.pids()), "and the programs are gone");
}

/// A checker that tells its two records and starts nothing, remembering whether it went on.
struct Stopping {
    went_on: std::sync::atomic::AtomicBool,
}

impl Checker for Stopping {
    fn run(&self, _check: &CheckSpec, _workdir: &Path, _cancel: &CancelToken) -> Outcome<CheckResult> {
        Ok(passing())
    }
    fn run_marked(&self, _check: &CheckSpec, _workdir: &Path, _cancel: &CancelToken, started: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        started(0, 0, 7)?;
        self.went_on.store(true, Ordering::SeqCst);
        Ok(passing())
    }
}

#[test]
fn what_the_log_said_to_the_first_record_goes_back_to_the_checker_so_it_does_not_start() {
    // Round 3. The log refuses the first record of the check: the checker is told so (it starts
    // nothing) and the run stops with the log's fault.
    let probe = Harness::new();
    engine_with(&probe, Arc::new(Marking), probe.policy.clone(), probe.sink.clone()).run(&mission(vec![work("build", &[])]), &CancelToken::new()).unwrap();
    let at = position(&probe.events(), "process_started");
    let limited = Harness::build(Some(at), None, false);
    let checker = Arc::new(Stopping { went_on: std::sync::atomic::AtomicBool::new(false) });
    let fault = engine_with(&limited, checker.clone(), limited.policy.clone(), limited.sink.clone())
        .run(&mission(vec![work("build", &[])]), &CancelToken::new())
        .unwrap_err();
    assert_eq!(fault, Fault::io("disk full"));
    assert!(!checker.went_on.load(Ordering::SeqCst), "the checker went on after its record was refused");
}
