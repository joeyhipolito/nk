//! `nk effort report`. Every log here is made in the test; none is read from this computer's own runs.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::effort::{EffortArgs, EffortReport, Group, MAX_LINES, NOT_RECORDED, build, render_json, render_text};
use nk_core::{
    AttemptResult, Event, EventKind, MissionSpec, PhaseId, PhaseKind, PhaseOutcome, PhaseSpec, RunId, RunOutcome, Tier, Usage, WorkerExit,
};
use nk_log::EVENTS_FILE;
use std::path::{Path, PathBuf};

/// What an attempt reported: tokens (input, output, cache read, cache write) and a cost, or nothing at all.
#[derive(Clone, Copy)]
enum Reported {
    Nothing,
    Usage { input: u64, output: u64, cache_read: u64, cache_write: u64, cost: Option<f64> },
}

/// A usage that reads `read` tokens (all of them input) and costs `cost`.
fn read(read: u64, cost: f64) -> Reported {
    Reported::Usage { input: read, output: 10, cache_read: 0, cache_write: 0, cost: Some(cost) }
}

struct Log {
    run: String,
    events: Vec<Event>,
}

fn phase_spec(id: &str, kind: PhaseKind, depends: &[&str]) -> PhaseSpec {
    PhaseSpec {
        id: id.into(),
        kind,
        objective: format!("do {id}"),
        persona: None,
        skills: vec![],
        depends: depends.iter().map(|d| PhaseId::from(*d)).collect(),
        runtime: None,
        tier: None,
        checks: vec![],
        max_attempts: None,
        timeout_secs: None,
    }
}

impl Log {
    /// A run that started at `at` in `repo` (the team's name for it) with these phases (`(id, kind, depends)`).
    fn start(run: &str, at: u64, repo: &str, phases: &[(&str, PhaseKind, &[&str])]) -> Log {
        let spec = MissionSpec {
            title: "t".into(),
            repo: None,
            base: None,
            allow_unchecked: true,
            phases: phases.iter().map(|(id, kind, depends)| phase_spec(id, *kind, depends)).collect(),
        };
        let mut log = Log { run: run.to_string(), events: Vec::new() };
        let ids = spec.phases.iter().map(|p| p.id.clone()).collect();
        log.push(at, None, None, EventKind::RunStarted { title: "t".into(), repo: None, phases: ids, spec, effort_recorded: false });
        log.push(
            at,
            None,
            None,
            EventKind::PlaceRecorded { repository: Some(nk_core::Named { id: None, name: repo.to_string() }), machine: None, base_ref: None, target: None, target_commit: None },
        );
        log
    }

    /// One work phase `build` in repo `crew`.
    fn build(run: &str, at: u64) -> Log {
        Log::start(run, at, "crew", &[("build", PhaseKind::Work, &[])])
    }

    fn push(&mut self, at: u64, phase: Option<&str>, attempt: Option<u32>, kind: EventKind) {
        let seq = self.events.len() as u64 + 1;
        self.events.push(Event { seq, at_ms: at, run: RunId::from(self.run.as_str()), phase: phase.map(PhaseId::from), attempt, kind });
    }

