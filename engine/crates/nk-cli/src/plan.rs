//! `nk plan`: turn a sentence into a mission file with `nk-plan`. It never runs the mission.

use crate::fmt;
use crate::places::{Places, persona_names};
use crate::sandbox::SandboxFlags;
use crate::wiring::{SinkSlot, install_ctrl_c, policy, sandboxed_worker_config, stderr_line};
use nk_core::{CancelToken, Event, EventKind, EventSink, FaultKind, Level, Outcome, PhaseId, Runtime, RunId, Tier, now_ms};
use nk_plan::{Plan, PlanRequest, plan_mission};
use nk_worker::{ProcessWorker, WorkerConfig};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// What `nk plan` was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlanArgs {
    pub goal: String,
    pub repo: Option<PathBuf>,
    pub runtime: Option<Runtime>,
    pub out: Option<PathBuf>,
}

/// The configuration of the worker `nk plan` and `nk adopt` start. It is built through the same
/// wiring as a mission's workers ([`sandboxed_worker_config`]): the sandbox is on unless
/// `NK_SANDBOX` says otherwise, `NK_READABLE`, `NK_HIDE` and `NK_PASS_ENV` are honoured, and the
/// hidden list is made again for the attempt from the home folder, so the person's other working
/// folders are not readable by the planner and its own repository stays readable when it is a
/// worktree. A warning the settings earned is printed. A bad `NK_*` setting is a `Fault::invalid`.
pub(crate) fn planning_worker_config(places: &Places) -> Outcome<WorkerConfig> {
    let env = |name: &str| std::env::var(name).ok();
    let settings = SandboxFlags::default().resolve(&env)?;
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    let (config, notes) = sandboxed_worker_config(places, &settings, home.as_deref(), cwd.as_deref())?;
    for note in &notes {
        stderr_line(&format!("warning: {note}"));
    }
    Ok(config)
}

/// An event sink for planning. A plan is not a run, so nothing is written to disk: events
/// get their numbers and times, and the planner's warnings (a rejected try) are shown.
pub(crate) struct PlanSink {
    run: RunId,
    seq: AtomicU64,
}

impl PlanSink {
    /// A sink for one planning job.
    pub(crate) fn new() -> Self {
        Self { run: RunId::from("plan"), seq: AtomicU64::new(0) }
    }
}

impl EventSink for PlanSink {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        if let EventKind::Note { level, message } = &kind
            && *level != Level::Info
        {
            stderr_line(&format!("plan: {message}"));
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Event { seq, at_ms: now_ms(), run: self.run.clone(), phase: phase.cloned(), attempt, kind })
    }
}

/// What is said on stderr after a plan: how it went, what a person should check, and where
/// it was saved.
pub(crate) fn summary_text(plan: &Plan, saved: Option<&Path>) -> String {
    let tries = if plan.tries == 1 { "1 try".to_string() } else { format!("{} tries", plan.tries) };
    let mut lines = vec![format!("planned in {tries}, {}", fmt::cost(plan.usage.cost_usd))];
    if plan.concerns.is_empty() {
        lines.push("no concerns".to_string());
    } else {
        lines.push(format!("{}:", fmt::count(plan.concerns.len(), "concern")));
        lines.extend(plan.concerns.iter().map(|c| format!("  - {c}")));
    }
    if let Some(path) = saved {
        lines.push(format!("saved to {}", path.display()));
    }
    lines.join("\n")
}

fn refuse(message: &str) -> i32 {
    stderr_line(&format!("nk: {message}"));
    crate::commands::EXIT_USAGE
}

