//! A check is told where its own phase started (`NK_PHASE_BASE`) as well
//! as where the mission started (`NK_BASE`). In a mission of several phases a later phase's check
//! against `NK_BASE` also sees what the earlier phases changed, and can pass before the phase has
//! done anything. `NK_PHASE_BASE` is the commit the workspace was at when the phase started: the
//! mission's base for the first phase, the commit of the last recorded change before the phase
//! started for a later one, and the same after a rework and after a resume (it is worked out
//! from the log).

use super::*;
use crate::prompt::{PromptInput, build_prompt_with_bases};

/// Commits that can be told apart: every `record` that finds a change makes the next one, `c1`, `c2`, ...
struct Counting {
    inner: Arc<FakeWorkspaces>,
    made: AtomicUsize,
}

impl Workspaces for Counting {
    fn prepare(&self, run: &RunId, spec: &MissionSpec) -> Outcome<Workspace> {
        self.inner.prepare(run, spec)
    }
    fn record(&self, workspace: &Workspace, message: &str) -> Outcome<Option<Change>> {
        Ok(self.inner.record(workspace, message)?.map(|change| Change { commit: format!("c{}", self.made.fetch_add(1, Ordering::SeqCst) + 1), ..change }))
    }
    fn release(&self, workspace: &Workspace, discard: bool) -> Outcome<()> {
        self.inner.release(workspace, discard)
    }
    fn discard_changes(&self, workspace: &Workspace) -> Outcome<bool> {
        self.inner.discard_changes(workspace)
    }
    fn tracked_changed(&self, workspace: &Workspace) -> Outcome<bool> {
        self.inner.tracked_changed(workspace)
    }
}

/// One check the checker was asked to run: its name, `NK_BASE` and `NK_PHASE_BASE`.
type Seen = (String, Option<String>, Option<String>);

/// Writes down the variables of every check it runs. It passes everything.
#[derive(Default)]
struct Recording {
    seen: Mutex<Vec<Seen>>,
}

impl Checker for Recording {
    fn run(&self, check: &CheckSpec, _: &Path, _: &CancelToken) -> Outcome<CheckResult> {
        self.seen.lock().unwrap().push((check.name.clone(), None, None));
        Ok(passing())
    }
    fn run_with(&self, check: &CheckSpec, _: &Path, _: &CancelToken, vars: &[(&str, &str)], _: &dyn Fn(u32, u64, u64) -> Outcome<()>) -> Outcome<CheckResult> {
        let get = |name: &str| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_string());
        self.seen.lock().unwrap().push((check.name.clone(), get("NK_BASE"), get("NK_PHASE_BASE")));
        Ok(passing())
    }
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

fn checked(id: &str, deps: &[&str]) -> PhaseSpec {
    let mut p = work(id, deps);
    p.checks = vec![check(&format!("c-{id}"))];
    p
}

fn engine_over(h: &Harness, checker: Arc<dyn Checker>, sink: Arc<dyn EventSink>) -> Engine {
    let log = h.dir.path().join("events.jsonl");
    let workspaces: Arc<dyn Workspaces> = Arc::new(Counting { inner: h.workspaces.clone(), made: AtomicUsize::new(0) });
    Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces,
        checker,
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    })
}

fn harness(fail_after: Option<usize>) -> Harness {
    let mut h = Harness::build(fail_after, None, true);
    h.policy.baseline = Baseline::Record;
    h
}

fn two_phases() -> MissionSpec {
    mission(vec![checked("one", &[]), checked("two", &["one"])])
}

#[test]
fn a_later_phases_checks_are_told_the_commit_the_earlier_phase_left_and_the_first_phase_the_mission_base() {
    let h = harness(None);
    let checker = Arc::new(Recording::default());
    engine_over(&h, checker.clone(), h.sink.clone()).run(&two_phases(), &CancelToken::new()).unwrap();
    let seen = checker.seen.lock().unwrap().clone();
    let expected: Vec<Seen> = vec![
        ("c-one".into(), some("base123"), some("base123")),
        ("c-one".into(), some("base123"), some("base123")),
        ("c-two".into(), some("base123"), some("c1")),
        ("c-two".into(), some("base123"), some("c1")),
    ];
    assert_eq!(seen, expected, "baseline and attempt checks of each phase, in order");
}

#[test]
fn a_phase_whose_earlier_phase_changed_nothing_starts_where_the_mission_started() {
    let h = harness(None);
    h.workspaces.changes.store(false, Ordering::SeqCst);
    let checker = Arc::new(Recording::default());
    engine_over(&h, checker.clone(), h.sink.clone()).run(&two_phases(), &CancelToken::new()).unwrap();
    let seen = checker.seen.lock().unwrap().clone();
    assert!(seen.iter().all(|(_, base, phase)| base.as_deref() == Some("base123") && phase.as_deref() == Some("base123")), "{seen:?}");
}

/// Runs `spec` on a harness whose log is cut after the `nth` event labelled `label`, and returns it.
fn dies_after(spec: &MissionSpec, label: &str, nth: usize) -> Harness {
    let dry = harness(None);
    engine_over(&dry, Arc::new(Recording::default()), dry.sink.clone()).run(spec, &CancelToken::new()).unwrap();
    let at = dry.seq().iter().enumerate().filter(|(_, s)| s.as_str() == label).map(|(i, _)| i).nth(nth);
    let at = at.unwrap_or_else(|| panic!("no event {label} #{nth} in {:?}", dry.seq()));
    let h = harness(Some(at + 1));
    let died = engine_over(&h, Arc::new(Recording::default()), h.sink.clone()).run(spec, &CancelToken::new()).unwrap_err();
    assert_eq!(died, Fault::io("disk full"));
    h
}