    /// An attempt that starts at `start`, ends at `start + 100` and reports `reported`.
    fn attempt(&mut self, phase: &str, n: u32, tier: Tier, effort: Option<&str>, start: u64, reported: Reported) -> &mut Self {
        self.push(start, Some(phase), Some(n), EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier, effort: effort.map(str::to_string) });
        let usage = match reported {
            Reported::Nothing => Usage::default(),
            Reported::Usage { input, output, cache_read, cache_write, cost } => {
                Usage { provider: "claude".into(), model: "m".into(), input_tokens: input, output_tokens: output, cache_read_tokens: cache_read, cache_write_tokens: cache_write, cost_usd: cost }
            }
        };
        let result = AttemptResult { exit: WorkerExit::Completed, usage, session: None, final_text: "done".into() };
        self.push(start + 100, Some(phase), Some(n), EventKind::AttemptFinished { result });
        self
    }

    /// This run's start says that efforts are recorded (every run the current nk starts says so).
    fn recorded(mut self) -> Log {
        for event in &mut self.events {
            if let EventKind::RunStarted { effort_recorded, .. } = &mut event.kind {
                *effort_recorded = true;
            }
        }
        self
    }

    /// An attempt the engine gives back: it crashes at once with nothing produced (no tokens, no text, no tool call).
    fn given_back(&mut self, phase: &str, n: u32, tier: Tier, effort: Option<&str>, start: u64) -> &mut Self {
        self.push(start, Some(phase), Some(n), EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier, effort: effort.map(str::to_string) });
        let exit = WorkerExit::Crashed { exit_code: Some(1), detail: "usage limit".into() };
        let result = AttemptResult { exit, usage: Usage::default(), session: None, final_text: String::new() };
        self.push(start + 10, Some(phase), Some(n), EventKind::AttemptFinished { result });
        self
    }

    fn started(&mut self, phase: &str, kind: PhaseKind, at: u64) -> &mut Self {
        self.push(at, Some(phase), None, EventKind::PhaseStarted { kind });
        self
    }

    fn passed(&mut self, phase: &str, at: u64) -> &mut Self {
        self.push(at, Some(phase), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Passed });
        self
    }

    fn failed(&mut self, phase: &str, at: u64) -> &mut Self {
        self.push(at, Some(phase), None, EventKind::PhaseFinished { outcome: PhaseOutcome::Failed { why: nk_core::FailReason::TimedOut } });
        self
    }

    fn blockers(&mut self, review: &str, at: u64, blockers: usize) -> &mut Self {
        let blockers = (0..blockers).map(|i| format!("blocker {i}")).collect();
        self.push(at, Some(review), None, EventKind::ReviewFinished { passed: false, blockers, warnings: vec![], earlier: Vec::new(), open_in_work: Vec::new(), open_elsewhere: Vec::new() });
        self
    }

    fn finish(&mut self, at: u64) -> &mut Self {
        self.push(at, None, None, EventKind::RunFinished { outcome: RunOutcome::Accepted });
        self
    }

    fn text(&self) -> String {
        self.events.iter().map(|e| serde_json::to_string(e).unwrap() + "\n").collect()
    }

    fn write(&self, runs: &Path) -> PathBuf {
        let dir = runs.join(&self.run);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(EVENTS_FILE);
        std::fs::write(&path, self.text()).unwrap();
        path
    }
}

/// A finished run with one work phase `build` of the given first-attempt effort, which passed on its first attempt, took
/// `took` ms and reported `reported`.
fn one_phase(run: &str, effort: Option<&str>, took: u64, reported: Reported) -> Log {
    let mut log = Log::build(run, 1_000);
    log.started("build", PhaseKind::Work, 1_000).attempt("build", 1, Tier::Work, effort, 1_000, reported).passed("build", 1_000 + took).finish(1_000 + took + 1);
    log
}

fn report_of(logs: &[Log]) -> EffortReport {
    let dir = tempfile::tempdir().unwrap();
    for log in logs {
        log.write(dir.path());
    }
    build(dir.path(), None).unwrap()
}

fn group_of<'a>(report: &'a EffortReport, effort: &str) -> &'a Group {
    report.groups.iter().find(|g| g.effort == effort).unwrap_or_else(|| panic!("no group {effort}: {:?}", report.groups))
}

#[test]
fn effort_flags_two_groups_that_differ_only_in_effort_give_two_rows_with_the_right_means() {
    let report = report_of(&[
        one_phase("run_a", Some("low"), 1_000, read(1_000, 1.0)),
        one_phase("run_b", Some("low"), 3_000, read(3_000, 3.0)),
        one_phase("run_c", Some("high"), 500, read(500, 0.5)),
    ]);
    assert_eq!((report.runs_read, report.skipped, report.not_finished), (3, 0, 0));
    assert_eq!(report.groups.len(), 2, "{:?}", report.groups);
    let low = group_of(&report, "low");
    assert_eq!((low.repository.as_str(), low.role, low.tier), ("crew", "work", Tier::Work));
    assert_eq!((low.phases, low.passed, low.passed_first_attempt, low.unknown_tokens, low.unknown_cost), (2, 2, 2, 0, 0));
    assert_eq!((low.mean_attempts, low.mean_tokens_read, low.mean_cost_usd, low.mean_time_ms), (1.0, Some(2_000.0), Some(2.0), Some(2_000.0)));
    assert_eq!(low.mean_blockers, Some(0.0));
    let high = group_of(&report, "high");
    assert_eq!((high.phases, high.mean_tokens_read, high.mean_cost_usd, high.mean_time_ms), (1, Some(500.0), Some(0.5), Some(500.0)));
}

