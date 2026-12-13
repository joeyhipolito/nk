//! The commands: each takes its parsed arguments and the places, does its work, prints,
//! and returns the process exit code.

use crate::adopt;
use crate::args::{AskMode, Command, EvalRunArgs, ResumeArgs, RunArgs};
use crate::deliver;
use crate::doctor;
use crate::mission;
use crate::narrate::{Narrator, run_outcome};
use crate::places::{Places, budget_cents};
use crate::plan;
use crate::prune::{self, PruneArgs};
use crate::runs;
use crate::sandbox::{SandboxFlags, SandboxSettings};
use crate::serve;
use crate::stats;
use crate::status::status_text;
use crate::timeline::{timeline_json, timeline_text};
use crate::wiring::{Extras, WireOptions, Wired, eval_checker, install_ctrl_c, stderr_line, wire, wire_with};
use nk_core::{CancelToken, Event, EventKind, EventSink, Fault, FaultKind, MissionRunner, MissionSpec, Outcome, RunOutcome, RunSummary, now_ms};
use nk_eval::{Report, compare, load_case, run_case};
use nk_log::{RunLog, RunState, follow, read_events};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The run was accepted.
pub(crate) const EXIT_OK: i32 = 0;
/// The run failed, or a comparison found a regression, or something broke while running.
pub(crate) const EXIT_FAILED: i32 = 1;
/// The command line or the mission file was wrong.
pub(crate) const EXIT_USAGE: i32 = 2;
/// The run was cancelled.
pub(crate) const EXIT_CANCELLED: i32 = 130;
/// `nk serve` found another loop already serving the same world (the lock beside its state file
/// is held), and touched nothing; or found at a poll that another loop had taken over.
pub(crate) const EXIT_ANOTHER_LOOP: i32 = 3;

/// The exit code for how a run ended.
pub(crate) fn exit_for(outcome: &RunOutcome) -> i32 {
    match outcome {
        RunOutcome::Accepted => EXIT_OK,
        RunOutcome::Failed { .. } => EXIT_FAILED,
        RunOutcome::Cancelled => EXIT_CANCELLED,
    }
}

/// The exit code for a fault met while setting up: something the person gave wrong (a bad
/// price file) is a usage error; anything else (a folder that cannot be made) is a failure.
fn exit_for_setup(fault: &Fault) -> i32 {
    if fault.kind == FaultKind::Invalid { EXIT_USAGE } else { EXIT_FAILED }
}

/// Prints to stdout, ignoring a closed pipe (`nk runs | head`).
fn out(text: &str) {
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{text}");
}

fn fail(message: &str, code: i32) -> i32 {
    stderr_line(&format!("nk: {message}"));
    code
}

/// Prints a JSON value, indented.
fn out_json(value: &serde_json::Value) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            out(&text);
            EXIT_OK
        }
        Err(e) => fail(&format!("cannot encode JSON: {e}"), EXIT_FAILED),
    }
}

/// The spending limit for a run, in cents: `--budget`, else `NK_BUDGET`, else none. A bad
/// `NK_BUDGET` is a usage error (exit 2) and nothing has been started when it is found.
fn spending_limit(flag: Option<u64>) -> Result<Option<u64>, i32> {
    budget_cents(flag, &|name| std::env::var(name).ok()).map_err(|fault| fail(&fault.message, EXIT_USAGE))
}

/// How a run is guarded: the sandbox for writing workers, the environment names let through
/// and the baseline of the checks. The flags, else `NK_SANDBOX`, `NK_WRITABLE_DIRS`,
/// `NK_READABLE` and `NK_BASELINE` (and `NK_PASS_ENV`, added to the flags' names), else the
/// defaults (sandbox on, baseline recorded). A bad variable is a usage error (exit 2) and
/// nothing has been started when it is found.
fn sandbox_settings(flags: &SandboxFlags) -> Result<SandboxSettings, i32> {
    flags.resolve(&|name| std::env::var(name).ok()).map_err(|fault| fail(&fault.message, EXIT_USAGE))
}

