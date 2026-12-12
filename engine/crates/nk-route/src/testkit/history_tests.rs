use crate::{files_named, history_from_events, load_history};
use nk_core::{
    AttemptResult, Event, EventKind, MissionSpec, PhaseId, PhaseKind, PhaseSpec, RunId, Runtime, Tier, Usage, WorkerExit,
};

fn spec_phase(id: &str, kind: PhaseKind, tier: Option<Tier>, depends: &[&str]) -> PhaseSpec {
    PhaseSpec {
        id: id.into(),
        kind,
        objective: format!("Change src/{id}.rs and Cargo.toml"),
        persona: Some("builder".to_string()),
        skills: vec![],
        depends: depends.iter().map(|d| PhaseId::from(*d)).collect(),
        runtime: None,
        tier,
        checks: vec![],
        max_attempts: None,
        timeout_secs: None,
    }
}

/// Builds a log's events with gapless `seq` and increasing time.
struct Log {
    run: RunId,
    events: Vec<Event>,
}

impl Log {
    fn new(spec: &MissionSpec) -> Self {
        let mut log = Log { run: RunId::new(1_000, 1), events: Vec::new() };
        let phases = spec.phases.iter().map(|p| p.id.clone()).collect();
        let kind = EventKind::RunStarted { title: spec.title.clone(), repo: spec.repo.clone(), phases, spec: spec.clone(), effort_recorded: false };
        log.push(None, None, kind);
        log
    }

    fn push(&mut self, phase: Option<&str>, attempt: Option<u32>, kind: EventKind) {
        let seq = self.events.len() as u64 + 1;
        self.events.push(Event {
            seq,
            at_ms: 1_000_000 + seq * 1_000,
            run: self.run.clone(),
            phase: phase.map(PhaseId::from),
            attempt,
            kind,
        });
    }

    fn start(&mut self, phase: &str, kind: PhaseKind) {
        self.push(Some(phase), None, EventKind::PhaseStarted { kind });
    }

    fn begin(&mut self, phase: &str, n: u32, tier: Tier, model: &str) {
        self.push(Some(phase), Some(n), EventKind::AttemptStarted { runtime: Runtime::Claude, model: model.into(), tier, effort: None });
    }

    fn end(&mut self, phase: &str, n: u32, exit: WorkerExit, cost: Option<f64>) {
        let usage = Usage { cost_usd: cost, ..Usage::default() };
        let result = AttemptResult { exit, usage, session: None, final_text: String::new() };
        self.push(Some(phase), Some(n), EventKind::AttemptFinished { result });
    }

    fn check(&mut self, phase: &str, n: u32, passed: bool) {
        let kind = EventKind::CheckFinished {
            check: "tests".into(),
            passed,
            exit_code: Some(i32::from(!passed)),
            duration_ms: 10,
            output_tail: String::new(),
            place: None,
        };
        self.push(Some(phase), Some(n), kind);
    }
}

fn mission() -> MissionSpec {
    MissionSpec {
        title: "Two phases".to_string(),
        repo: Some("/work/repo".into()),
        base: None,
        allow_unchecked: false,
        phases: vec![
            spec_phase("build", PhaseKind::Work, Some(Tier::Work), &[]),
            spec_phase("review", PhaseKind::Review, None, &["build"]),
        ],
    }
}

/// A work phase that fails its check on `work`, passes on `think`, then a review that passes.
/// Attempts are numbered per phase, as the engine numbers them.
fn retried_run() -> Vec<Event> {
    let mut log = Log::new(&mission());
    log.start("build", PhaseKind::Work);
    log.begin("build", 1, Tier::Work, "sonnet");
    log.end("build", 1, WorkerExit::Completed, Some(0.05));
    log.check("build", 1, false);
    log.begin("build", 2, Tier::Think, "opus");
    log.end("build", 2, WorkerExit::Completed, Some(0.15));
    log.check("build", 2, true);
    log.start("review", PhaseKind::Review);
    log.begin("review", 1, Tier::Think, "opus");
    log.end("review", 1, WorkerExit::Completed, Some(0.10));
    log.push(
        Some("review"),
        Some(1),
        EventKind::ReviewFinished { passed: true, blockers: vec![], warnings: vec![], earlier: vec![], open_in_work: vec![], open_elsewhere: vec![] },
    );
    log.events
}

#[test]
fn a_retried_work_phase_keeps_every_attempt_and_the_first_is_the_sample() {
    let phases = history_from_events(&retried_run());
    assert_eq!(phases.len(), 2);
    let build = &phases[0];
    assert_eq!((build.phase.as_str(), build.kind, build.runtime), ("build", PhaseKind::Work, Runtime::Claude));
    assert_eq!(build.persona.as_deref(), Some("builder"));
    assert_eq!(build.repo.as_deref(), Some("/work/repo".as_ref()));
    assert_eq!(build.planner_tier, Tier::Work);
    assert_eq!(build.files_named, 2);
    let outcomes: Vec<_> = build.attempts.iter().map(|a| (a.tier, a.passed)).collect();
    assert_eq!(outcomes, [(Tier::Work, false), (Tier::Think, true)]);
    assert_eq!(build.attempts[0].model, "sonnet");
    assert!((build.attempts[0].cost_cents.unwrap_or(0.0) - 5.0).abs() < 1e-9);
}