#[test]
fn effort_flags_tokens_read_is_input_plus_cache_read_plus_cache_write_and_every_attempt_and_climb_is_counted() {
    let mut log = Log::build("run_a", 1_000);
    log.started("build", PhaseKind::Work, 1_000)
        .attempt("build", 1, Tier::Work, Some("low"), 1_000, Reported::Usage { input: 10, output: 5, cache_read: 100, cache_write: 20, cost: Some(0.5) })
        .attempt("build", 2, Tier::Think, Some("low"), 2_000, Reported::Usage { input: 1, output: 1, cache_read: 2, cache_write: 3, cost: Some(1.5) })
        .passed("build", 5_000)
        .finish(5_001);
    let report = report_of(&[log]);
    let g = group_of(&report, "low");
    assert_eq!(g.tier, Tier::Work, "the group is the tier the phase STARTED at");
    assert_eq!((g.mean_tokens_read, g.mean_cost_usd, g.mean_attempts), (Some(136.0), Some(2.0), 2.0));
    assert_eq!((g.passed, g.passed_first_attempt), (1, 0), "it needed a second attempt");
    assert_eq!(g.mean_time_ms, Some(4_000.0), "from the first attempt's start to the phase passing");
}

#[test]
fn effort_flags_a_phase_with_one_attempt_of_unknown_usage_is_left_out_of_the_cost_and_token_means_and_counted() {
    let mut unknown = Log::build("run_u", 1_000);
    unknown
        .started("build", PhaseKind::Work, 1_000)
        .attempt("build", 1, Tier::Work, Some("low"), 1_000, Reported::Nothing)
        .attempt("build", 2, Tier::Think, Some("low"), 2_000, read(9_999, 99.0))
        .passed("build", 4_000)
        .finish(4_001);
    let report = report_of(&[unknown, one_phase("run_k", Some("low"), 2_000, read(1_000, 2.0))]);
    let g = group_of(&report, "low");
    assert_eq!((g.phases, g.passed, g.unknown_tokens, g.unknown_cost), (2, 2, 1, 1));
    assert_eq!((g.mean_tokens_read, g.mean_cost_usd), (Some(1_000.0), Some(2.0)), "the unknown phase is not counted as zero, nor as what it did report");
    assert_eq!(g.mean_time_ms, Some(2_500.0), "time is known for both");
    assert_eq!(g.mean_attempts, 1.5, "attempts are known for both");
    // With nothing known at all the means are unknown, not 0.
    let alone = report_of(&[{
        let mut log = Log::build("run_x", 1_000);
        log.started("build", PhaseKind::Work, 1_000).attempt("build", 1, Tier::Work, Some("low"), 1_000, Reported::Nothing).passed("build", 2_000).finish(2_001);
        log
    }]);
    let g = group_of(&alone, "low");
    assert_eq!((g.mean_tokens_read, g.mean_cost_usd, g.unknown_tokens, g.unknown_cost), (None, None, 1, 1));
    let text = render_text(&alone, Path::new("/runs"), None);
    assert!(text.contains("1 unknown tokens; 1 unknown cost"), "{text}");
    // A cost that is known to be 0 is a known cost.
    let free = report_of(&[one_phase("run_f", Some("low"), 1_000, Reported::Usage { input: 0, output: 0, cache_read: 0, cache_write: 0, cost: Some(0.0) })]);
    assert_eq!((group_of(&free, "low").mean_cost_usd, group_of(&free, "low").unknown_cost), (Some(0.0), 0));
}

#[test]
fn effort_flags_a_phase_that_failed_is_counted_as_not_passed_and_is_not_in_the_cost_to_passed_means() {
    let mut failed = Log::build("run_f", 1_000);
    failed.started("build", PhaseKind::Work, 1_000).attempt("build", 1, Tier::Work, Some("low"), 1_000, read(50_000, 50.0)).failed("build", 9_000).finish(9_001);
    let report = report_of(&[failed, one_phase("run_p", Some("low"), 2_000, read(1_000, 2.0))]);
    let g = group_of(&report, "low");
    assert_eq!((g.phases, g.passed, g.passed_first_attempt), (2, 1, 1));
    assert_eq!((g.mean_tokens_read, g.mean_cost_usd, g.mean_time_ms), (Some(1_000.0), Some(2.0), Some(2_000.0)));
    assert_eq!(g.mean_attempts, 1.0, "attempts count every phase");
    assert_eq!((g.unknown_tokens, g.unknown_cost), (0, 0), "the failed phase's usage is known, only left out");
}

#[test]
fn effort_flags_nine_phases_say_too_few_to_compare_and_ten_do_not() {
    let many = |n: usize| -> EffortReport {
        let logs: Vec<Log> = (0..n).map(|i| one_phase(&format!("run_{i:03}"), Some("low"), 1_000, read(100, 0.1))).collect();
        report_of(&logs)
    };
    let nine = render_text(&many(9), Path::new("/runs"), None);
    assert!(nine.contains("too few to compare"), "{nine}");
    assert!(many(9).groups[0].too_few());
    let ten = render_text(&many(10), Path::new("/runs"), None);
    assert!(!ten.contains("too few to compare"), "{ten}");
    assert!(!many(10).groups[0].too_few());
    assert_eq!(render_json(&many(9))["groups"][0]["too_few_to_compare"], true);
    assert_eq!(render_json(&many(10))["groups"][0]["too_few_to_compare"], false);
}

