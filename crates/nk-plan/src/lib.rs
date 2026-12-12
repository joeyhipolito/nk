//! Turns a sentence into a mission file, and gives an old mission file the checks it lacks.
//!
//! [`plan_mission`] asks a read-only worker to look at a repo and write a mission in the
//! format `nk-spec` reads. The reply is parsed with `nk_spec::parse_mission` and its persona
//! names are checked against the ones on offer; if it is not acceptable the worker is asked
//! again with the complaint, up to a limit. [`adopt_mission`] does the same for a mission that
//! already exists but has no `CHECK` lines: the worker may add checks and change a phase's
//! kind, and nothing else, which [`differences`] enforces. [`concerns`] and
//! [`adoption_concerns`] then list what a person should look at before approving.
#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity))]

mod adopt;
mod adopt_concerns;
mod concerns;
mod git_asks;
mod pins;
mod prompt;
#[cfg(test)]
mod forms_tests;
mod proof;
mod reading;
mod reply;
mod self_proof;

pub use adopt::{AdoptRequest, adopt_mission, differences};
pub use adopt_concerns::adoption_concerns;
pub use concerns::concerns;
pub use pins::pin_concerns;
pub use reading::reading_concerns;

use nk_core::{
    CancelToken, EventKind, EventSink, Fault, FaultKind, Level, MissionSpec, Outcome, PhaseId, RunId, Runtime, Tier,
    Usage, WorkRequest, Worker, WorkerExit, now_ms,
};
use prompt::build_prompt;
pub(crate) use prompt::Rejection;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// How long one planning try may run before the worker is stopped.
const TRY_TIMEOUT: Duration = Duration::from_secs(900);

/// What the person asked for and how to plan it.
#[derive(Clone, Debug)]
pub struct PlanRequest {
    /// The goal in the person's own words.
    pub goal: String,
    /// The repository to plan against. The worker runs inside it, read-only.
    pub repo: Option<PathBuf>,
    pub runtime: Runtime,
    /// Model name; empty lets the worker pick its default for the tier.
    pub model: String,
    pub tier: Tier,
    /// Most tries (first one included) before giving up on getting a valid mission. 0 counts as 1.
    pub max_tries: u32,
    /// Persona names the mission may use in `PERSONA`. When not empty, a phase naming any other
    /// persona makes the try a rejected one. When empty, any persona name is accepted.
    pub personas: Vec<String>,
    /// The messages of the thread before the one that asked, oldest first, each as `name: text`
    ///. Empty for a request that starts a thread; the prompt is then exactly what it
    /// was without them. When there are some, the request may point at them ("it", "run it") and
    /// the planner is told to work out what is meant from them.
    pub thread: Vec<String>,
}

impl PlanRequest {
    /// A request with the usual defaults: Claude, the `think` tier, three tries, no repo, no thread.
    pub fn new(goal: impl Into<String>) -> Self {
        Self {
            goal: goal.into(),
            repo: None,
            runtime: Runtime::Claude,
            model: String::new(),
            tier: Tier::Think,
            max_tries: 3,
            personas: Vec::new(),
            thread: Vec::new(),
        }
    }
}

/// A planned (or adopted) mission, ready for a person to read and approve.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub spec: MissionSpec,
    /// The mission file as it should be saved. It parses back to `spec`.
    pub text: String,
    /// How many worker runs it took, 1 when the first reply was valid.
    pub tries: u32,
    /// Tokens and money spent across all tries. `cost_usd` is `None` if any try reported none.
    pub usage: Usage,
    /// What a person should look at before approving; see [`concerns`].
    pub concerns: Vec<String>,
}

/// Plans a mission for `request` by running `worker` read-only.
///
/// Events from the worker go to `sink`, along with a `Note` for each rejected try. A reply
/// that is not a valid mission, or that names a persona the request does not offer, is
/// retried with the complaint in the prompt; after `max_tries` the result is `Fault::invalid`
/// holding the last error and the last reply. A worker that crashes on every try gives
/// `Fault::io` the same way. A timeout or a cancel stops at once. When the request names a
/// repo, the returned mission always points at it.
pub fn plan_mission(request: &PlanRequest, worker: &dyn Worker, sink: &dyn EventSink, cancel: &CancelToken) -> Outcome<Plan> {
    if request.goal.trim().is_empty() {
        return Err(Fault::invalid("the goal is empty"));
    }
    let repo = absolute_repo(request.repo.as_deref())?;
    let tries = Tries {
        phase: "plan",
        done: "planned",
        runtime: request.runtime,
        model: &request.model,
        tier: request.tier,
        max_tries: request.max_tries,
        build_prompt: &|rejection| build_prompt(request, repo.as_deref(), rejection),
        accept: &|reply| accept(reply, repo.as_deref(), &request.personas),
        // What the checker finds in the mission alone, and what only the request can say: a runtime the plan pins
        // that the request did not ask for.
        concerns: &|spec| {
            let mut found = concerns(spec);
            found.extend(pin_concerns(&request.goal, &request.thread, spec));
            found
        },
    };
    in_working_folder(repo.as_deref(), |workdir| try_until_valid(&tries, workdir, worker, sink, cancel))
}

