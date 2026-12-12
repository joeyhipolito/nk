//! The serve loop with a fake planner and a fake runner, for the live check in
//! `crates/nk-crew/live/live.sh`. It spends no money and starts no agent: the planner writes
//! a canned mission around the request, and the runner only reports a short run into Nanika
//! through the reporter it is given.
//!
//! Settings come from the environment: `LIVE_CREW_BIN`, `CREW_SERVER` and `CREW_TOKEN` (the
//! agent's), `LIVE_AGENT` (its username), `LIVE_STATE` (the state file), `LIVE_WORK_DIR`
//! (where run logs go) and `LIVE_STOP_FILE` (the loop stops when this file appears).

use nk_core::{CancelToken, Event, EventKind, Fault, HumanGate, MissionRunner, MissionSpec, Outcome, PhaseKind, PhaseOutcome, Reporter, RunId, RunOutcome, RunSummary, Usage, now_ms};
use nk_plan::{Plan, PlanRequest};
use nk_serve::{ServeConfig, serve};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

fn setting(name: &str) -> Outcome<String> {
    std::env::var(name).map_err(|_| Fault::invalid(format!("{name} is not set")))
}

/// A canned plan around the request.
fn plan(request: &PlanRequest, _cancel: &CancelToken) -> Outcome<Plan> {
    let goal: String = request.goal.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = format!("PHASE: build | OBJECTIVE: {goal} | CHECK: test -f built.txt");
    let spec = MissionSpec { title: "Live fake plan".into(), repo: request.repo.clone(), base: None, allow_unchecked: false, phases: vec![] };
    Ok(Plan { spec, text, tries: 1, usage: Usage::default(), concerns: vec!["this plan was made by the live check's fake planner".into()] })
}

/// A runner that reports one short, passing run.
struct LiveRunner {
    reporter: Arc<dyn Reporter>,
    work_dir: PathBuf,
    counter: Arc<AtomicU32>,
}

impl MissionRunner for LiveRunner {
    fn run(&self, spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
        let run = RunId::new(now_ms(), self.counter.fetch_add(1, Ordering::SeqCst));
        let seq = AtomicU32::new(0);
        let emit = |phase: Option<&str>, kind: EventKind| {
            let event = Event {
                seq: u64::from(seq.fetch_add(1, Ordering::SeqCst)) + 1,
                at_ms: now_ms(),
                run: run.clone(),
                phase: phase.map(Into::into),
                attempt: None,
                kind,
            };
            self.reporter.on_event(&event);
            event
        };
        emit(None, EventKind::RunStarted { title: spec.title.clone(), repo: spec.repo.clone(), phases: vec!["build".into()], spec: spec.clone(), effort_recorded: false });
        let branch = format!("nk/{run}");
        let workspace = emit(None, EventKind::WorkspaceReady { path: self.work_dir.join(run.as_str()), branch, base_commit: "0123abc".into() });
        emit(Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work });
        std::thread::sleep(Duration::from_millis(300));
        emit(Some("build"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        emit(None, EventKind::RunFinished { outcome: RunOutcome::Accepted });
        let log_path = self.work_dir.join(format!("{run}.jsonl"));
        let line = serde_json::to_string(&workspace).map_err(|e| Fault::internal(e.to_string()))?;
        std::fs::write(&log_path, format!("{line}\n")).map_err(|e| Fault::io(format!("cannot write {}: {e}", log_path.display())))?;
        Ok(RunSummary { run, outcome: RunOutcome::Accepted, duration_ms: 300, cost_usd: Some(0.0), attempts: 1, log_path })
    }
}

fn main() -> Result<(), Fault> {
    let mut config = ServeConfig::new(setting("LIVE_CREW_BIN")?, setting("LIVE_AGENT")?, setting("LIVE_STATE")?);
    config.server = Some(setting("CREW_SERVER")?);
    config.token = Some(setting("CREW_TOKEN")?);
    config.poll_interval = Duration::from_millis(500);
    config.retry_pause = Duration::from_millis(500);
    let work_dir = PathBuf::from(setting("LIVE_WORK_DIR")?);
    let stop_file = PathBuf::from(setting("LIVE_STOP_FILE")?);

    let cancel = CancelToken::new();
    let watcher = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            while !stop_file.exists() {
                std::thread::sleep(Duration::from_millis(100));
            }
            cancel.cancel();
        })
    };

    let counter = Arc::new(AtomicU32::new(0));
    let runner = move |reporter: Arc<dyn Reporter>, _gate: Arc<dyn HumanGate>| -> Outcome<Arc<dyn MissionRunner>> {
        Ok(Arc::new(LiveRunner { reporter, work_dir: work_dir.clone(), counter: Arc::clone(&counter) }))
    };
    // The loop hands the planner a `PlanAsk` (the request and a triage size); this fake one
    // only needs the request, which the ask dereferences to. Triage is off in this check.
    let result = serve(&config, &|ask, cancel| plan(ask, cancel), &runner, &|line| eprintln!("serve: {line}"), &cancel);
    let _ = watcher.join();
    result
}