#[test]
fn effort_flags_a_log_cut_in_the_middle_of_a_line_or_with_an_event_it_does_not_know_is_skipped_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    one_phase("run_a", Some("low"), 1_000, read(100, 0.1)).write(dir.path());
    // Cut in the middle of its last line: no newline, half an event.
    let cut = one_phase("run_b", Some("low"), 1_000, read(100, 0.1)).text();
    let dirb = dir.path().join("run_b");
    std::fs::create_dir_all(&dirb).unwrap();
    std::fs::write(dirb.join(EVENTS_FILE), &cut[..cut.len() - 20]).unwrap();
    // Cut in the middle of a line that is not the last.
    let mut lines: Vec<String> = one_phase("run_c", Some("low"), 1_000, read(100, 0.1)).text().lines().map(str::to_string).collect();
    lines[2].truncate(30);
    let dirc = dir.path().join("run_c");
    std::fs::create_dir_all(&dirc).unwrap();
    std::fs::write(dirc.join(EVENTS_FILE), lines.join("\n") + "\n").unwrap();
    // An event this nk has never heard of.
    let mut lines: Vec<String> = one_phase("run_d", Some("low"), 1_000, read(100, 0.1)).text().lines().map(str::to_string).collect();
    lines.insert(2, r#"{"seq":3,"at_ms":1000,"run":"run_d","phase":null,"attempt":null,"type":"something_from_a_later_version","x":1}"#.to_string());
    let dird = dir.path().join("run_d");
    std::fs::create_dir_all(&dird).unwrap();
    std::fs::write(dird.join(EVENTS_FILE), lines.join("\n") + "\n").unwrap();
    // An empty log.
    let dire = dir.path().join("run_e");
    std::fs::create_dir_all(&dire).unwrap();
    std::fs::write(dire.join(EVENTS_FILE), "").unwrap();

    let report = build(dir.path(), None).unwrap();
    assert_eq!((report.runs_read, report.skipped, report.not_finished), (1, 4, 0));
    assert_eq!(group_of(&report, "low").phases, 1, "only the whole log is counted");
    let text = render_text(&report, dir.path(), None);
    assert!(text.contains("4 skipped"), "{text}");
}

#[test]
fn effort_flags_a_run_that_has_not_finished_is_left_out_and_counted_apart() {
    let mut running = Log::build("run_r", 1_000);
    running.started("build", PhaseKind::Work, 1_000).attempt("build", 1, Tier::Work, Some("low"), 1_000, read(100, 0.1));
    let report = report_of(&[running, one_phase("run_k", Some("low"), 1_000, read(100, 0.1))]);
    assert_eq!((report.runs_read, report.skipped, report.not_finished), (1, 0, 1));
    assert_eq!(group_of(&report, "low").phases, 1);
    assert!(render_text(&report, Path::new("/runs"), None).contains("1 run not finished"));
}

#[test]
fn effort_flags_a_log_from_before_the_effort_was_recorded_lands_in_not_recorded_and_is_never_guessed() {
    // A literal line as a log written before the effort field existed holds it: no `effort` key.
    let old = Log::build("run_old", 1_000);
    let mut text = old.text();
    text += r#"{"seq":3,"at_ms":1000,"run":"run_old","phase":"build","attempt":null,"type":"phase_started","kind":"work"}"#;
    text += "\n";
    text += r#"{"seq":4,"at_ms":1000,"run":"run_old","phase":"build","attempt":1,"type":"attempt_started","runtime":"claude","model":"m","tier":"work"}"#;
    text += "\n";
    text += r#"{"seq":5,"at_ms":1100,"run":"run_old","phase":"build","attempt":1,"type":"attempt_finished","result":{"exit":{"how":"completed"},"usage":{"provider":"claude","model":"m","input_tokens":7,"output_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"cost_usd":0.25},"session":null,"final_text":"done"}}"#;
    text += "\n";
    text += r#"{"seq":6,"at_ms":2000,"run":"run_old","phase":"build","attempt":null,"type":"phase_finished","outcome":{"outcome":"passed"}}"#;
    text += "\n";
    text += r#"{"seq":7,"at_ms":2001,"run":"run_old","phase":null,"attempt":null,"type":"run_finished","outcome":{"outcome":"accepted"}}"#;
    text += "\n";
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("run_old");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(EVENTS_FILE), text).unwrap();
    one_phase("run_new", Some("low"), 1_000, read(100, 0.1)).write(dir.path());
    let report = build(dir.path(), None).unwrap();
    assert_eq!((report.runs_read, report.skipped), (2, 0));
    let efforts: Vec<&str> = report.groups.iter().map(|g| g.effort.as_str()).collect();
    assert_eq!(efforts, ["low", "not recorded"], "{efforts:?}");
    let old = group_of(&report, NOT_RECORDED);
    assert_eq!((old.phases, old.mean_tokens_read, old.mean_cost_usd), (1, Some(7.0), Some(0.25)));
}