/// Runs one parsed command.
pub(crate) fn dispatch(command: Command, places: &Places) -> i32 {
    match command {
        Command::Check { mission } => check(&mission),
        Command::Run(args) => run(args, places),
        Command::Resume(args) => resume(args, places),
        Command::Plan(args) => plan::run_plan(args, places),
        Command::Adopt(args) => adopt::run_adopt(args, places),
        // `nk serve check` also names the variables whose values are too short to take out of text.
        Command::Serve(args) if args.check => doctor::serve_check(&args, places),
        Command::Serve(args) => serve::run_serve(&args, places),
        Command::ServeDrain { config, state } => serve::run_drain(config.as_deref(), state.as_deref(), places),
        Command::Answers { config } => serve::run_answers(config.as_deref()),
        Command::Prune(args) => prune_branches(&args, places),
        Command::Stats(args) => stats::run_stats(&args, places),
        Command::EffortReport(args) => crate::effort::run_effort_report(&args, places),
        Command::RoomRun(args) => crate::room::run_room_run(&args),
        Command::RoomStatus { json } => crate::room::run_room_status(json),
        Command::RoomUsage { hours, json } => crate::room_usage::run_room_usage(hours, json),
        Command::RemoteStatus => crate::remote::run_remote_status(),
        Command::RemoteStop => crate::remote::run_remote_stop(),
        Command::RemoteCheck(args) => crate::remote::run_remote_check(&args),
        Command::Deliver(args) => deliver::run_deliver(&args, places),
        Command::Doctor(args) => doctor::run_doctor(&args, places),
        Command::Status { run, json } => status(&run, json, places),
        Command::Watch { run, json, verbose } => watch(&run, json, verbose, places),
        Command::Timeline { run, json } => timeline(&run, json, places),
        Command::Runs { json, in_motion: false } => list(json, places),
        Command::Runs { json, in_motion: true } => list_in_motion(json, places),
        Command::EvalRun(args) => eval_run(&args, places),
        Command::EvalCompare { before, after } => eval_compare(&before, &after),
    }
}

fn check(path: &Path) -> i32 {
    match mission::load(path, false) {
        Ok(spec) => {
            out(&mission::check_text(&spec));
            EXIT_OK
        }
        Err(fault) => fail(&format!("invalid mission: {fault}"), EXIT_USAGE),
    }
}

/// Deletes the run branches in a repo that are safe to lose. Exit 0 when it finished (even
/// if it kept some), 2 when the folder is not a git repository, 1 when git failed.
fn prune_branches(args: &PruneArgs, places: &Places) -> i32 {
    let repo = args.repo.clone().unwrap_or_else(|| PathBuf::from("."));
    out(&format!("repo: {}", absolute(&repo).display()));
    match prune::prune(&repo, Some(&places.runs_dir), args.dry_run, args.force, &mut |line| out(line)) {
        Ok(tally) if tally.errors > 0 => EXIT_FAILED,
        Ok(_) => EXIT_OK,
        Err(fault) => fail(&fault.message, exit_for_setup(&fault)),
    }
}

/// Ask on the terminal when there is one to ask on; otherwise nobody to ask.
fn default_ask() -> AskMode {
    if std::io::stdin().is_terminal() { AskMode::Terminal } else { AskMode::None }
}

/// Makes a path absolute against the current folder, without touching the disk.
fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path.to_path_buf(),
    }
}

/// The line printed for something the Nanika link wants a person to know, such as uploading
/// being switched off or events that could not be sent.
fn upload_warning_line(warning: &str) -> String {
    format!("warning: nika upload: {warning}")
}

/// Waits for Nanika to finish posting and uploading, and says so if it had trouble.
fn finish_nika(wired: &Wired) {
    if let Some(nika) = &wired.nika {
        nika.flush();
        for warning in nika.warnings() {
            stderr_line(&upload_warning_line(&warning));
        }
        if let Some(problem) = nika.last_error() {
            stderr_line(&format!("warning: nika reporting had a problem: {problem}"));
        }
    }
}

