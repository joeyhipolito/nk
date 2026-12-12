//! The place of a run: written once, just before its workspace is announced, from what the
//! workspace maker says and what the caller said. Self-contained fakes; nothing is started.
//! Round 3 moved the place to before `WorkspaceReady`, so a log that has a workspace always has
//! its place; the test that said "right after" now says "right before".

use super::*;
use nk_core::{
    AttemptResult, CancelToken, CheckResult, CheckSpec, Checker, Event, EventKind, EventSink, Fault, Level, Named,
    PhaseKind, PhaseSpec, Usage, WorkRequest, Worker, WorkerExit, Workspace, WorkspacePlace,
};
use std::path::Path;

/// Keeps every event in order. With `refuse_workspace` set it fails when asked to write the
/// `WorkspaceReady` event, as a crash at that moment would.
#[derive(Default)]
struct Log {
    events: Mutex<Vec<Event>>,
    refuse_workspace: bool,
}

impl Log {
    fn kinds(&self) -> Vec<EventKind> {
        self.events.lock().unwrap().iter().map(|e| e.kind.clone()).collect()
    }
    fn places(&self) -> Vec<EventKind> {
        self.kinds().into_iter().filter(|k| matches!(k, EventKind::PlaceRecorded { .. })).collect()
    }
}

impl EventSink for Log {
    fn emit(&self, phase: Option<&nk_core::PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        if self.refuse_workspace && matches!(kind, EventKind::WorkspaceReady { .. }) {
            return Err(Fault::io("the disk went away"));
        }
        let mut events = self.events.lock().unwrap();
        let event = Event { seq: events.len() as u64 + 1, at_ms: 0, run: RunId::from("run_t"), phase: phase.cloned(), attempt, kind };
        events.push(event.clone());
        Ok(event)
    }
}

struct DoneWorker;
impl Worker for DoneWorker {
    fn run(&self, _: &WorkRequest, _: &dyn EventSink, _: &CancelToken) -> Outcome<AttemptResult> {
        Ok(AttemptResult { exit: WorkerExit::Completed, usage: Usage::default(), session: None, final_text: "done".into() })
    }
}

struct PassingChecker;
impl Checker for PassingChecker {
    fn run(&self, _: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
        Ok(CheckResult { passed: true, exit_code: Some(0), duration_ms: 1, timed_out: false, output_tail: String::new(), place: None, notes: Vec::new() })
    }
}

/// A workspace maker that makes a made-up workspace and says what it is told to say.
struct Fake {
    says: Result<WorkspacePlace, String>,
    asked: Mutex<u32>,
}

impl Fake {
    fn saying(place: WorkspacePlace) -> Arc<Self> {
        Arc::new(Self { says: Ok(place), asked: Mutex::new(0) })
    }
    fn failing(why: &str) -> Arc<Self> {
        Arc::new(Self { says: Err(why.to_string()), asked: Mutex::new(0) })
    }
}

impl Workspaces for Fake {
    fn prepare(&self, _: &RunId, spec: &MissionSpec) -> Outcome<Workspace> {
        let branch = if spec.repo.is_some() { "nk/run_t" } else { "" };
        Ok(Workspace { path: std::env::temp_dir(), branch: branch.into(), base_commit: "abc1234".into() })
    }
    fn record(&self, _: &Workspace, _: &str) -> Outcome<Option<nk_core::Change>> {
        Ok(None)
    }
    fn release(&self, _: &Workspace, _: bool) -> Outcome<()> {
        Ok(())
    }
    fn discard_changes(&self, _: &Workspace) -> Outcome<bool> {
        Ok(false)
    }
    fn tracked_changed(&self, _: &Workspace) -> Outcome<bool> {
        Ok(false)
    }
    fn place(&self, _: &Workspace, _: &MissionSpec) -> Outcome<WorkspacePlace> {
        *self.asked.lock().unwrap() += 1;
        self.says.clone().map_err(Fault::internal)
    }
}