#[test]
fn effort_flags_a_work_phase_counts_the_blockers_its_reviews_raised_and_a_review_has_none_to_count() {
    let phases: &[(&str, PhaseKind, &[&str])] = &[("build", PhaseKind::Work, &[]), ("look", PhaseKind::Review, &["build"])];
    let mut log = Log::start("run_a", 1_000, "crew", phases);
    log.started("build", PhaseKind::Work, 1_000)
        .attempt("build", 1, Tier::Work, Some("low"), 1_000, read(100, 0.1))
        .passed("build", 1_500)
        .started("look", PhaseKind::Review, 1_600)
        .attempt("look", 1, Tier::Work, None, 1_600, read(10, 0.01))
        .blockers("look", 1_800, 2)
        .started("build", PhaseKind::Work, 1_900)
        .attempt("build", 2, Tier::Work, Some("low"), 1_900, read(100, 0.1))
        .passed("build", 2_500)
        .attempt("look", 2, Tier::Work, None, 2_600, read(10, 0.01))
        .blockers("look", 2_800, 0)
        .passed("look", 2_900)
        .finish(3_000);
    let report = report_of(&[log]);
    assert_eq!(report.groups.len(), 2);
    let work = group_of(&report, "low");
    assert_eq!((work.role, work.mean_blockers, work.mean_attempts, work.passed_first_attempt), ("work", Some(2.0), 2.0, 1));
    assert_eq!(work.mean_time_ms, Some(1_500.0), "from the first attempt to the phase passing again");
    let review = group_of(&report, NOT_RECORDED);
    assert_eq!((review.role, review.mean_blockers), ("review", None));
    assert_eq!(render_json(&report)["groups"][1]["role"], "review", "reviews are listed after the work, with their own role");
}

#[test]
fn effort_flags_repository_role_and_tier_each_make_a_group_of_their_own() {
    let mut other_repo = Log::start("run_b", 1_000, "other", &[("build", PhaseKind::Work, &[])]);
    other_repo.started("build", PhaseKind::Work, 1_000).attempt("build", 1, Tier::Work, Some("low"), 1_000, read(1, 0.1)).passed("build", 1_100).finish(1_200);
    let mut thinker = Log::build("run_c", 1_000);
    thinker.started("build", PhaseKind::Work, 1_000).attempt("build", 1, Tier::Think, Some("low"), 1_000, read(1, 0.1)).passed("build", 1_100).finish(1_200);
    let report = report_of(&[one_phase("run_a", Some("low"), 100, read(1, 0.1)), other_repo, thinker]);
    assert_eq!(report.groups.len(), 3, "{:?}", report.groups);
    let keys: Vec<(&str, &str, Tier)> = report.groups.iter().map(|g| (g.repository.as_str(), g.role, g.tier)).collect();
    assert_eq!(keys, [("crew", "work", Tier::Work), ("crew", "work", Tier::Think), ("other", "work", Tier::Work)]);
}

#[test]
fn effort_flags_since_keeps_only_the_runs_that_started_in_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let mut old = one_phase("run_old", Some("low"), 1_000, read(100, 0.1));
    old.events.iter_mut().for_each(|e| e.at_ms = 100);
    old.write(dir.path());
    one_phase("run_new", Some("low"), 1_000, read(100, 0.1)).write(dir.path());
    assert_eq!(build(dir.path(), None).unwrap().runs_read, 2);
    let within = build(dir.path(), Some(500)).unwrap();
    assert_eq!((within.runs_read, within.skipped, within.not_finished), (1, 0, 0), "a run outside the window is not a skipped one");
}

#[test]
fn effort_flags_the_text_is_at_most_40_lines_however_many_groups_and_json_has_them_all() {
    let logs: Vec<Log> = (0..60)
        .map(|i| {
            let mut log = Log::start(&format!("run_{i:03}"), 1_000, &format!("repo{i:02}"), &[("build", PhaseKind::Work, &[])]);
            log.started("build", PhaseKind::Work, 1_000).attempt("build", 1, Tier::Work, Some("low"), 1_000, read(1, 0.1)).passed("build", 1_100).finish(1_200);
            log
        })
        .collect();
    let report = report_of(&logs);
    assert_eq!(report.groups.len(), 60);
    let text = render_text(&report, Path::new("/runs"), Some(30));
    assert!(text.lines().count() <= MAX_LINES, "{} lines", text.lines().count());
    assert!(text.contains("more groups") && text.contains("--json") && text.contains("from the last 30 days"), "{text}");
    assert_eq!(render_json(&report)["groups"].as_array().unwrap().len(), 60);
    // A few groups fit and nothing is left out.
    let few = render_text(&report_of(&logs[..3]), Path::new("/runs"), None);
    assert!(!few.contains("more groups") && few.lines().count() <= MAX_LINES);
}