/// What `nk run` and `nk resume` give the wiring beyond their options: whether the run's
/// events are sent to the Nanika server.
fn nika_extras(no_upload: bool) -> Extras {
    Extras { no_upload, ..Extras::default() }
}

fn run(args: RunArgs, places: &Places) -> i32 {
    let mut spec = match mission::load(&args.mission, args.allow_unchecked) {
        Ok(spec) => spec,
        Err(fault) => return fail(&format!("invalid mission: {fault}"), EXIT_USAGE),
    };
    if let Some(repo) = &args.repo {
        spec.repo = Some(absolute(repo));
    }
    let budget = match spending_limit(args.budget_cents) {
        Ok(budget) => budget,
        Err(code) => return code,
    };
    let sandbox = match sandbox_settings(&args.sandbox) {
        Ok(sandbox) => sandbox,
        Err(code) => return code,
    };
    let options = WireOptions {
        runtime: args.runtime,
        ask: args.ask.unwrap_or_else(default_ask),
        nika_channel: args.nika_channel.clone(),
        budget_cents: budget,
        sandbox,
        quiet: args.quiet,
        verbose: args.verbose,
    };
    let wired = match wire_with(places, &options, nika_extras(args.no_upload)) {
        Ok(wired) => wired,
        Err(fault) => return fail(&fault.message, exit_for_setup(&fault)),
    };
    let cancel = CancelToken::new();
    install_ctrl_c(wired.slot.clone(), cancel.clone());
    let result = wired.runner.run(&spec, &cancel);
    finish_nika(&wired);
    match result {
        Ok(summary) => exit_for(&summary.outcome),
        Err(fault) => fail(&format!("the run log could not be written: {fault}"), EXIT_FAILED),
    }
}

/// The refusal `RunLog::open` gives when another process is writing the run's log.
fn is_held_lock(fault: &Fault) -> bool {
    fault.kind == FaultKind::Invalid && fault.message.contains("already has a writer")
}

/// How a finished run ended, if the events say it did.
fn finished_outcome(events: &[Event]) -> Option<&RunOutcome> {
    events.iter().rev().find_map(|e| match &e.kind {
        EventKind::RunFinished { outcome } => Some(outcome),
        _ => None,
    })
}

/// Carries on a run whose process died. The run's log is reopened first, which takes its
/// writer lock: a lock that is held means the run is still alive, and it is left alone.
fn resume(args: ResumeArgs, places: &Places) -> i32 {
    let budget = match spending_limit(args.budget_cents) {
        Ok(budget) => budget,
        Err(code) => return code,
    };
    let sandbox = match sandbox_settings(&args.sandbox) {
        Ok(sandbox) => sandbox,
        Err(code) => return code,
    };
    let path = match runs::resolve_run(&places.runs_dir, &args.run) {
        Ok(path) => path,
        Err(fault) => return fail(&fault.message, EXIT_USAGE),
    };
    let log = match RunLog::open(&path) {
        Ok(log) => log,
        Err(fault) if is_held_lock(&fault) => {
            return fail(&format!("the run in {} is still running (another process is writing its log); nothing to resume", path.display()), EXIT_USAGE);
        }
        Err(fault) => return fail(&format!("cannot reopen {}: {fault}", path.display()), exit_for_setup(&fault)),
    };
    // The lock is ours now, so nothing else can add to the log while it is read.
    let events = match read_events(&path) {
        Ok(events) => events,
        Err(fault) => return fail(&format!("cannot read {}: {fault}", path.display()), exit_for_setup(&fault)),
    };
    if events.is_empty() {
        return fail(&format!("{} has no events; nothing to resume", path.display()), EXIT_USAGE);
    }
    if let Some(outcome) = finished_outcome(&events) {
        return fail(&format!("the run already finished ({}); nothing to resume", run_outcome(outcome)), EXIT_USAGE);
    }
    let options = WireOptions {
        runtime: args.runtime,
        ask: args.ask.unwrap_or_else(default_ask),
        nika_channel: args.nika_channel.clone(),
        budget_cents: budget,
        sandbox,
        quiet: args.quiet,
        verbose: args.verbose,
    };
    let wired = match wire_with(places, &options, nika_extras(args.no_upload)) {
        Ok(wired) => wired,
        Err(fault) => return fail(&fault.message, exit_for_setup(&fault)),
    };
    for reporter in (wired.reporters)(&events) {
        log.add_reporter(reporter);
    }
    stderr_line(&format!("run: {}", events[0].run));
    stderr_line(&format!("log: {}", path.display()));
    if let Some(line) = &wired.sandbox_line {
        stderr_line(line);
    }
    let sink: Arc<dyn EventSink> = Arc::new(log);
    // The same rule as everywhere a sink is put in a slot: filled only when empty, emptied by whoever filled it.
    let mine = crate::wiring::fill_slot(&wired.slot, &sink).then(|| sink.clone());
    let _empty = crate::wiring::EmptyOnDrop::holding(wired.slot.clone(), mine);
    let cancel = CancelToken::new();
    install_ctrl_c(wired.slot.clone(), cancel.clone());
    let result = wired.engine.resume(&events, sink, path, &cancel);
    finish_nika(&wired);
    match result {
        Ok(summary) => exit_for(&summary.outcome),
        Err(fault) if fault.kind == FaultKind::Invalid => fail(&format!("cannot resume: {fault}"), EXIT_USAGE),
        Err(fault) => fail(&format!("the run log could not be written: {fault}"), EXIT_FAILED),
    }
}

