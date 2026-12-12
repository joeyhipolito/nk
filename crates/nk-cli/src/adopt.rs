//! `nk adopt`: give a mission written for the old orchestrator the checks it lacks, with
//! `nk-plan`. The adopted mission goes to standard output (or `--out`); what a person should
//! look at goes to standard error. It never runs the mission.

use crate::fmt;
use crate::places::{Places, persona_names};
use crate::plan::planning_worker_config;
use crate::wiring::{SinkSlot, install_ctrl_c, policy, stderr_line};
use nk_core::{CancelToken, Event, EventKind, EventSink, FaultKind, Level, MissionSpec, Outcome, PhaseId, PhaseKind, RunId, Runtime, Tier, now_ms};
use nk_plan::{AdoptRequest, Plan, adopt_mission};
use nk_worker::ProcessWorker;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// What `nk adopt` was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdoptArgs {
    pub mission: PathBuf,
    pub repo: Option<PathBuf>,
    pub runtime: Option<Runtime>,
    pub out: Option<PathBuf>,
    /// Allow `--out` to replace a file that exists, the original mission included.
    pub force: bool,
}

/// An event sink for adopting. Like planning, it is not a run: nothing is written to disk,
/// events get their numbers and times, and the planner's warnings (a rejected try) are shown.
struct AdoptSink {
    seq: AtomicU64,
}

impl EventSink for AdoptSink {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        if let EventKind::Note { level, message } = &kind
            && *level != Level::Info
        {
            stderr_line(&format!("adopt: {message}"));
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Event { seq, at_ms: now_ms(), run: RunId::from("adopt"), phase: phase.cloned(), attempt, kind })
    }
}

/// What adopting changed, counted by comparing the mission as it was with the adopted one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Changes {
    /// Checks the adopted mission has that the original did not.
    pub checks_added: usize,
    /// Phases that gained at least one check.
    pub phases_with_checks: usize,
    /// Phases whose kind went from work to review.
    pub became_reviews: usize,
}

/// Counts what adoption changed. A phase is matched by its id; one the original does not have
/// (which `nk-plan` never accepts) counts all its checks as added.
pub(crate) fn changes(original: &MissionSpec, adopted: &MissionSpec) -> Changes {
    let mut found = Changes::default();
    for phase in &adopted.phases {
        let before = original.phases.iter().find(|p| p.id == phase.id);
        let added = phase.checks.len().saturating_sub(before.map_or(0, |p| p.checks.len()));
        found.checks_added += added;
        found.phases_with_checks += usize::from(added > 0);
        found.became_reviews += usize::from(phase.kind == PhaseKind::Review && before.is_some_and(|p| p.kind == PhaseKind::Work));
    }
    found
}

/// What is said on stderr after an adoption: each concern, where the mission was saved, and
/// last one closing line that counts the checks added, the phases that became reviews and the
/// concerns. `changes` is `None` when the original could not be compared; the counts of
/// checks and reviews are then left out.
pub(crate) fn summary_text(plan: &Plan, changes: Option<Changes>, saved: Option<&Path>) -> String {
    let mut lines: Vec<String> = plan.concerns.iter().map(|c| format!("concern: {c}")).collect();
    if let Some(path) = saved {
        lines.push(format!("saved to {}", path.display()));
    }
    let tries = if plan.tries == 1 { "1 try".to_string() } else { format!("{} tries", plan.tries) };
    let concerns = fmt::count(plan.concerns.len(), "concern");
    let counted = match changes {
        Some(c) => format!(
            "added {} to {}, {} became {}, {concerns}",
            fmt::count(c.checks_added, "check"),
            fmt::count(c.phases_with_checks, "phase"),
            c.became_reviews,
            if c.became_reviews == 1 { "a review" } else { "reviews" },
        ),
        None => concerns,
    };
    lines.push(format!("adopted in {tries}, {}: {counted}", fmt::cost(plan.usage.cost_usd)));
    lines.join("\n")
}

