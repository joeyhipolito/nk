//! Test helpers: build run logs through `nk-log` in a temp folder, with timestamps the test
//! controls. `RunLog` stamps events with the real clock, so after writing, the log is read
//! back and each event's `at_ms` is set to the scripted time.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub use nk_core::{
    EventKind, FailReason, HumanAnswer, HumanAsk, Level, MissionSpec, PhaseId, PhaseKind, PhaseOutcome, PhaseSpec,
    RunId, RunOutcome, Runtime, Tier, Usage, WorkerExit,
};
use nk_core::{AttemptResult, EventSink};

use nk_log::{RunLog, read_events};

/// A scripted run: events with the time each happened.
pub struct Script {
    run: RunId,
    t: u64,
    items: Vec<(u64, Option<PhaseId>, Option<u32>, EventKind)>,
    spec: Option<MissionSpec>,
    started: HashSet<String>,
    /// The `base` of the mission, set by [`Script::based_on`] before `start`.
    base: Option<String>,
}

impl Script {
    pub fn new(n: u32, start_ms: u64) -> Self {
        Self { run: RunId::new(start_ms, n), t: start_ms, items: Vec::new(), spec: None, started: HashSet::new(), base: None }
    }

    /// The mission starts from the branch of another run, `nk/<run>`: this run is a follow-up of it. Call before `start`.
    pub fn based_on(&mut self, run: &str) -> &mut Self {
        self.base = Some(format!("nk/{run}"));
        self
    }

    pub fn run_id(&self) -> String {
        self.run.to_string()
    }

    /// Moves the clock on.
    pub fn advance(&mut self, ms: u64) -> &mut Self {
        self.t += ms;
        self
    }

    fn push(&mut self, phase: Option<&str>, attempt: Option<u32>, kind: EventKind) {
        self.items.push((self.t, phase.map(PhaseId::from), attempt, kind));
    }

    /// `RunStarted`. Each phase is `(id, kind, persona)`.
    pub fn start(&mut self, title: &str, repo: Option<&str>, phases: &[(&str, PhaseKind, Option<&str>)]) -> &mut Self {
        let specs: Vec<PhaseSpec> = phases
            .iter()
            .map(|(id, kind, persona)| PhaseSpec {
                id: PhaseId::from(*id),
                kind: *kind,
                objective: format!("do {id}"),
                persona: persona.map(str::to_string),
                skills: Vec::new(),
                depends: Vec::new(),
                runtime: None,
                tier: None,
                checks: Vec::new(),
                max_attempts: None,
                timeout_secs: None,
            })
            .collect();
        let spec = MissionSpec {
            title: title.to_string(),
            repo: repo.map(PathBuf::from),
            base: self.base.clone(),
            allow_unchecked: true,
            phases: specs,
        };
        self.push(
            None,
            None,
            EventKind::RunStarted {
                title: title.to_string(),
                repo: spec.repo.clone(),
                phases: spec.phases.iter().map(|p| p.id.clone()).collect(),
                spec: spec.clone(),
                effort_recorded: false,
            },
        );
        self.spec = Some(spec);
        self
    }

    fn ensure_started(&mut self, phase: &str) {
        if self.started.insert(phase.to_string()) {
            let kind = self
                .spec
                .as_ref()
                .and_then(|s| s.phases.iter().find(|p| p.id.as_str() == phase))
                .map_or(PhaseKind::Work, |p| p.kind);
            self.push(Some(phase), None, EventKind::PhaseStarted { kind });
        }
    }

    pub fn attempt_started(&mut self, phase: &str, attempt: u32, model: &str, tier: Tier) -> &mut Self {
        self.ensure_started(phase);
        let kind = EventKind::AttemptStarted { runtime: Runtime::Claude, model: model.to_string(), tier, effort: None };
        self.push(Some(phase), Some(attempt), kind);
        self
    }