fn load_log(run: &str, places: &Places) -> Result<(PathBuf, Vec<Event>), i32> {
    let path = runs::resolve_run(&places.runs_dir, run).map_err(|f| fail(&f.message, EXIT_USAGE))?;
    let events = read_events(&path).map_err(|f| fail(&format!("cannot read {}: {f}", path.display()), EXIT_FAILED))?;
    Ok((path, events))
}

fn status(run: &str, json: bool, places: &Places) -> i32 {
    let (_, events) = match load_log(run, places) {
        Ok(found) => found,
        Err(code) => return code,
    };
    let state = RunState::fold(&events);
    if json {
        match serde_json::to_value(&state) {
            Ok(value) => out_json(&value),
            Err(e) => fail(&format!("cannot encode the state: {e}"), EXIT_FAILED),
        }
    } else {
        out(&status_text(&state, &events, now_ms()));
        EXIT_OK
    }
}

/// Follows a run from its first event until it finishes. The exit code says how the run
/// ended, like `nk run`. A run whose process died has no end, so this waits until
/// interrupted.
fn watch(run: &str, json: bool, verbose: bool, places: &Places) -> i32 {
    let path = match runs::resolve_run(&places.runs_dir, run) {
        Ok(path) => path,
        Err(fault) => return fail(&fault.message, EXIT_USAGE),
    };
    let cancel = CancelToken::new();
    let mut narrator = Narrator::new(verbose);
    let mut outcome = None;
    for item in follow(&path, 1, &cancel) {
        let event = match item {
            Ok(event) => event,
            Err(fault) => return fail(&format!("cannot follow {}: {fault}", path.display()), EXIT_FAILED),
        };
        if let EventKind::RunFinished { outcome: finished } = &event.kind {
            outcome = Some(finished.clone());
        }
        if json {
            match serde_json::to_string(&event) {
                Ok(line) => out(&line),
                Err(e) => return fail(&format!("cannot encode an event: {e}"), EXIT_FAILED),
            }
        } else if let Some(line) = narrator.line(&event) {
            out(&line);
        }
    }
    outcome.as_ref().map_or(EXIT_FAILED, exit_for)
}

fn timeline(run: &str, json: bool, places: &Places) -> i32 {
    match load_log(run, places) {
        Ok((_, events)) if json => out_json(&timeline_json(&events)),
        Ok((_, events)) => {
            out(&timeline_text(&events));
            EXIT_OK
        }
        Err(code) => code,
    }
}

fn list(json: bool, places: &Places) -> i32 {
    match runs::list_runs(&places.runs_dir, now_ms()) {
        Ok(rows) if json => out_json(&runs::runs_json(&rows)),
        Ok(rows) => {
            out(&runs::runs_table(&rows));
            EXIT_OK
        }
        Err(fault) => fail(&fault.message, EXIT_FAILED),
    }
}