fn refuse(message: &str) -> i32 {
    stderr_line(&format!("nk: {message}"));
    crate::commands::EXIT_USAGE
}

/// Whether two paths are the same file once symbolic links are followed. A path that does not
/// exist is only the same as an identical spelling.
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Checks `--out` before anything is spent: a file that exists is refused without `--force`,
/// and the message says when it is the original mission.
pub(crate) fn check_out(mission: &Path, out: &Path, force: bool) -> Result<(), String> {
    if !out.exists() || force {
        return Ok(());
    }
    if same_file(mission, out) {
        return Err(format!("{} is the mission being adopted; give another --out, or --force to replace it", out.display()));
    }
    Err(format!("{} already exists; choose another name, or give --force to replace it", out.display()))
}

/// Saves the adopted text. A new file is made exclusively; with `--force` the text goes to a
/// sibling file that then replaces the target in one step, so a failure never leaves half a file.
fn save(out: &Path, text: &str, force: bool) -> std::io::Result<()> {
    if !force {
        return std::fs::OpenOptions::new().write(true).create_new(true).open(out)?.write_all(text.as_bytes());
    }
    let name = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = out.with_file_name(format!(".{name}.nk-adopt-{}", std::process::id()));
    let written = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp).and_then(|mut f| f.write_all(text.as_bytes()));
    match written.and_then(|()| std::fs::rename(&temp, out)) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Our own temp file, named exactly: never anything the person made.
            let _ = std::fs::remove_file(&temp);
            Err(e)
        }
    }
}

/// The original mission read without needing checks: as written, else with
/// `allow_unchecked: true` added to the front matter, as `nk-plan` reads it.
fn read_original(text: &str, path: &Path) -> Result<MissionSpec, String> {
    let strict = match nk_spec::parse_mission(text, path) {
        Ok(spec) => return Ok(spec),
        Err(fault) => fault,
    };
    if !strict.message.contains("has no CHECK") {
        return Err(strict.message);
    }
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = body.lines().collect();
    let close = lines.iter().skip(1).position(|l| l.trim() == "---").map(|p| p + 1);
    let lenient = match close {
        Some(close) if lines.first().is_some_and(|l| l.trim() == "---") => {
            let mut out: Vec<&str> = lines[..close].to_vec();
            out.push("allow_unchecked: true");
            out.extend_from_slice(&lines[close..]);
            format!("{}\n", out.join("\n"))
        }
        _ => format!("---\nallow_unchecked: true\n---\n{body}"),
    };
    nk_spec::parse_mission(&lenient, path).map_err(|fault| fault.message)
}