/// The repo path made absolute, and checked to be a folder. `None` stays `None`.
pub(crate) fn absolute_repo(repo: Option<&Path>) -> Outcome<Option<PathBuf>> {
    let Some(path) = repo else { return Ok(None) };
    let absolute = std::path::absolute(path)
        .map_err(|e| Fault::invalid(format!("cannot resolve repo path {}: {e}", path.display())))?;
    if !absolute.is_dir() {
        return Err(Fault::invalid(format!("repo {} is not a folder", absolute.display())));
    }
    Ok(Some(absolute))
}

/// Runs `body` with a folder to stand in: the repo when there is one, otherwise an empty
/// folder of our own that is removed (if still empty) afterwards.
pub(crate) fn in_working_folder<T>(repo: Option<&Path>, body: impl FnOnce(&Path) -> Outcome<T>) -> Outcome<T> {
    match repo {
        Some(path) => body(path),
        None => {
            let scratch = Scratch::create()?;
            body(&scratch.0)
        }
    }
}

/// A reply read into a mission and the text to save, or the reason it cannot be used, written
/// for the worker to read.
pub(crate) type Accepted = Result<(MissionSpec, String), String>;

/// What the retry loop needs to know, so that planning and adopting share it.
pub(crate) struct Tries<'a> {
    /// The phase name that notes and worker requests carry (`plan` or `adopt`).
    pub phase: &'a str,
    /// The past tense used in the success note (`planned`, `adopted`).
    pub done: &'a str,
    pub runtime: Runtime,
    pub model: &'a str,
    pub tier: Tier,
    pub max_tries: u32,
    /// The prompt for a try; the rejection of the previous one when this is a retry.
    pub build_prompt: &'a dyn Fn(Option<&Rejection>) -> String,
    /// Turns a reply into a mission and the text to save, or says why it is not acceptable.
    pub accept: &'a dyn Fn(&str) -> Accepted,
    /// What a person should look at in the accepted mission.
    pub concerns: &'a dyn Fn(&MissionSpec) -> Vec<String>,
}

/// The retry loop shared by [`plan_mission`] and [`adopt_mission`].
pub(crate) fn try_until_valid(
    tries: &Tries<'_>,
    workdir: &Path,
    worker: &dyn Worker,
    sink: &dyn EventSink,
    cancel: &CancelToken,
) -> Outcome<Plan> {
    let phase: PhaseId = tries.phase.into();
    let run = RunId::new(now_ms(), std::process::id());
    let allowed = tries.max_tries.max(1);
    let mut usages: Vec<Usage> = Vec::new();
    let mut rejection: Option<Rejection> = None;
    let mut crashed = false;

    for try_no in 1..=allowed {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let work = WorkRequest {
            run: run.clone(),
            phase: phase.clone(),
            attempt: try_no,
            workdir: workdir.to_path_buf(),
            prompt: (tries.build_prompt)(rejection.as_ref()),
            runtime: tries.runtime,
            model: tries.model.to_string(),
            tier: tries.tier,
            timeout: TRY_TIMEOUT,
            may_write: false,
            resume_session: None,
            skills: Vec::new(),
        };
        let result = worker.run(&work, sink, cancel)?;
        usages.push(result.usage.clone());
        let problem = match result.exit {
            WorkerExit::Cancelled => return Err(cancelled()),
            WorkerExit::TimedOut => {
                return Err(Fault::new(FaultKind::Timeout, format!("the planner ran out of time on try {try_no}")));
            }
            WorkerExit::Crashed { exit_code, detail } => {
                crashed = true;
                let code = exit_code.map_or("none".to_string(), |c| c.to_string());
                format!("the planner program crashed (exit code {code}): {detail}")
            }
            WorkerExit::Completed => {
                crashed = false;
                match (tries.accept)(&result.final_text) {
                    Ok((spec, text)) => {
                        let concerns = (tries.concerns)(&spec);
                        let message = format!("{} a mission with {} phases (try {try_no})", tries.done, spec.phases.len());
                        note(sink, &phase, try_no, Level::Info, message)?;
                        return Ok(Plan { spec, text, tries: try_no, usage: sum_usage(&usages), concerns });
                    }
                    Err(error) => error,
                }
            }
        };
        let message = format!("planning try {try_no} of {allowed} was not accepted: {}", first_line(&problem));
        note(sink, &phase, try_no, Level::Warn, message)?;
        rejection = Some(Rejection { error: problem, reply: result.final_text });
    }

    let last = rejection.unwrap_or(Rejection { error: "no try ran".to_string(), reply: String::new() });
    let message = format!(
        "no valid mission after {allowed} {}. Last error: {}\n----- last reply -----\n{}",
        if allowed == 1 { "try" } else { "tries" },
        last.error.trim(),
        last.reply
    );
    Err(if crashed { Fault::io(message) } else { Fault::invalid(message) })
}