/// `nk runs --in-motion`: the runs going on now, whichever `nk` started them. Reads only.
fn list_in_motion(json: bool, places: &Places) -> i32 {
    match crate::in_motion::in_motion(&places.runs_dir, now_ms(), &crate::in_motion::lsof_holders) {
        Ok(rows) if json => out_json(&crate::in_motion::motion_json(&rows)),
        Ok(rows) => {
            out(&crate::in_motion::motion_table(&rows));
            EXIT_OK
        }
        Err(fault) => fail(&fault.message, EXIT_FAILED),
    }
}

/// Runs eval cases through the real engine. Every trial's mission goes through the same
/// engine, and Ctrl-C cancels whatever run is in progress and fails the trials after it.
pub(crate) struct EvalRunner {
    pub(crate) engine: Arc<nk_engine::Engine>,
    pub(crate) cancel: CancelToken,
    /// The slot the engine's sink factory fills for the run in progress (see `wiring::EmptyOnDrop`).
    pub(crate) slot: crate::wiring::SinkSlot,
}

impl MissionRunner for EvalRunner {
    fn run(&self, spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
        if self.cancel.is_cancelled() {
            return Err(Fault::new(FaultKind::Cancelled, "the eval was cancelled"));
        }
        // The sink this trial's factory puts in the slot is taken out when the trial returns, whatever way it ends:
        // the slot is filled only when empty, so a sink left behind would stay for every later trial.
        let _empty = crate::wiring::EmptyOnDrop::for_this_thread(self.slot.clone());
        self.engine.run(spec, &self.cancel)
    }
}

/// What a cases folder holds.
#[derive(Debug, PartialEq, Eq)]
struct Discovered {
    /// Folders with a `case.json`, by name.
    cases: Vec<PathBuf>,
    /// Names of the other folders, which are skipped. Hidden folders (`.git`) and plain
    /// files are ignored without a mention.
    skipped: Vec<String>,
}

/// The case folders in `dir`: `dir` itself when it holds a `case.json`, else each
/// sub-folder that does, by name. Any other sub-folder is skipped, not an error. It is an
/// error only when nothing at all is a case.
fn discover_cases(dir: &Path) -> Outcome<Discovered> {
    if dir.join("case.json").is_file() {
        return Ok(Discovered { cases: vec![dir.to_path_buf()], skipped: vec![] });
    }
    let entries = std::fs::read_dir(dir).map_err(|e| Fault::invalid(format!("cannot read cases folder {}: {e}", dir.display())))?;
    let (mut cases, mut skipped) = (Vec::new(), Vec::new());
    for path in entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if path.join("case.json").is_file() {
            cases.push(path);
        } else if !name.starts_with('.') {
            skipped.push(name);
        }
    }
    cases.sort();
    skipped.sort();
    if cases.is_empty() {
        return Err(Fault::invalid(format!("no eval cases (folders with a case.json) in {}", dir.display())));
    }
    Ok(Discovered { cases, skipped })
}