#[test]
fn effort_flags_it_reads_only_and_an_empty_folder_says_so() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..3 {
        one_phase(&format!("run_{i}"), Some("low"), 1_000, read(100, 0.1)).write(dir.path());
    }
    let snapshot = |root: &Path| -> Vec<(String, String)> {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            for file in std::fs::read_dir(entry.path()).unwrap() {
                let file = file.unwrap();
                all.push((file.path().display().to_string(), std::fs::read_to_string(file.path()).unwrap()));
            }
        }
        all.sort();
        all
    };
    let before = snapshot(dir.path());
    let report = build(dir.path(), None).unwrap();
    let _ = (render_text(&report, dir.path(), None), render_json(&report));
    assert_eq!(snapshot(dir.path()), before, "nothing was written, changed or removed");
    let none = tempfile::tempdir().unwrap();
    let empty = build(none.path(), None).unwrap();
    assert!(render_text(&empty, none.path(), None).starts_with("no runs in "), "{}", render_text(&empty, none.path(), None));
    let missing = build(&none.path().join("nope"), None).unwrap();
    assert_eq!((missing.runs_read, missing.groups.len()), (0, 0), "a folder that is not there holds no runs");
}

#[test]
fn effort_flags_the_arguments_are_report_since_days_and_json() {
    use crate::args::{Command, Parsed, parse_args};
    let parse = |line: &str| parse_args(&line.split_whitespace().map(str::to_string).collect::<Vec<_>>());
    let args = |line: &str| match parse(line) {
        Ok(Parsed::Invocation { command: Command::EffortReport(args), .. }) => args,
        other => panic!("not an effort report: {other:?}"),
    };
    assert_eq!(args("effort report"), EffortArgs { since_days: None, json: false });
    assert_eq!(args("effort report --since 7 --json"), EffortArgs { since_days: Some(7), json: true });
    assert_eq!(args("effort report --since=30"), EffortArgs { since_days: Some(30), json: false });
    match parse("--runs-dir /x effort report") {
        Ok(Parsed::Invocation { dirs, .. }) => assert_eq!(dirs.runs, Some(PathBuf::from("/x"))),
        other => panic!("{other:?}"),
    }
    for (line, said) in [
        ("effort", "needs a subcommand"),
        ("effort bogus", "takes `report`"),
        ("effort report --since 0", "--since must be a whole number of days, 1 or more, not `0`"),
        ("effort report --since soon", "not `soon`"),
        ("effort report --bogus", "unknown flag --bogus"),
    ] {
        let why = parse(line).unwrap_err();
        assert!(why.contains(said), "{line}: {why}");
    }
}


// ---------------------------------------------------------------- after the review

#[test]
fn effort_flags_an_attempt_with_tokens_and_no_cost_has_known_tokens_and_an_unknown_cost() {
    // A Codex phase with no price file: 40000 tokens, no cost.
    let tokens_only = Reported::Usage { input: 40_000, output: 10, cache_read: 0, cache_write: 0, cost: None };
    let report = report_of(&[one_phase("run_a", Some("low"), 1_000, tokens_only), one_phase("run_b", Some("low"), 1_000, read(1_000, 2.0))]);
    let g = group_of(&report, "low");
    assert_eq!((g.unknown_tokens, g.unknown_cost), (0, 1), "each kind of unknown is counted on its own");
    assert_eq!((g.mean_tokens_read, g.mean_cost_usd), (Some(20_500.0), Some(2.0)), "tokens over both phases, cost over the one that had it");
    let alone = report_of(&[one_phase("run_a", Some("low"), 1_000, tokens_only)]);
    let g = group_of(&alone, "low");
    assert_eq!((g.mean_tokens_read, g.mean_cost_usd), (Some(40_000.0), None));
    let text = render_text(&alone, Path::new("/runs"), None);
    assert!(text.contains("1 unknown cost") && !text.contains("unknown tokens"), "{text}");
    assert_eq!(render_json(&alone)["groups"][0]["unknown_cost"], 1);
    assert_eq!(render_json(&alone)["groups"][0]["unknown_tokens"], 0);
}