fn mission(repo: bool) -> MissionSpec {
    MissionSpec {
        title: "Say hello".into(),
        repo: repo.then(|| PathBuf::from("/some/repo")),
        base: None,
        allow_unchecked: true,
        phases: vec![PhaseSpec {
            id: "build".into(),
            kind: PhaseKind::Work,
            objective: "Say hello".into(),
            persona: None,
            skills: Vec::new(),
            depends: Vec::new(),
            runtime: None,
            tier: None,
            checks: vec![CheckSpec { name: "tests".into(), argv: vec!["true".into()], timeout_secs: 5 }],
            max_attempts: None,
            timeout_secs: None,
        }],
    }
}

fn engine_over(workspaces: Arc<Fake>, log: &Arc<Log>) -> Engine {
    let sink = Arc::clone(log);
    Engine::new(EngineParts {
        worker: Arc::new(DoneWorker),
        workspaces,
        checker: Arc::new(PassingChecker),
        gate: None,
        sinks: Box::new(move |_| Ok((Arc::clone(&sink) as Arc<dyn EventSink>, PathBuf::from("/x/events.jsonl")))),
        policy: Policy::default(),
        personas: Box::new(|_| None),
    })
}

fn nika() -> Named {
    Named { id: Some("repo_01".into()), name: "crew".into() }
}

fn mac() -> Named {
    Named { id: None, name: "Joan's MacBook".into() }
}

fn lands() -> WorkspacePlace {
    WorkspacePlace { base_ref: Some("origin/lead/trunk".into()), target: Some("lead/trunk".into()), target_commit: Some("a1b2c3d".into()) }
}