/// The `name` in a case folder's `case.json`, or `None` when it cannot be read.
fn case_name(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join("case.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("name")?.as_str().map(str::to_string)
}

/// The case folders to run: all of them, or only those whose case name is in `only`. A name
/// that matches no case is an error that lists the names there are, so a typo does not
/// silently run nothing. A folder whose name cannot be read is left out of a `--only` run
/// (and reported in the second part of the result); without `--only` it is loaded and its
/// real error shown.
fn select_cases(folders: Vec<PathBuf>, only: &[String]) -> Outcome<(Vec<PathBuf>, Vec<String>)> {
    if only.is_empty() {
        return Ok((folders, Vec::new()));
    }
    let (mut chosen, mut available, mut unreadable) = (Vec::new(), Vec::new(), Vec::new());
    for folder in folders {
        match case_name(&folder) {
            Some(name) => {
                if only.iter().any(|wanted| wanted == &name) {
                    chosen.push(folder);
                }
                available.push(name);
            }
            None => unreadable.push(format!("cannot read the name of the case in {}; it was not considered", folder.display())),
        }
    }
    if let Some(unknown) = only.iter().find(|wanted| !available.contains(wanted)) {
        return Err(Fault::invalid(format!("no eval case named `{unknown}`; the cases are: {}", available.join(", "))));
    }
    Ok((chosen, unreadable))
}

/// The settings an eval report records for a run wired from `options`: the baseline, the sandbox, the runtime, the model of
/// each tier (the ones the engine will send; "program default" where none is named) and the five cost switches.
pub(crate) fn recorded_settings(options: &WireOptions, places: &Places) -> nk_eval::Settings {
    let policy = crate::wiring::engine_policy(options, places);
    let model = |tier| match policy.model(policy.default_runtime, tier) {
        name if name.is_empty() => "program default".to_string(),
        name => name,
    };
    nk_eval::Settings {
        baseline: match policy.baseline {
            nk_engine::Baseline::Off => "off",
            nk_engine::Baseline::Record => "record",
            nk_engine::Baseline::Require => "require",
            nk_engine::Baseline::Proof => "proof",
        }
        .to_string(),
        sandbox: if options.sandbox.on { "on" } else { "off" }.to_string(),
        reviews: match options.sandbox.reviews {
            nk_engine::ReviewAccess::MayRun => "run",
            nk_engine::ReviewAccess::ReadOnly => "read-only",
        }
        .to_string(),
        budget: options.budget_cents.map_or_else(|| "none".to_string(), |cents| format!("${}.{:02}", cents / 100, cents % 100)),
        runtime: match policy.default_runtime {
            nk_core::Runtime::Claude => "claude",
            nk_core::Runtime::Codex => "codex",
        }
        .to_string(),
        models: nk_eval::TierModels {
            quick: model(nk_core::Tier::Quick),
            work: model(nk_core::Tier::Work),
            think: model(nk_core::Tier::Think),
            apex: model(nk_core::Tier::Apex),
        },
        switches: options.sandbox.cost.as_recorded(),
    }
}

fn eval_run(args: &EvalRunArgs, places: &Places) -> i32 {
    let budget = match spending_limit(args.budget_cents) {
        Ok(budget) => budget,
        Err(code) => return code,
    };
    let sandbox = match sandbox_settings(&args.sandbox) {
        Ok(sandbox) => sandbox,
        Err(code) => return code,
    };
    let found = match discover_cases(&args.cases_dir) {
        Ok(found) => found,
        Err(fault) => return fail(&fault.message, EXIT_USAGE),
    };
    for name in &found.skipped {
        stderr_line(&format!("skipping {name}: no case.json"));
    }
    let (folders, warnings) = match select_cases(found.cases, &args.only) {
        Ok(selected) => selected,
        Err(fault) => return fail(&fault.message, EXIT_USAGE),
    };
    for warning in &warnings {
        stderr_line(&format!("warning: {warning}"));
    }
    let mut cases = Vec::new();
    for folder in &folders {
        match load_case(folder, &|path| nk_spec::load_mission(path)) {
            Ok(case) => cases.push(case),
            Err(fault) => return fail(&format!("eval case {}: {fault}", folder.display()), EXIT_USAGE),
        }
    }
    // The eval's own checks (the ones `run_case` runs after each trial) get the same names let
    // through as the workers of the trials' runs.
    let eval_sandbox = sandbox.clone();
    let options = WireOptions {
        runtime: None,
        ask: args.ask.unwrap_or(AskMode::None),
        nika_channel: None,
        budget_cents: budget,
        sandbox,
        quiet: args.quiet,
        verbose: false,
    };
    // What the report says its numbers were made under: the real values of this run, the cost switches among them.
    let recorded = recorded_settings(&options, places);
    let wired = match wire(places, &options) {
        Ok(wired) => wired,
        Err(fault) => return fail(&fault.message, exit_for_setup(&fault)),
    };
    let cancel = CancelToken::new();
    install_ctrl_c(wired.slot.clone(), cancel.clone());
    let runner = EvalRunner { engine: wired.engine.clone(), cancel: cancel.clone(), slot: wired.slot.clone() };
    // The case's own checks are checks of a mission too: they wait for room like the runs' do.
    // With the sandbox on they are behind the same wall as a mission's checks (review N1).
    let checker = match eval_checker(places, &eval_sandbox, Some(nk_room::Room::from_env())) {
        Ok(checker) => checker,
        Err(fault) => return fail(&fault.message, exit_for_setup(&fault)),
    };
    let mut results = Vec::new();
    for case in &cases {
        if cancel.is_cancelled() {
            break;
        }
        let count = args.trials.unwrap_or(case.trials);
        stderr_line(&format!("eval case {} ({count} trials)", case.name));
        match run_case(case, &runner, &checker, count) {
            Ok(result) => results.push(result),
            Err(fault) => return fail(&format!("eval case {}: {fault}", case.name), EXIT_FAILED),
        }
    }
    let report = Report::from_results(results, now_ms()).with_settings(recorded);
    out(&report.render_table());
    if let Some(path) = &args.out {
        match report.save(path) {
            Ok(()) => stderr_line(&format!("report written to {}", path.display())),
            Err(fault) => return fail(&fault.message, EXIT_FAILED),
        }
    }
    if cancel.is_cancelled() { EXIT_CANCELLED } else { EXIT_OK }
}

fn eval_compare(before: &Path, after: &Path) -> i32 {
    let load = |path: &Path| Report::load(path).map_err(|f| fail(&f.message, EXIT_USAGE));
    let (before, after) = match (load(before), load(after)) {
        (Ok(b), Ok(a)) => (b, a),
        (Err(code), _) | (_, Err(code)) => return code,
    };
    let comparison = compare(&before, &after);
    out(&comparison.render());
    if comparison.has_regression() { EXIT_FAILED } else { EXIT_OK }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::FailReason;

    /// Makes a case folder named `folder` whose case.json says its name is `name`.
    fn make_case(root: &Path, folder: &str, name: &str) -> PathBuf {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("case.json"), format!(r#"{{"name":"{name}"}}"#)).unwrap();
        dir
    }

    #[test]
    fn each_outcome_has_its_exit_code() {
        assert_eq!(exit_for(&RunOutcome::Accepted), 0);
        assert_eq!(exit_for(&RunOutcome::Failed { phase: None, why: FailReason::TimedOut }), 1);
        assert_eq!(exit_for(&RunOutcome::Cancelled), 130);
    }

    #[test]
    fn a_setup_fault_the_person_caused_is_a_usage_error() {
        assert_eq!(exit_for_setup(&Fault::invalid("bad price file")), 2);
        assert_eq!(exit_for_setup(&Fault::io("disk full")), 1);
    }

    #[test]
    fn no_upload_reaches_the_wiring_and_the_default_is_to_upload() {
        assert!(nika_extras(true).no_upload);
        assert!(!nika_extras(false).no_upload);
    }

    #[test]
    fn an_upload_warning_is_printed_as_a_warning_naming_nika_upload() {
        assert_eq!(upload_warning_line("the run's events are not uploaded to Nanika: x"), "warning: nika upload: the run's events are not uploaded to Nanika: x");
    }

    #[test]
    fn only_the_writer_refusal_counts_as_a_live_run() {
        let dir = tempfile::tempdir().unwrap();
        let run = nk_core::RunId::from("run_a");
        let log = RunLog::create(dir.path(), &run).unwrap();
        let refused = RunLog::open(log.path()).err().expect("a second writer is refused");
        assert!(is_held_lock(&refused), "{refused}");
        assert!(!is_held_lock(&Fault::invalid("no run log at /x")));
        assert!(!is_held_lock(&Fault::io("the run log in /x already has a writer")));
    }

    #[test]
    fn a_finished_run_is_recognised_by_its_last_run_finished_event() {
        let at = |seq, kind| Event { seq, at_ms: seq, run: "r".into(), phase: None, attempt: None, kind };
        let spec = MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: false, phases: vec![] };
        let started = at(1, EventKind::RunStarted { title: "T".into(), repo: None, phases: vec![], spec, effort_recorded: false });
        assert_eq!(finished_outcome(std::slice::from_ref(&started)), None);
        let done = at(2, EventKind::RunFinished { outcome: RunOutcome::Cancelled });
        assert_eq!(finished_outcome(&[started, done]), Some(&RunOutcome::Cancelled));
    }

    #[test]
    fn folders_without_a_case_json_are_skipped_and_named_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        make_case(dir.path(), "b-case", "b");
        make_case(dir.path(), "a-case", "a");
        std::fs::create_dir(dir.path().join("notes")).unwrap();
        std::fs::create_dir(dir.path().join("empty")).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("README.md"), "about these cases").unwrap();
        let found = discover_cases(dir.path()).unwrap();
        assert_eq!(found.cases, vec![dir.path().join("a-case"), dir.path().join("b-case")]);
        assert_eq!(found.skipped, ["empty", "notes"], "hidden folders and files are not mentioned");
    }

    #[test]
    fn a_folder_that_is_itself_a_case_is_one_case_and_nothing_at_all_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("notes")).unwrap();
        assert!(discover_cases(dir.path()).unwrap_err().message.contains("no eval cases"));
        std::fs::write(dir.path().join("case.json"), "{}").unwrap();
        let found = discover_cases(dir.path()).unwrap();
        assert_eq!((found.cases, found.skipped), (vec![dir.path().to_path_buf()], vec![]));
        assert!(discover_cases(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn without_only_every_case_is_selected() {
        let dir = tempfile::tempdir().unwrap();
        let a = make_case(dir.path(), "a", "a");
        let (chosen, warnings) = select_cases(vec![a.clone()], &[]).unwrap();
        assert_eq!((chosen, warnings), (vec![a], vec![]));
    }

    #[test]
    fn only_selects_by_case_name_not_by_folder_name() {
        let dir = tempfile::tempdir().unwrap();
        let first = make_case(dir.path(), "001-x", "add-parser");
        let second = make_case(dir.path(), "002-y", "fix-bug");
        let third = make_case(dir.path(), "003-z", "write-docs");
        let all = vec![first.clone(), second.clone(), third.clone()];
        let (chosen, _) = select_cases(all.clone(), &["fix-bug".into()]).unwrap();
        assert_eq!(chosen, vec![second.clone()]);
        let (chosen, _) = select_cases(all.clone(), &["write-docs".into(), "add-parser".into(), "add-parser".into()]).unwrap();
        assert_eq!(chosen, vec![first, third], "folder order, each once");
        let by_folder = select_cases(all, &["002-y".into()]).unwrap_err();
        assert!(by_folder.message.contains("no eval case named `002-y`"), "{by_folder}");
    }

    #[test]
    fn an_unknown_only_name_lists_the_names_there_are() {
        let dir = tempfile::tempdir().unwrap();
        let all = vec![make_case(dir.path(), "a", "add-parser"), make_case(dir.path(), "b", "fix-bug")];
        let fault = select_cases(all, &["add-parsr".into()]).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Invalid);
        assert_eq!(fault.message, "no eval case named `add-parsr`; the cases are: add-parser, fix-bug");
    }

    #[test]
    fn a_broken_case_json_does_not_stop_an_only_run_of_another_case() {
        let dir = tempfile::tempdir().unwrap();
        let good = make_case(dir.path(), "good", "good");
        let broken = dir.path().join("broken");
        std::fs::create_dir(&broken).unwrap();
        std::fs::write(broken.join("case.json"), "{ not json").unwrap();
        let (chosen, warnings) = select_cases(vec![broken.clone(), good.clone()], &["good".into()]).unwrap();
        assert_eq!(chosen, vec![good]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("broken") && warnings[0].contains("was not considered"), "{warnings:?}");
    }

    #[test]
    fn a_relative_repo_is_made_absolute_and_an_absolute_one_is_kept() {
        assert_eq!(absolute(Path::new("/r/x")), PathBuf::from("/r/x"));
        assert!(absolute(Path::new("x")).is_absolute());
    }
}