#[test]
fn effort_flags_an_attempt_that_started_and_never_finished_makes_both_unknown_and_the_phase_still_counts() {
    let mut log = Log::build("run_a", 1_000);
    log.started("build", PhaseKind::Work, 1_000);
    log.push(1_000, Some("build"), Some(1), EventKind::AttemptStarted { runtime: nk_core::Runtime::Claude, model: "m".into(), tier: Tier::Work, effort: Some("low".into()) });
    log.passed("build", 2_000).finish(2_001);
    let report = report_of(&[log]);
    let g = group_of(&report, "low");
    assert_eq!((g.phases, g.passed, g.unknown_tokens, g.unknown_cost), (1, 1, 1, 1));
    assert_eq!((g.mean_tokens_read, g.mean_cost_usd, g.mean_time_ms, g.mean_attempts), (None, None, Some(1_000.0), 1.0));
}

#[test]
fn effort_flags_the_text_has_a_passed_column_so_failed_phases_cannot_hide() {
    // Ten phases of which four failed: the row says 10 phases and 6 passed.
    let logs: Vec<Log> = (0..10)
        .map(|i| {
            let mut log = Log::build(&format!("run_{i:02}"), 1_000);
            log.started("build", PhaseKind::Work, 1_000).attempt("build", 1, Tier::Work, Some("low"), 1_000, read(100, 1.0));
            if i < 4 { log.failed("build", 2_000) } else { log.passed("build", 2_000) };
            log.finish(2_001);
            log
        })
        .collect();
    let text = render_text(&report_of(&logs), Path::new("/runs"), None);
    let squeeze = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let header = text.lines().find(|l| l.contains("repository")).expect("a header");
    assert!(squeeze(header).contains("phases passed 1st try attempts"), "{header}");
    let row = text.lines().find(|l| l.starts_with("crew")).expect("a row");
    assert!(squeeze(row).starts_with("crew work work low 10 6 6 1.0"), "{row}");
    assert_eq!(render_json(&report_of(&logs))["groups"][0]["passed"], 6);
}

#[test]
fn effort_flags_an_attempt_the_engine_gave_back_is_not_an_attempt_and_not_an_unknown() {
    // Attempt 1 could not start (a usage limit), the person said go, attempt 2 passed.
    let mut log = Log::build("run_a", 1_000);
    log.started("build", PhaseKind::Work, 1_000)
        .given_back("build", 1, Tier::Quick, Some("low"), 1_000)
        .attempt("build", 2, Tier::Work, Some("low"), 5_000, read(1_000, 1.0))
        .passed("build", 6_000)
        .finish(6_001);
    let report = report_of(&[log]);
    let g = group_of(&report, "low");
    assert_eq!((g.mean_attempts, g.passed_first_attempt), (1.0, 1), "one real attempt, and it passed");
    assert_eq!((g.unknown_tokens, g.unknown_cost), (0, 0), "the given-back attempt spent nothing and is not an unknown");
    assert_eq!((g.mean_tokens_read, g.mean_cost_usd), (Some(1_000.0), Some(1.0)));
    assert_eq!(g.tier, Tier::Work, "the group is the tier of the first REAL attempt");
    assert_eq!(g.mean_time_ms, Some(1_000.0), "time runs from the first real attempt's start");
    // A crash that did something (a tool call) is a real attempt.
    let mut real = Log::build("run_b", 1_000);
    real.started("build", PhaseKind::Work, 1_000).given_back("build", 1, Tier::Work, Some("low"), 1_000);
    real.push(1_005, Some("build"), Some(1), EventKind::ToolCall { call_id: "c".into(), tool: "Bash".into(), summary: "ls".into() });
    real.attempt("build", 2, Tier::Think, Some("low"), 2_000, read(10, 0.1)).passed("build", 3_000).finish(3_001);
    let g = group_of(&report_of(&[real]), "low").clone();
    assert_eq!((g.mean_attempts, g.passed_first_attempt), (2.0, 0), "an attempt that did something counts, and the first try failed");
}