#[test]
fn a_review_knows_the_tier_of_the_work_it_reviewed_and_passes_on_a_clean_verdict() {
    let phases = history_from_events(&retried_run());
    let review = &phases[1];
    assert_eq!(review.kind, PhaseKind::Review);
    assert_eq!(review.reviews_tier, Some(Tier::Think));
    // No tier written for the review: it takes the tier of its first attempt.
    assert_eq!(review.planner_tier, Tier::Think);
    assert!(review.attempts[0].passed);
}

#[test]
fn a_review_with_blockers_did_not_pass() {
    let mut events = retried_run();
    for event in &mut events {
        if let EventKind::ReviewFinished { passed, blockers, .. } = &mut event.kind {
            *passed = false;
            blockers.push("missing a test".to_string());
        }
    }
    assert!(!history_from_events(&events)[1].attempts[0].passed);
}

#[test]
fn a_worker_that_crashed_is_a_failed_attempt_even_with_no_failed_check() {
    let mut log = Log::new(&mission());
    log.start("build", PhaseKind::Work);
    log.begin("build", 1, Tier::Work, "sonnet");
    log.end("build", 1, WorkerExit::Crashed { exit_code: Some(1), detail: "boom".to_string() }, None);
    let phases = history_from_events(&log.events);
    assert!(!phases[0].attempts[0].passed);
    assert_eq!(phases[0].attempts[0].cost_cents, None);
}

#[test]
fn a_phase_sent_back_after_a_review_is_not_a_second_sample() {
    let mut log = Log::new(&mission());
    log.start("build", PhaseKind::Work);
    log.begin("build", 1, Tier::Work, "sonnet");
    log.end("build", 1, WorkerExit::Completed, Some(0.05));
    log.check("build", 1, true);
    // The review found blockers and the engine started the work phase again.
    log.start("build", PhaseKind::Work);
    log.begin("build", 2, Tier::Work, "sonnet");
    log.end("build", 2, WorkerExit::Completed, Some(0.05));
    log.check("build", 2, true);
    let phases = history_from_events(&log.events);
    assert_eq!(phases.len(), 1);
    assert_eq!(phases[0].attempts.len(), 2);
}

#[test]
fn an_interrupted_attempt_is_not_evidence() {
    // The second attempt never finished: only the first counts.
    let mut log = Log::new(&mission());
    log.start("build", PhaseKind::Work);
    log.begin("build", 1, Tier::Work, "sonnet");
    log.end("build", 1, WorkerExit::Completed, Some(0.05));
    log.check("build", 1, false);
    log.begin("build", 2, Tier::Think, "opus");
    assert_eq!(history_from_events(&log.events)[0].attempts.len(), 1);

    // The first attempt never finished: the phase is left out.
    let mut log = Log::new(&mission());
    log.start("build", PhaseKind::Work);
    log.begin("build", 1, Tier::Work, "sonnet");
    assert!(history_from_events(&log.events).is_empty());
}

#[test]
fn a_log_with_no_run_started_gives_no_history() {
    assert!(history_from_events(&[]).is_empty());
    assert!(history_from_events(&retried_run()[1..]).is_empty());
}

#[test]
fn files_are_counted_once_and_numbers_and_addresses_are_not_files() {
    assert_eq!(files_named("Edit src/lib.rs and main.go, bump to 3.5, i.e. now"), 2);
    assert_eq!(files_named("Fix `src/lib.rs`, then src/lib.rs again"), 1);
    assert_eq!(files_named("Read https://example.com/docs and v1.2"), 0);
    assert_eq!(files_named("Update crates/nk-core (the types)"), 1);
    assert_eq!(files_named(""), 0);
}

fn write_log(dir: &std::path::Path, run: &str, events: &[Event]) {
    let folder = dir.join(run);
    std::fs::create_dir_all(&folder).unwrap();
    let lines: Vec<String> = events.iter().map(|e| serde_json::to_string(e).unwrap()).collect();
    std::fs::write(folder.join("events.jsonl"), lines.join("\n") + "\n").unwrap();
}

#[test]
fn a_runs_folder_is_read_through_nk_log_and_a_bad_log_is_listed_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    write_log(dir.path(), "run_a", &retried_run());
    // A log with a gap in its sequence numbers.
    let mut gapped = retried_run();
    gapped.remove(2);
    write_log(dir.path(), "run_b", &gapped);
    // A folder with no log, and a stray file, are ignored.
    std::fs::create_dir_all(dir.path().join("run_c")).unwrap();
    std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();

    let loaded = load_history(dir.path()).unwrap();
    assert_eq!(loaded.phases.len(), 2);
    assert_eq!(loaded.skipped.len(), 1);
    assert_eq!(loaded.skipped[0].0, "run_b");
    assert!(loaded.phases[0].at_ms <= loaded.phases[1].at_ms);
}

#[test]
fn a_runs_folder_that_does_not_exist_is_an_empty_history() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = load_history(dir.path().join("nothing-here")).unwrap();
    assert!(loaded.phases.is_empty() && loaded.skipped.is_empty());
}