/// Reads a reply into a mission and the text to save. The error is written for the planner.
fn accept(reply: &str, repo: Option<&Path>, personas: &[String]) -> Accepted {
    let block = reply::last_fenced_block(reply)?;
    let mut spec = nk_spec::parse_mission(&block, Path::new("mission.md")).map_err(|fault| fault.message)?;
    check_personas(&spec, personas)?;
    let text = if spec.repo.as_deref() == repo {
        format!("{}\n", block.trim())
    } else {
        // The planner named a different repo, or one where there is none. The request wins,
        // and the file is written back out from the spec so the two cannot disagree.
        spec.repo = repo.map(Path::to_path_buf);
        nk_spec::render_mission(&spec)
    };
    Ok((spec, text))
}

/// Every persona a phase names must be one of `allowed`, unless `allowed` is empty. The error
/// names each unknown persona and the phase using it, then lists the allowed names.
fn check_personas(spec: &MissionSpec, allowed: &[String]) -> Result<(), String> {
    if allowed.is_empty() {
        return Ok(());
    }
    let unknown: Vec<String> = spec
        .phases
        .iter()
        .filter_map(|phase| {
            let persona = phase.persona.as_deref()?;
            (!allowed.iter().any(|name| name == persona)).then(|| format!("`{persona}` (phase `{}`)", phase.id))
        })
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    Err(format!(
        "unknown persona {}; the allowed personas are: {}",
        unknown.join(", "),
        allowed.join(", ")
    ))
}

pub(crate) fn cancelled() -> Fault {
    Fault::new(FaultKind::Cancelled, "planning was cancelled")
}

fn note(sink: &dyn EventSink, phase: &PhaseId, try_no: u32, level: Level, message: String) -> Outcome<()> {
    sink.emit(Some(phase), Some(try_no), EventKind::Note { level, message }).map(|_| ())
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// Adds up the usage of every try. The provider and model are those of the last try that
/// named them; the cost is `None` as soon as one try reported none.
fn sum_usage(usages: &[Usage]) -> Usage {
    let mut total = Usage { cost_usd: Some(0.0), ..Usage::default() };
    for usage in usages {
        if !usage.provider.is_empty() {
            total.provider = usage.provider.clone();
        }
        if !usage.model.is_empty() {
            total.model = usage.model.clone();
        }
        total.input_tokens += usage.input_tokens;
        total.output_tokens += usage.output_tokens;
        total.cache_read_tokens += usage.cache_read_tokens;
        total.cache_write_tokens += usage.cache_write_tokens;
        total.cost_usd = match (total.cost_usd, usage.cost_usd) {
            (Some(sum), Some(cost)) => Some(sum + cost),
            _ => None,
        };
    }
    total
}

/// An empty folder in the system temp dir, removed (if still empty) when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn create() -> Outcome<Self> {
        // The counter keeps two planners in one process, even in the same millisecond, apart.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nk-plan-{}-{}-{n}", std::process::id(), now_ms()));
        std::fs::create_dir(&path).map_err(|e| Fault::io(format!("cannot create {}: {e}", path.display())))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Only removes an empty folder; if the worker left files in it, it stays.
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod adopt_tests;

#[cfg(test)]
mod round5_tests;

#[cfg(test)]
mod runtime_pin_tests;