    fn attempt_finished(&mut self, phase: &str, attempt: u32, cost: Option<f64>, input: u64, output: u64) {
        let result = AttemptResult {
            exit: WorkerExit::Completed,
            usage: Usage {
                provider: "claude".into(),
                model: "m".into(),
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: cost,
            },
            session: None,
            final_text: "done".into(),
        };
        self.push(Some(phase), Some(attempt), EventKind::AttemptFinished { result });
    }

    fn check(&mut self, phase: &str, attempt: u32, name: &str, passed: bool) {
        self.push(Some(phase), Some(attempt), EventKind::CheckStarted { check: name.into(), argv: vec!["true".into()] });
        let kind = EventKind::CheckFinished {
            check: name.into(),
            passed,
            exit_code: Some(i32::from(!passed)),
            duration_ms: 5,
            output_tail: String::new(),
            place: None,
        };
        self.push(Some(phase), Some(attempt), kind);
    }

    /// An attempt that completes and passes its one check, taking `dur_ms`.
    pub fn work_ok_attempt(&mut self, phase: &str, attempt: u32, model: &str, tier: Tier, cost: Option<f64>, dur_ms: u64) -> &mut Self {
        self.attempt_started(phase, attempt, model, tier);
        self.advance(dur_ms);
        self.attempt_finished(phase, attempt, cost, 1_000, 200);
        self.check(phase, attempt, "tests", true);
        self
    }

    /// A whole work phase that passes on its first attempt, with the given tokens.
    #[allow(clippy::too_many_arguments)]
    pub fn work_ok(&mut self, phase: &str, model: &str, tier: Tier, cost: Option<f64>, dur_ms: u64, input: u64, output: u64) -> &mut Self {
        self.attempt_started(phase, 1, model, tier);
        self.advance(dur_ms);
        self.attempt_finished(phase, 1, cost, input, output);
        self.check(phase, 1, "tests", true);
        self.pass_phase(phase);
        self
    }

    /// An attempt that completes but fails the named check. The phase is left running.
    pub fn work_failed_check(&mut self, phase: &str, attempt: u32, model: &str, tier: Tier, cost: Option<f64>, check: &str) -> &mut Self {
        self.attempt_started(phase, attempt, model, tier);
        self.advance(1_000);
        self.attempt_finished(phase, attempt, cost, 1_000, 200);
        self.check(phase, attempt, check, false);
        self
    }

    /// A review that passes, taking `dur_ms`.
    pub fn review_pass(&mut self, phase: &str, model: &str, tier: Tier, cost: Option<f64>, dur_ms: u64) -> &mut Self {
        self.attempt_started(phase, 1, model, tier);
        self.advance(dur_ms);
        self.attempt_finished(phase, 1, cost, 1_000, 200);
        let kind = EventKind::ReviewFinished {
            passed: true,
            blockers: Vec::new(),
            warnings: Vec::new(),
            earlier: Vec::new(),
            open_in_work: Vec::new(),
            open_elsewhere: Vec::new(),
        };
        self.push(Some(phase), Some(1), kind);
        self.pass_phase(phase);
        self
    }

    /// A review of a fix that passes and leaves findings open: `in_work` in the run's work, `elsewhere` in code it did not change.
    pub fn review_pass_open(&mut self, phase: &str, in_work: &[&str], elsewhere: &[&str]) -> &mut Self {
        self.attempt_started(phase, 1, "sonnet", Tier::Work);
        self.advance(1_000);
        self.attempt_finished(phase, 1, Some(0.1), 1_000, 200);
        let texts = |list: &[&str]| list.iter().map(|t| t.to_string()).collect::<Vec<String>>();
        let kind = EventKind::ReviewFinished {
            passed: true,
            blockers: Vec::new(),
            warnings: Vec::new(),
            earlier: Vec::new(),
            open_in_work: texts(in_work),
            open_elsewhere: texts(elsewhere),
        };
        self.push(Some(phase), Some(1), kind);
        self.pass_phase(phase);
        self
    }