#[test]
fn the_place_is_written_once_and_right_before_the_workspace_is_announced() {
    let log = Arc::new(Log::default());
    let fake = Fake::saying(lands());
    let engine = engine_over(fake.clone(), &log).with_place(PlaceHint { repository: Some(nika()), machine: Some(mac()) });

    engine.run(&mission(true), &CancelToken::new()).unwrap();

    let kinds = log.kinds();
    let at = kinds.iter().position(|k| matches!(k, EventKind::WorkspaceReady { .. })).unwrap();
    assert_eq!(
        kinds[at - 1],
        EventKind::PlaceRecorded {
            repository: Some(nika()),
            machine: Some(mac()),
            base_ref: Some("origin/lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        }
    );
    assert_eq!(log.places().len(), 1);
    assert_eq!(*fake.asked.lock().unwrap(), 1, "asked once");
    assert!(kinds.iter().any(|k| matches!(k, EventKind::RunFinished { .. })));
}

#[test]
fn a_crash_when_the_workspace_event_is_written_cannot_leave_a_workspace_without_its_place() {
    // The log refuses the workspace event, as a crash at that moment would: whatever it holds,
    // a workspace is never in it without the place before it.
    let log = Arc::new(Log { refuse_workspace: true, ..Log::default() });
    let engine = engine_over(Fake::saying(lands()), &log).with_place(PlaceHint { repository: Some(nika()), machine: Some(mac()) });

    let _ = engine.run(&mission(true), &CancelToken::new());

    let kinds = log.kinds();
    assert!(!kinds.iter().any(|k| matches!(k, EventKind::WorkspaceReady { .. })), "{kinds:?}");
    assert_eq!(log.places().len(), 1, "the place was already written: {kinds:?}");
}

#[test]
fn a_run_that_nobody_said_anything_about_and_whose_workspace_knows_nothing_writes_no_place() {
    let log = Arc::new(Log::default());
    let engine = engine_over(Fake::saying(WorkspacePlace::default()), &log);
    engine.run(&mission(true), &CancelToken::new()).unwrap();
    assert!(log.places().is_empty(), "{:?}", log.kinds());
}

#[test]
fn what_the_workspace_says_is_written_even_when_nobody_named_the_repository_or_the_computer() {
    let log = Arc::new(Log::default());
    let engine = engine_over(Fake::saying(lands()), &log);
    engine.run(&mission(true), &CancelToken::new()).unwrap();
    assert_eq!(
        log.places(),
        vec![EventKind::PlaceRecorded {
            repository: None,
            machine: None,
            base_ref: Some("origin/lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        }]
    );
}

#[test]
fn a_workspace_that_cannot_say_is_a_warning_and_the_run_goes_on_with_what_the_caller_said() {
    let log = Arc::new(Log::default());
    let engine = engine_over(Fake::failing("git said no"), &log).with_place(PlaceHint { repository: Some(nika()), machine: Some(mac()) });

    engine.run(&mission(true), &CancelToken::new()).unwrap();

    let kinds = log.kinds();
    let warned = kinds.iter().any(|k| matches!(k, EventKind::Note { level: Level::Warn, message } if message.contains("git said no")));
    assert!(warned, "{kinds:?}");
    assert_eq!(
        log.places(),
        vec![EventKind::PlaceRecorded { repository: Some(nika()), machine: Some(mac()), base_ref: None, target: None, target_commit: None }]
    );
    assert!(kinds.iter().any(|k| matches!(k, EventKind::PhaseStarted { .. })), "the run went on");
    assert!(kinds.iter().any(|k| matches!(k, EventKind::RunFinished { .. })));
}

#[test]
fn a_run_with_no_repository_writes_a_place_only_when_a_computer_is_known() {
    let log = Arc::new(Log::default());
    engine_over(Fake::saying(WorkspacePlace::default()), &log).run(&mission(false), &CancelToken::new()).unwrap();
    assert!(log.places().is_empty(), "{:?}", log.kinds());

    let log = Arc::new(Log::default());
    // A repository named by the caller is not enough without a repository to work in.
    let named = engine_over(Fake::saying(WorkspacePlace::default()), &log).with_place(PlaceHint { repository: Some(nika()), machine: None });
    named.run(&mission(false), &CancelToken::new()).unwrap();
    assert!(log.places().is_empty(), "{:?}", log.kinds());

    let log = Arc::new(Log::default());
    let on_a_mac = engine_over(Fake::saying(WorkspacePlace::default()), &log).with_place(PlaceHint { repository: None, machine: Some(mac()) });
    on_a_mac.run(&mission(false), &CancelToken::new()).unwrap();
    assert_eq!(
        log.places(),
        vec![EventKind::PlaceRecorded { repository: None, machine: Some(mac()), base_ref: None, target: None, target_commit: None }]
    );
}

// ------------------------------------------------------------------ the sink wrapper

fn started(spec: &MissionSpec) -> EventKind {
    EventKind::RunStarted { title: spec.title.clone(), repo: spec.repo.clone(), phases: Vec::new(), spec: spec.clone(), effort_recorded: false }
}

fn ready() -> EventKind {
    EventKind::WorkspaceReady { path: "/w".into(), branch: "nk/run_t".into(), base_commit: "abc1234".into() }
}

#[test]
fn a_run_whose_log_already_has_its_place_does_not_write_a_second_one() {
    let log = Arc::new(Log::default());
    let hint = Arc::new(Mutex::new(PlaceHint { repository: Some(nika()), machine: Some(mac()) }));
    let sink = PlacingSink::wrap(log.clone(), Fake::saying(lands()), hint, Some(mission(true)), true);
    sink.emit(None, None, ready()).unwrap();
    assert!(log.places().is_empty());
}

#[test]
fn a_resumed_run_that_never_had_a_workspace_writes_its_place_when_it_makes_one_now() {
    let log = Arc::new(Log::default());
    let hint = Arc::new(Mutex::new(PlaceHint::default()));
    // The run's `RunStarted` is already in the old log, so the wrapper is given its mission.
    let sink = PlacingSink::wrap(log.clone(), Fake::saying(lands()), hint, Some(mission(true)), false);
    sink.emit(None, None, ready()).unwrap();
    sink.emit(None, None, ready()).unwrap();
    assert_eq!(log.places().len(), 1, "once, even if the workspace were announced twice");
}

#[test]
fn the_wrapper_learns_the_mission_from_the_run_started_event_it_sees() {
    let log = Arc::new(Log::default());
    let hint = Arc::new(Mutex::new(PlaceHint::default()));
    let spec = mission(true);
    let sink = PlacingSink::wrap(log.clone(), Fake::saying(lands()), hint, None, false);
    sink.emit(None, None, started(&spec)).unwrap();
    sink.emit(None, None, ready()).unwrap();
    assert_eq!(log.places().len(), 1);
}

// ------------------------------------- a log written before the place came first

/// The old log of a run that died after its workspace was ready and before its place was written
/// (the order of rounds 1 and 2: the workspace first).
fn log_of_a_run_that_died_after_the_workspace(with_place: bool) -> Vec<Event> {
    let run = RunId::from("run_t");
    let spec = mission(true);
    let mut kinds = vec![
        started(&spec),
        EventKind::WorkspaceReady { path: std::env::temp_dir(), branch: "nk/run_t".into(), base_commit: "abc1234".into() },
    ];
    if with_place {
        kinds.push(EventKind::PlaceRecorded {
            repository: None,
            machine: None,
            base_ref: Some("lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        });
    }
    kinds.into_iter().enumerate().map(|(i, kind)| Event { seq: i as u64 + 1, at_ms: 1_000 + i as u64, run: run.clone(), phase: None, attempt: None, kind }).collect()
}

#[test]
fn a_resumed_run_whose_log_has_a_workspace_and_no_place_writes_the_place_then() {
    let old = log_of_a_run_that_died_after_the_workspace(false);
    let log = Arc::new(Log::default());
    let fake = Fake::saying(lands());
    let engine = engine_over(fake.clone(), &log).with_place(PlaceHint { repository: Some(nika()), machine: Some(mac()) });

    engine.resume(&old, log.clone(), PathBuf::from("/x/events.jsonl"), &CancelToken::new()).unwrap();

    let kinds = log.kinds();
    assert_eq!(log.places().len(), 1, "the place that the crash lost is written now: {kinds:?}");
    assert_eq!(
        log.places()[0],
        EventKind::PlaceRecorded {
            repository: Some(nika()),
            machine: Some(mac()),
            base_ref: Some("origin/lead/trunk".into()),
            target: Some("lead/trunk".into()),
            target_commit: Some("a1b2c3d".into()),
        }
    );
    // The resume note stays the first thing written, and the place follows it at once.
    assert!(matches!(&kinds[0], EventKind::Note { message, .. } if message == "resumed after interruption"), "{kinds:?}");
    assert!(matches!(kinds[1], EventKind::PlaceRecorded { .. }), "{kinds:?}");
    assert_eq!(*fake.asked.lock().unwrap(), 1, "asked once");
    assert!(!kinds.iter().any(|k| matches!(k, EventKind::WorkspaceReady { .. })), "no second workspace: {kinds:?}");
    assert!(kinds.iter().any(|k| matches!(k, EventKind::RunFinished { .. })));
}

#[test]
fn a_resumed_run_whose_log_already_has_its_place_writes_no_second_one() {
    let old = log_of_a_run_that_died_after_the_workspace(true);
    let log = Arc::new(Log::default());
    let fake = Fake::saying(lands());
    let engine = engine_over(fake.clone(), &log).with_place(PlaceHint { repository: Some(nika()), machine: Some(mac()) });

    engine.resume(&old, log.clone(), PathBuf::from("/x/events.jsonl"), &CancelToken::new()).unwrap();

    assert!(log.places().is_empty(), "{:?}", log.kinds());
    assert_eq!(*fake.asked.lock().unwrap(), 0, "the workspace maker is not asked again");
}

#[test]
fn a_resumed_run_whose_workspace_cannot_say_still_gets_a_warning_and_what_the_caller_said() {
    let old = log_of_a_run_that_died_after_the_workspace(false);
    let log = Arc::new(Log::default());
    let engine = engine_over(Fake::failing("git said no"), &log).with_place(PlaceHint { repository: None, machine: Some(mac()) });

    engine.resume(&old, log.clone(), PathBuf::from("/x/events.jsonl"), &CancelToken::new()).unwrap();

    let kinds = log.kinds();
    assert!(kinds.iter().any(|k| matches!(k, EventKind::Note { level: Level::Warn, message } if message.contains("git said no"))), "{kinds:?}");
    assert_eq!(
        log.places(),
        vec![EventKind::PlaceRecorded { repository: None, machine: Some(mac()), base_ref: None, target: None, target_commit: None }]
    );
    assert!(kinds.iter().any(|k| matches!(k, EventKind::RunFinished { .. })), "the run went on");
}