/// Runs `nk plan`. Exit 0 when a mission was planned (concerns do not change that), 2 for
/// a bad request (empty goal, repo that is not a folder, an output file that already
/// exists, a bad price file), 130 if cancelled, 1 when the planner could not produce a
/// valid mission.
pub(crate) fn run_plan(args: PlanArgs, places: &Places) -> i32 {
    if args.goal.trim().is_empty() {
        return refuse("nk plan needs a goal, in quotes");
    }
    if let Some(repo) = &args.repo
        && !repo.is_dir()
    {
        return refuse(&format!("repo {} is not a folder", repo.display()));
    }
    if let Some(out) = &args.out
        && out.exists()
    {
        return refuse(&format!("{} already exists; choose another name or remove it", out.display()));
    }
    let config = match planning_worker_config(places) {
        Ok(config) => config,
        Err(fault) => return refuse(&fault.message),
    };
    let runtime = args.runtime.unwrap_or(Runtime::Claude);
    let mut request = PlanRequest::new(args.goal.clone());
    request.repo = args.repo.clone();
    request.runtime = runtime;
    request.tier = Tier::Think;
    request.model = policy(Some(runtime)).model(runtime, Tier::Think);
    request.personas = persona_names(&places.personas_dir);

    let cancel = CancelToken::new();
    let slot: SinkSlot = Arc::new(Mutex::new(None));
    install_ctrl_c(slot, cancel.clone());
    let plan = match plan_mission(&request, &ProcessWorker::new(config), &PlanSink::new(), &cancel) {
        Ok(plan) => plan,
        Err(fault) if fault.kind == FaultKind::Cancelled => return crate::commands::EXIT_CANCELLED,
        Err(fault) => {
            stderr_line(&format!("nk: could not plan a mission: {fault}"));
            return crate::commands::EXIT_FAILED;
        }
    };

    if let Some(out) = &args.out {
        let written = std::fs::OpenOptions::new().write(true).create_new(true).open(out).and_then(|mut file| file.write_all(plan.text.as_bytes()));
        if let Err(e) = written {
            stderr_line(&format!("nk: cannot save {}: {e}", out.display()));
            return crate::commands::EXIT_FAILED;
        }
    }
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(plan.text.as_bytes());
    let _ = stdout.flush();
    stderr_line(&summary_text(&plan, args.out.as_deref()));
    crate::commands::EXIT_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{MissionSpec, Usage};

    fn plan(tries: u32, cost: Option<f64>, concerns: &[&str]) -> Plan {
        Plan {
            spec: MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: false, phases: vec![] },
            text: "PHASE: a | OBJECTIVE: x | CHECK: true\n".into(),
            tries,
            usage: Usage { cost_usd: cost, ..Usage::default() },
            concerns: concerns.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn a_clean_first_try_plan_says_so() {
        assert_eq!(summary_text(&plan(1, Some(0.02), &[]), None), "planned in 1 try, $0.0200\nno concerns");
    }

    #[test]
    fn concerns_are_listed_and_a_missing_cost_is_not_zero() {
        let text = summary_text(&plan(3, None, &["no review", "weak check"]), None);
        assert_eq!(text, "planned in 3 tries, cost unknown\n2 concerns:\n  - no review\n  - weak check");
        assert!(summary_text(&plan(1, Some(0.0), &["x"]), None).contains("1 concern:\n"));
    }

    #[test]
    fn a_saved_plan_names_its_file() {
        let text = summary_text(&plan(1, Some(0.1), &[]), Some(Path::new("/m/mission.md")));
        assert!(text.ends_with("saved to /m/mission.md"), "{text}");
    }

    #[test]
    fn the_plan_sink_numbers_events_and_returns_them() {
        let sink = PlanSink::new();
        let first = sink.emit(None, None, EventKind::Note { level: Level::Info, message: "quiet".into() }).unwrap();
        let second = sink.emit(Some(&"plan".into()), Some(2), EventKind::WorkerText { text: "hi".into() }).unwrap();
        assert_eq!((first.seq, second.seq), (1, 2));
        assert_eq!(second.attempt, Some(2));
        assert_eq!(second.phase.as_ref().map(|p| p.as_str()), Some("plan"));
    }

    fn some_places() -> Places {
        Places {
            runs_dir: "/r".into(),
            worktrees_dir: "/w".into(),
            personas_dir: "/p".into(),
            skills_dirs: vec![],
            prices_file: None,
            claude_bin: "/nonexistent/claude".into(),
            codex_bin: "/nonexistent/codex".into(),
            nika_bin: "crew".into(),
            git_bin: "git".into(),
            gh_bin: "gh".into(),
        }
    }

    #[test]
    fn bad_requests_are_refused_before_any_worker_starts() {
        let places = some_places();
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("have.md");
        std::fs::write(&existing, "x").unwrap();
        let base = PlanArgs { goal: "do it".into(), repo: None, runtime: None, out: None };
        assert_eq!(run_plan(PlanArgs { goal: "  ".into(), ..base.clone() }, &places), 2);
        assert_eq!(run_plan(PlanArgs { repo: Some(dir.path().join("nope")), ..base.clone() }, &places), 2);
        assert_eq!(run_plan(PlanArgs { out: Some(existing.clone()), ..base }, &places), 2);
        assert_eq!(std::fs::read_to_string(existing).unwrap(), "x", "an existing file is never overwritten");
    }

    /// The planner and the adopter are configured like a mission's workers: the hidden list is
    /// made again for the attempt (a home folder to list), and the runs and worktrees folders are
    /// told to the config. A bare `worker_config` has neither, which is what left a planner working
    /// in a worktree with its own repository on the hidden list.
    #[test]
    fn the_planner_is_configured_through_the_same_wiring_as_a_missions_workers() {
        if std::env::var_os("HOME").is_none_or(|h| h.is_empty()) || std::env::var_os("NK_SANDBOX").is_some() {
            return; // the check is about the default wiring, which needs a home folder and no override
        }
        let places = some_places();
        let config = planning_worker_config(&places).unwrap();
        assert!(config.hidden_home.is_some(), "the hidden list is made again for every attempt");
        assert_eq!((config.runs_dir.as_deref(), config.worktrees_dir.as_deref()), (Some(Path::new("/r")), Some(Path::new("/w"))));
    }
}