    /// A review that lists blockers. The phase is left running (the work will be redone).
    pub fn review_blocked(&mut self, phase: &str, model: &str, tier: Tier, cost: Option<f64>, blockers: &[&str]) -> &mut Self {
        self.attempt_started(phase, 1, model, tier);
        self.advance(1_000);
        self.attempt_finished(phase, 1, cost, 1_000, 200);
        let kind = EventKind::ReviewFinished {
            passed: false,
            blockers: blockers.iter().map(|b| b.to_string()).collect(),
            warnings: Vec::new(),
            earlier: Vec::new(),
            open_in_work: Vec::new(),
            open_elsewhere: Vec::new(),
        };
        self.push(Some(phase), Some(1), kind);
        self
    }

    pub fn pass_phase(&mut self, phase: &str) -> &mut Self {
        self.push(Some(phase), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        self
    }

    pub fn fail_phase(&mut self, phase: &str, why: FailReason) -> &mut Self {
        self.ensure_started(phase);
        self.push(Some(phase), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why } });
        self
    }

    pub fn ask(&mut self, phase: &str, id: &str, title: &str) -> &mut Self {
        let ask = HumanAsk { ask_id: id.into(), title: title.into(), detail: String::new(), options: vec!["yes".into(), "no".into()] };
        self.push(Some(phase), None, EventKind::HumanAsked { ask });
        self
    }

    pub fn answer(&mut self, phase: &str, id: &str, text: &str) -> &mut Self {
        let answer = HumanAnswer { ask_id: id.into(), answer: text.into(), by: "joan".into() };
        self.push(Some(phase), None, EventKind::HumanAnswered { answer });
        self
    }

    pub fn note(&mut self, phase: Option<&str>, level: Level, message: &str) -> &mut Self {
        self.push(phase, None, EventKind::Note { level, message: message.into() });
        self
    }

    pub fn finish(&mut self, outcome: RunOutcome) -> &mut Self {
        self.push(None, None, EventKind::RunFinished { outcome });
        self
    }

    /// Writes the run through `RunLog` into `runs_dir`, then sets the scripted times.
    /// Returns the path of its `events.jsonl`.
    pub fn write(&self, runs_dir: &Path) -> PathBuf {
        let log = RunLog::create(runs_dir, &self.run).unwrap();
        for (_, phase, attempt, kind) in &self.items {
            log.emit(phase.as_ref(), *attempt, kind.clone()).unwrap();
        }
        let path = log.path().to_path_buf();
        drop(log);
        let mut events = read_events(&path).unwrap();
        let mut text = String::new();
        for (event, item) in events.iter_mut().zip(&self.items) {
            event.at_ms = item.0;
            text.push_str(&serde_json::to_string(event).unwrap());
            text.push('\n');
        }
        fs::write(&path, text).unwrap();
        path
    }
}

/// A one-phase run on `repo` that starts at `start_ms`, lasts exactly `dur_ms` and ends as
/// asked. Written into `runs_dir`.
pub fn quick_run(runs_dir: &Path, n: u32, start_ms: u64, repo: Option<&str>, dur_ms: u64, cost: Option<f64>, accepted: bool) -> String {
    let mut s = Script::new(n, start_ms);
    s.start("quick", repo, &[("work", PhaseKind::Work, Some("senior-backend-engineer"))]);
    if accepted {
        s.work_ok("work", "sonnet", Tier::Work, cost, dur_ms, 1_000, 200);
        s.finish(RunOutcome::Accepted);
    } else {
        s.work_failed_check("work", 1, "sonnet", Tier::Work, cost, "tests");
        s.advance(dur_ms.saturating_sub(1_000));
        let why = FailReason::CheckFailed { check: "tests".into() };
        s.fail_phase("work", why.clone());
        s.finish(RunOutcome::Failed { phase: Some("work".into()), why });
    }
    s.write(runs_dir);
    s.run_id()
}

/// Every file under `dir` with its size, sorted, to prove nothing changed.
pub fn snapshot_names(dir: &Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((path.display().to_string(), fs::metadata(&path).unwrap().len()));
            }
        }
    }
    out.sort();
    out
}