/// Runs `nk adopt`. Exit 0 when a mission was adopted (concerns do not change that), 2 for a
/// bad request (no such file, an original that does not read, a repo that is not a folder, an
/// output file that may not be written), 130 if cancelled, 1 when the planner could not give a
/// valid adoption. Its worker is configured like a mission's (see `planning_worker_config`).
pub(crate) fn run_adopt(args: AdoptArgs, places: &Places) -> i32 {
    let text = match std::fs::read_to_string(&args.mission) {
        Ok(text) => text,
        Err(e) => return refuse(&format!("cannot read {}: {e}", args.mission.display())),
    };
    if let Some(repo) = &args.repo
        && !repo.is_dir()
    {
        return refuse(&format!("repo {} is not a folder", repo.display()));
    }
    if let Some(out) = &args.out
        && let Err(message) = check_out(&args.mission, out, args.force)
    {
        return refuse(&message);
    }
    let original = match read_original(&text, &args.mission) {
        Ok(spec) => spec,
        Err(message) => return refuse(&format!("{} is not a valid mission: {message}", args.mission.display())),
    };
    let config = match planning_worker_config(places) {
        Ok(config) => config,
        Err(fault) => return refuse(&fault.message),
    };
    let runtime = args.runtime.unwrap_or(Runtime::Claude);
    let mut request = AdoptRequest::new(text, args.mission.clone());
    request.repo = args.repo.clone();
    request.runtime = runtime;
    request.tier = Tier::Think;
    request.model = policy(Some(runtime)).model(runtime, Tier::Think);
    request.personas = persona_names(&places.personas_dir);

    let cancel = CancelToken::new();
    let slot: SinkSlot = Arc::new(Mutex::new(None));
    install_ctrl_c(slot, cancel.clone());
    let sink = AdoptSink { seq: AtomicU64::new(0) };
    let plan = match adopt_mission(&request, &ProcessWorker::new(config), &sink, &cancel) {
        Ok(plan) => plan,
        Err(fault) if fault.kind == FaultKind::Cancelled => return crate::commands::EXIT_CANCELLED,
        Err(fault) => {
            stderr_line(&format!("nk: could not adopt the mission: {fault}"));
            return crate::commands::EXIT_FAILED;
        }
    };

    match &args.out {
        Some(out) => {
            if let Err(e) = save(out, &plan.text, args.force) {
                stderr_line(&format!("nk: cannot save {}: {e}", out.display()));
                return crate::commands::EXIT_FAILED;
            }
        }
        None => {
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(plan.text.as_bytes());
            let _ = stdout.flush();
        }
    }
    stderr_line(&summary_text(&plan, Some(changes(&original, &plan.spec)), args.out.as_deref()));
    crate::commands::EXIT_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::Usage;

    fn spec_of(text: &str) -> MissionSpec {
        read_original(text, Path::new("m.md")).unwrap()
    }

    // The second phase's persona does not say "review", so it starts out as work.
    const OLD: &str = "---\ntitle: Old\n---\nPHASE: build | OBJECTIVE: Add the parser, success = it parses | PERSONA: dev\nPHASE: look | OBJECTIVE: Judge the parser | PERSONA: judge | DEPENDS: build\n";

    #[test]
    fn an_old_mission_with_no_checks_is_readable() {
        let spec = spec_of(OLD);
        assert_eq!(spec.phases.len(), 2);
        assert!(spec.phases.iter().all(|p| p.checks.is_empty()));
        assert!(spec.phases.iter().all(|p| p.kind == PhaseKind::Work));
        let bare = spec_of("PHASE: a | OBJECTIVE: Write the notes file | KIND: work\n");
        assert_eq!(bare.phases.len(), 1);
    }

    #[test]
    fn a_mission_that_is_wrong_in_another_way_is_reported_with_the_parsers_message() {
        let why = read_original("PHASE: a | OBJECTIVE: x | DEPENDS: nope\n", Path::new("m.md")).unwrap_err();
        assert!(why.contains("nope"), "{why}");
        assert!(read_original("no phases here\n", Path::new("m.md")).is_err());
    }

    #[test]
    fn what_adoption_changed_is_counted_by_comparing_the_two_missions() {
        let original = spec_of(OLD);
        let adopted = spec_of(
            "---\ntitle: Old\n---\nPHASE: build | OBJECTIVE: Add the parser, success = it parses | PERSONA: dev | CHECK: cargo test | CHECK: lint=cargo clippy\nPHASE: look | OBJECTIVE: Judge the parser | PERSONA: judge | DEPENDS: build | KIND: review\n",
        );
        assert_eq!(changes(&original, &adopted), Changes { checks_added: 2, phases_with_checks: 1, became_reviews: 1 });
        assert_eq!(changes(&original, &original), Changes::default(), "nothing changed, nothing counted");
        // Checks the original already had are not counted as added.
        let had = spec_of("PHASE: a | OBJECTIVE: Do the thing now | CHECK: true\n");
        let more = spec_of("PHASE: a | OBJECTIVE: Do the thing now | CHECK: true | CHECK: test -f x\n");
        assert_eq!(changes(&had, &more), Changes { checks_added: 1, phases_with_checks: 1, became_reviews: 0 });
    }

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
    fn the_closing_line_counts_checks_phases_reviews_and_concerns() {
        let counted = Changes { checks_added: 3, phases_with_checks: 2, became_reviews: 1 };
        assert_eq!(summary_text(&plan(1, Some(0.03), &[]), Some(counted), None), "adopted in 1 try, $0.0300: added 3 checks to 2 phases, 1 became a review, 0 concerns");
        let text = summary_text(&plan(2, None, &["a check always passes", "no review"]), Some(Changes { checks_added: 1, phases_with_checks: 1, became_reviews: 0 }), None);
        assert_eq!(text, "concern: a check always passes\nconcern: no review\nadopted in 2 tries, cost unknown: added 1 check to 1 phase, 0 became reviews, 2 concerns");
        assert_eq!(summary_text(&plan(1, Some(0.0), &["x"]), None, None), "concern: x\nadopted in 1 try, $0.0000: 1 concern");
    }

    #[test]
    fn the_closing_line_is_last_and_a_saved_file_is_named_before_it() {
        let text = summary_text(&plan(1, Some(0.1), &["c"]), Some(Changes::default()), Some(Path::new("/m/new.md")));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], "saved to /m/new.md");
        assert!(lines[2].starts_with("adopted in 1 try"), "{text}");
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn an_output_file_that_exists_is_refused_without_force_and_the_original_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("old.md");
        let other = dir.path().join("other.md");
        std::fs::write(&original, "o").unwrap();
        std::fs::write(&other, "x").unwrap();
        assert!(check_out(&original, &original, false).unwrap_err().contains("is the mission being adopted"));
        assert!(check_out(&original, &other, false).unwrap_err().contains("already exists"));
        assert!(check_out(&original, &dir.path().join("new.md"), false).is_ok());
        assert!(check_out(&original, &original, true).is_ok(), "--force allows it");
        // The same file under another spelling is still the original.
        let alias = dir.path().join(".").join("old.md");
        assert!(check_out(&original, &alias, false).unwrap_err().contains("is the mission being adopted"));
    }

    #[test]
    fn saving_makes_a_new_file_or_replaces_one_only_with_force() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("m.md");
        save(&file, "first", false).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first");
        assert!(save(&file, "second", false).is_err(), "never replaces without force");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first");
        save(&file, "second", true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "second");
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left.len(), 1, "no temp file is left behind: {left:?}");
    }

    #[test]
    fn the_adopt_sink_numbers_events_and_returns_them() {
        let sink = AdoptSink { seq: AtomicU64::new(0) };
        let first = sink.emit(None, None, EventKind::Note { level: Level::Info, message: "quiet".into() }).unwrap();
        let second = sink.emit(Some(&"adopt".into()), Some(2), EventKind::WorkerText { text: "hi".into() }).unwrap();
        assert_eq!((first.seq, second.seq), (1, 2));
        assert_eq!(second.attempt, Some(2));
    }

    #[test]
    fn bad_requests_are_refused_before_any_worker_starts() {
        let places = Places {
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
        };
        let dir = tempfile::tempdir().unwrap();
        let mission = dir.path().join("old.md");
        std::fs::write(&mission, OLD).unwrap();
        let invalid = dir.path().join("bad.md");
        std::fs::write(&invalid, "PHASE: a | OBJECTIVE: x | DEPENDS: ghost\n").unwrap();
        let base = AdoptArgs { mission: mission.clone(), repo: None, runtime: None, out: None, force: false };
        assert_eq!(run_adopt(AdoptArgs { mission: dir.path().join("nope.md"), ..base.clone() }, &places), 2);
        assert_eq!(run_adopt(AdoptArgs { mission: invalid, ..base.clone() }, &places), 2);
        assert_eq!(run_adopt(AdoptArgs { repo: Some(dir.path().join("nope")), ..base.clone() }, &places), 2);
        assert_eq!(run_adopt(AdoptArgs { out: Some(mission.clone()), ..base }, &places), 2);
        assert_eq!(std::fs::read_to_string(mission).unwrap(), OLD, "the original is never touched");
    }
}