#[test]
fn effort_flags_first_try_is_the_first_real_attempt_of_the_first_round_and_a_review_send_back_does_not_undo_it() {
    let phases: &[(&str, PhaseKind, &[&str])] = &[("build", PhaseKind::Work, &[]), ("look", PhaseKind::Review, &["build"])];
    // Checks pass on attempt 1, a review sends it back, the fix passes: still a first try, two attempts.
    let mut sent_back = Log::start("run_a", 1_000, "crew", phases);
    sent_back
        .started("build", PhaseKind::Work, 1_000)
        .attempt("build", 1, Tier::Work, Some("low"), 1_000, read(100, 1.0))
        .passed("build", 1_500)
        .started("look", PhaseKind::Review, 1_600)
        .attempt("look", 1, Tier::Work, None, 1_600, read(10, 0.1))
        .blockers("look", 1_800, 1)
        .started("build", PhaseKind::Work, 1_900)
        .attempt("build", 2, Tier::Work, Some("low"), 1_900, read(100, 1.0))
        .passed("build", 2_500)
        .attempt("look", 2, Tier::Work, None, 2_600, read(10, 0.1))
        .passed("look", 2_900)
        .finish(3_000);
    // Attempt 1 fails its checks, attempt 2 passes: not a first try.
    let mut retried = Log::build("run_b", 1_000);
    retried
        .started("build", PhaseKind::Work, 1_000)
        .attempt("build", 1, Tier::Work, Some("low"), 1_000, read(100, 1.0))
        .attempt("build", 2, Tier::Think, Some("low"), 2_000, read(100, 1.0))
        .passed("build", 3_000)
        .finish(3_001);
    let report = report_of(&[sent_back, retried]);
    let g = group_of(&report, "low");
    assert_eq!((g.phases, g.passed, g.passed_first_attempt), (2, 2, 1), "{g:?}");
    assert_eq!(g.mean_attempts, 2.0);
}

#[test]
fn effort_flags_blockers_are_summed_over_the_reviews_of_a_phase_and_averaged_over_every_phase_of_the_group() {
    // `look` depends on both work phases and `again` on `a` only; `b` fails. Blockers: look 2 and again 1.
    let phases: &[(&str, PhaseKind, &[&str])] = &[
        ("a", PhaseKind::Work, &[]),
        ("b", PhaseKind::Work, &[]),
        ("look", PhaseKind::Review, &["a", "b"]),
        ("again", PhaseKind::Review, &["a"]),
    ];
    let mut log = Log::start("run_a", 1_000, "crew", phases);
    log.started("a", PhaseKind::Work, 1_000).attempt("a", 1, Tier::Work, Some("low"), 1_000, read(1, 0.1)).passed("a", 1_100);
    log.started("b", PhaseKind::Work, 1_100).attempt("b", 1, Tier::Work, Some("low"), 1_100, read(1, 0.1)).failed("b", 1_200);
    log.started("look", PhaseKind::Review, 1_300).blockers("look", 1_400, 2);
    log.blockers("again", 1_500, 1).finish(1_600);
    let report = report_of(&[log]);
    let g = group_of(&report, "low");
    // a: 2 + 1 = 3; b: 2; the group has two phases of which one passed: (3 + 2) / 2.
    assert_eq!((g.phases, g.passed, g.mean_blockers), (2, 1, Some(2.5)));
}

#[test]
fn effort_flags_a_window_judges_a_log_whose_last_line_was_cut_by_its_first_line() {
    let dir = tempfile::tempdir().unwrap();
    let cut = |run: &str, at: u64| {
        let mut log = one_phase(run, Some("low"), 1_000, read(100, 0.1));
        log.events.iter_mut().for_each(|e| e.at_ms += at);
        let text = log.text();
        let folder = dir.path().join(run);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(EVENTS_FILE), &text[..text.len() - 20]).unwrap();
    };
    cut("run_old", 0);
    cut("run_new", 1_000_000);
    // Torn in the middle of the file: nothing says when it started.
    let folder = dir.path().join("run_bad");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(EVENTS_FILE), "{\"seq\":1,\nnot json\n").unwrap();
    let report = build(dir.path(), Some(500_000)).unwrap();
    assert_eq!((report.runs_read, report.skipped, report.not_finished), (0, 2, 0), "run_old is outside the window; run_new and run_bad are skipped");
    let all = build(dir.path(), None).unwrap();
    assert_eq!(all.skipped, 3);
}

#[test]
fn effort_flags_a_run_that_records_efforts_has_a_default_group_and_one_that_does_not_has_not_recorded() {
    let recorded = one_phase("run_a", None, 1_000, read(100, 1.0)).recorded();
    let old = one_phase("run_b", None, 1_000, read(300, 3.0));
    // An old run carried on by this build: its start has no marker, and an attempt the new build started says its effort.
    let carried = one_phase("run_c", Some("low"), 1_000, read(500, 5.0));
    let report = report_of(&[recorded, old, carried]);
    let efforts: Vec<&str> = report.groups.iter().map(|g| g.effort.as_str()).collect();
    assert_eq!(efforts, ["default", "low", "not recorded"], "{efforts:?}");
    assert_eq!(group_of(&report, "default").mean_tokens_read, Some(100.0));
    assert_eq!(group_of(&report, NOT_RECORDED).mean_tokens_read, Some(300.0));
    assert_eq!(group_of(&report, "low").mean_tokens_read, Some(500.0));
}