#[test]
fn a_resume_in_the_middle_of_the_second_phase_gives_its_checks_the_same_phase_base() {
    let spec = two_phases();
    let h = dies_after(&spec, "phase_started:two", 0);
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let checker = Arc::new(Recording::default());
    let engine = engine_over(&h, checker.clone(), sink.clone());
    let summary = engine.resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let seen = checker.seen.lock().unwrap().clone();
    assert!(!seen.is_empty() && seen.iter().all(|(name, _, _)| name == "c-two"), "only the second phase is run again: {seen:?}");
    for (name, base, phase_base) in &seen {
        assert_eq!(base.as_deref(), Some("base123"), "{name}");
        assert_eq!(phase_base.as_deref(), Some("c1"), "{name}: the commit the first phase left, read from the log, not the new run's own memory");
    }
}

#[test]
fn a_resume_before_the_second_phase_has_started_still_starts_it_from_the_last_recorded_change() {
    let spec = two_phases();
    let h = dies_after(&spec, "phase_finished:one", 0);
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let checker = Arc::new(Recording::default());
    engine_over(&h, checker.clone(), sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new()).unwrap();
    let seen = checker.seen.lock().unwrap().clone();
    assert!(!seen.is_empty() && seen.iter().all(|(name, _, phase_base)| name == "c-two" && phase_base.as_deref() == Some("c1")), "{seen:?}");
}

#[test]
fn restoring_a_log_gives_the_commit_each_started_phase_began_at_and_the_latest_commit() {
    let spec = two_phases();
    let h = dies_after(&spec, "attempt_started:two", 0);
    let restored = crate::resume::restore(&h.events(), 3).unwrap();
    assert_eq!(restored.phase_bases.get(&PhaseId::from("one")).map(String::as_str), Some("base123"));
    assert_eq!(restored.phase_bases.get(&PhaseId::from("two")).map(String::as_str), Some("c1"));
    assert_eq!(restored.head, "c1");
}

#[test]
fn a_rework_after_a_review_still_starts_from_the_start_of_that_phase() {
    let h = harness(None);
    // zero leaves c1; one starts from c1, its first attempt leaves c2; the review sends it back; the rework's
    // attempt leaves c3. The checks of one, in the rework as before it, are told c1: not c2, not c3.
    let spec = mission(vec![checked("zero", &[]), checked("one", &["zero"]), review("look", &["one"])]);
    h.worker.script("look", vec![Step::verdict(BLOCKED), Step::verdict(CLEAN)]);
    let checker = Arc::new(Recording::default());
    let summary = engine_over(&h, checker.clone(), h.sink.clone()).run(&spec, &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let seen = checker.seen.lock().unwrap().clone();
    let of_one: Vec<&Seen> = seen.iter().filter(|(name, _, _)| name == "c-one").collect();
    assert_eq!(of_one.len(), 3, "the baseline, the first attempt and the rework: {seen:?}");
    assert!(of_one.iter().all(|(_, base, phase)| base.as_deref() == Some("base123") && phase.as_deref() == Some("c1")), "{of_one:?}");
    assert!(h.seq().iter().filter(|s| s.as_str() == "phase_started:one").count() == 2, "the rework starts the phase again: {:?}", h.seq());
}

fn input_for<'a>(phase: &'a PhaseSpec) -> PromptInput<'a> {
    PromptInput {
        mission_title: "m",
        phase,
        persona: None,
        earlier: &[],
        last_failure: None,
        blockers: &[],
        base_commit: "abc123",
        workdir: Path::new("/w"),
        baseline: &[],
        unevidenced: &[],
        review_rules: None,
    }
}

#[test]
fn the_prompt_names_both_commits_when_they_differ_and_one_when_they_are_the_same() {
    let phase = work("two", &["one"]);
    let different = build_prompt_with_bases(&input_for(&phase), ReviewAccess::ReadOnly, "def456");
    assert!(
        different.contains("The work started from commit abc123; this phase started from commit def456. The checks see them as $NK_BASE and $NK_PHASE_BASE; in your own shell, write the commits themselves."),
        "{different}"
    );
    let same = build_prompt_with_bases(&input_for(&phase), ReviewAccess::ReadOnly, "abc123");
    assert!(same.contains("The work started from commit abc123. The checks see it as $NK_BASE; in your own shell, write the commit itself."), "{same}");
    assert!(!same.contains("NK_PHASE_BASE"), "{same}");
}

#[test]
fn the_worker_of_a_later_phase_is_told_both_commits() {
    let h = harness(None);
    engine_over(&h, Arc::new(Recording::default()), h.sink.clone()).run(&two_phases(), &CancelToken::new()).unwrap();
    let first = &h.worker.requests_for("one")[0].prompt;
    let second = &h.worker.requests_for("two")[0].prompt;
    assert!(first.contains("The work started from commit base123. The checks see it as $NK_BASE;"), "{first}");
    assert!(second.contains("this phase started from commit c1"), "{second}");
}
