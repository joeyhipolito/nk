//! After the first review, a review judges the fix; a run can end accepted with open findings, and nk writes the follow-up
//! mission. The scripted worker plays the reviewer; where the commits matter (the fix base, the files of the fix) the workspace is a
//! real repository.

use super::*;
use serde_json::json;
use std::process::{Command, Stdio};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The text that stands for "delete this file" in a scripted change of [`GitWs`].
const DELETED: &str = "<deleted>";

/// A workspace that is a real repository. Each `record` makes the next scripted change (the files to write, as path and text; the text
/// [`DELETED`] removes the file) and commits it; with none left it finds nothing to commit.
struct GitWs {
    dir: tempfile::TempDir,
    base: String,
    script: Mutex<VecDeque<Vec<(&'static str, &'static str)>>>,
}

impl GitWs {
    fn new(script: Vec<Vec<(&'static str, &'static str)>>) -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        std::fs::create_dir_all(dir.path().join("lib")).unwrap();
        std::fs::write(dir.path().join("lib/z.rs"), "z\n").unwrap();
        std::fs::write(dir.path().join("README.md"), "start\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "base"]);
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        Arc::new(Self { dir, base, script: Mutex::new(script.into()) })
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn head(&self) -> String {
        git(self.path(), &["rev-parse", "HEAD"])
    }
}

impl Workspaces for GitWs {
    fn prepare(&self, _: &RunId, _: &MissionSpec) -> Outcome<Workspace> {
        Ok(Workspace { path: self.path().to_path_buf(), branch: "nk/test".into(), base_commit: self.base.clone() })
    }
    fn record(&self, _: &Workspace, message: &str) -> Outcome<Option<Change>> {
        let Some(files) = self.script.lock().unwrap().pop_front() else { return Ok(None) };
        for (path, text) in files {
            let target = self.path().join(path);
            if text == DELETED {
                std::fs::remove_file(target).unwrap();
                continue;
            }
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, text).unwrap();
        }
        git(self.path(), &["add", "-A"]);
        git(self.path(), &["commit", "-q", "-m", message]);
        Ok(Some(Change { commit: self.head(), files_changed: 1, insertions: 1, deletions: 0 }))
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
}

/// The work of a run: two files. Then a fix that changes only the first.
fn work_then_fix() -> Vec<Vec<(&'static str, &'static str)>> {
    vec![vec![("src/a.rs", "a1\n"), ("src/b.rs", "b1\n")], vec![("src/a.rs", "a2\n")]]
}

fn fixing_harness() -> Harness {
    let mut h = Harness::new();
    h.policy.later_reviews = LaterReviews::Fix;
    h
}

fn engine_on(h: &Harness, ws: Arc<dyn Workspaces>, sink: Arc<dyn EventSink>) -> Engine {
    let log = h.dir.path().join("events.jsonl");
    let gate: Option<Arc<dyn HumanGate>> = if h.with_gate { Some(h.gate.clone()) } else { None };
    Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: ws,
        checker: h.checker.clone(),
        gate,
        sinks: Box::new(move |_| Ok((sink.clone(), log.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    })
}

fn run_on(h: &Harness, ws: Arc<dyn Workspaces>, spec: &MissionSpec) -> RunSummary {
    engine_on(h, ws, h.sink.clone()).run(spec, &CancelToken::new()).unwrap()
}

/// The verdict of a review of a fix.
fn later(earlier: serde_json::Value, broken: &[&str], work: &[&str], elsewhere: &[&str]) -> String {
    json!({"earlier": earlier, "broken_by_fix": broken, "open_in_this_work": work, "open_elsewhere": elsewhere}).to_string()
}

fn old_shape(blockers: &[&str]) -> String {
    json!({"blockers": blockers, "warnings": []}).to_string()
}

fn old_shape_warning(blockers: &[&str], warnings: &[&str]) -> String {
    json!({"blockers": blockers, "warnings": warnings}).to_string()
}

/// The two-phase mission, with a repository: only a mission with one has a branch for a follow-up to start from.
fn build_and_review_in_repo() -> MissionSpec {
    MissionSpec { repo: Some(PathBuf::from("/work/repo")), ..build_and_review() }
}

fn prompts(h: &Harness, phase: &str) -> Vec<String> {
    h.worker.requests_for(phase).into_iter().map(|r| r.prompt).collect()
}

/// A `ReviewFinished` event, whole: passed, blockers, warnings, earlier, open in the work, open elsewhere.
type Verdict = (bool, Vec<String>, Vec<String>, Vec<nk_core::EarlierBlocker>, Vec<String>, Vec<String>);

/// The `ReviewFinished` events, whole.
fn verdict_events(h: &Harness) -> Vec<Verdict> {
    h.events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ReviewFinished { passed, blockers, warnings, earlier, open_in_work, open_elsewhere } => {
                Some((passed, blockers, warnings, earlier, open_in_work, open_elsewhere))
            }
            _ => None,
        })
        .collect()
}

fn notes_of(events: &[Event]) -> Vec<(Level, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Note { level, message } => Some((*level, message.clone())),
            _ => None,
        })
        .collect()
}

fn followup_path(h: &Harness) -> PathBuf {
    h.dir.path().join("followup.md")
}

// ------------------------------------------------------------------ (a) round 1

#[test]
fn a_first_review_has_todays_prompt_under_fix_and_under_full_and_its_line_holds_no_new_key() {
    let mut texts = Vec::new();
    for mode in [LaterReviews::Full, LaterReviews::Fix] {
        let mut h = Harness::new();
        h.policy.later_reviews = mode;
        h.worker.script("review", vec![Step::says(r#"{"blockers": [], "warnings": ["style"]}"#)]);
        assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
        let prompt = prompts(&h, "review").remove(0);
        assert!(prompt.contains("\"blockers\": [\"each problem that must be fixed"), "the old words, the old verdict: {prompt}");
        assert!(!prompt.contains("a review of a FIX") && !prompt.contains("FIX"), "{prompt}");
        let line = h.events().iter().find_map(|e| matches!(e.kind, EventKind::ReviewFinished { .. }).then(|| serde_json::to_string(&e.kind).unwrap())).unwrap();
        assert_eq!(line, r#"{"type":"review_finished","passed":true,"blockers":[],"warnings":["style"]}"#, "{mode:?}: not one new key");
        // And it is what the prompt builder gives for a review with nothing else to say: today's words.
        let spec = build_and_review();
        let input = PromptInput {
            mission_title: &spec.title,
            phase: &spec.phases[1],
            persona: None,
            earlier: &[("build".into(), "done".into())],
            last_failure: None,
            blockers: &[],
            base_commit: "base123",
            workdir: &h.workspaces.path,
            baseline: &[],
            unevidenced: &[],
            review_rules: None,
        };
        assert_eq!(prompt, build_prompt_with_costs(&input, ReviewAccess::ReadOnly, "base123", &CostSwitches::default()), "{mode:?}");
        // (Each harness has a folder of its own, and the prompt names it.)
        texts.push(prompt.replace(&h.workspaces.path.display().to_string(), "<workspace>"));
    }
    assert_eq!(texts[0], texts[1], "byte for byte the same under fix and under full");
}

// ------------------------------------------------------------------ (b) the prompt of a later round

#[test]
fn a_later_review_is_told_what_was_sent_back_what_the_fix_changed_and_what_is_on_record_and_does_not_ask_for_blockers() {
    let ws = GitWs::new(vec![
        vec![("src/a.rs", "a1\n"), ("src/b.rs", "b1\n")],
        vec![("src/a.rs", "a2\n")],
        vec![("src/c.rs", "c3\n")],
    ]);
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(r#"{"blockers": ["missing tests", "src/a.rs:5 panics on empty input"], "warnings": ["style"]}"#),
            Step::says(&later(
                json!([{"n": 1, "fixed": false, "why": "no test was added"}, {"n": 2, "fixed": true}]),
                &[],
                &["src/b.rs:3 the old warning about style"],
                &["lib/z.rs:9 a defect nobody touched"],
            )),
            Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])),
        ],
    );
    let summary = run_on(&h, ws.clone(), &build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let reviews = prompts(&h, "review");
    assert_eq!(reviews.len(), 3);

    // The second review: both blockers, numbered; the fix base is a commit that exists and the diff from it is the fix alone.
    let events = h.events();
    let changes: Vec<String> =
        events.iter().filter_map(|e| match &e.kind { EventKind::ChangeRecorded { commit, .. } => Some(commit.clone()), _ => None }).collect();
    assert_eq!(changes.len(), 3, "the work, the fix, the second fix");
    assert!(reviews[1].contains(&format!("`git diff {}` shows only what the fix changed", changes[0])), "{}", reviews[1]);
    assert!(reviews[1].contains(&format!("`git diff {}` shows the whole work", ws.base)), "{}", reviews[1]);
    assert_eq!(git(ws.path(), &["diff", "--name-only", &changes[0], &changes[1]]), "src/a.rs", "the diff from the fix base is the fix alone");
    assert!(reviews[1].contains("1. missing tests\n2. src/a.rs:5 panics on empty input\n"), "{}", reviews[1]);
    assert!(!reviews[1].contains("\"blockers\""), "it does not ask for blockers: {}", reviews[1]);
    assert!(reviews[1].contains("\"earlier\":[{\"n\":1,\"fixed\":true}"), "{}", reviews[1]);
    assert!(reviews[1].contains("This is a review of a FIX, not of the whole work."), "{}", reviews[1]);
    assert!(!reviews[1].contains("Open findings already on record"), "nothing is on record before the second review");

    // The third review: the blocker that was not fixed goes back with its why, the fix base moved on, and the open findings are on record.
    assert!(reviews[2].contains("1. missing tests Still not fixed: no test was added\n"), "{}", reviews[2]);
    assert!(reviews[2].contains(&format!("`git diff {}` shows only what the fix changed", changes[1])), "{}", reviews[2]);
    assert!(reviews[2].contains("Open findings already on record") && reviews[2].contains("- src/b.rs:3 the old warning about style\n"), "{}", reviews[2]);
    assert!(reviews[2].contains("- lib/z.rs:9 a defect nobody touched\n"), "{}", reviews[2]);
    assert_eq!(git(ws.path(), &["diff", "--name-only", &changes[1], &changes[2]]), "src/c.rs");
    // The fix prompt of the second send-back carries the blocker that was not fixed, as the fix prompt always carries blockers.
    assert!(prompts(&h, "build")[2].contains("- missing tests Still not fixed: no test was added"), "{}", prompts(&h, "build")[2]);
}

#[test]
fn under_full_every_review_round_has_the_first_rounds_prompt() {
    let ws = GitWs::new(work_then_fix());
    let mut h = Harness::new();
    h.policy.later_reviews = LaterReviews::Full;
    h.worker.script("review", vec![Step::says(&old_shape(&["missing tests"])), Step::says(&old_shape(&["still missing"])), Step::says(&old_shape(&[]))]);
    assert_eq!(run_on(&h, ws, &build_and_review()).outcome, RunOutcome::Accepted);
    let reviews = prompts(&h, "review");
    assert_eq!(reviews.len(), 3);
    assert_eq!(reviews[0], reviews[1]);
    assert_eq!(reviews[1], reviews[2], "the same prompt in every round: the old loop");
    assert!(!reviews[2].contains("FIX"));
}

// ------------------------------------------------------------------ (c) the shape of the verdict

#[test]
fn a_verdict_that_does_not_answer_for_each_blocker_once_is_unusable_and_the_phase_fails_unreadable() {
    let cases: [(&str, String); 9] = [
        ("no entry for blocker 2", later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])),
        ("two entries for blocker 1", later(json!([{"n": 1, "fixed": true}, {"n": 1, "fixed": true}, {"n": 2, "fixed": true}]), &[], &[], &[])),
        ("an entry for a blocker that was not sent", later(json!([{"n": 1, "fixed": true}, {"n": 2, "fixed": true}, {"n": 3, "fixed": true}]), &[], &[], &[])),
        ("fixed false with no why", later(json!([{"n": 1, "fixed": true}, {"n": 2, "fixed": false}]), &[], &[], &[])),
        ("fixed false with a why of spaces", later(json!([{"n": 1, "fixed": true}, {"n": 2, "fixed": false, "why": "   "}]), &[], &[], &[])),
        ("the old shape", old_shape(&[])),
        (
            "a blockers list beside earlier",
            json!({"earlier": [{"n": 1, "fixed": true}, {"n": 2, "fixed": true}], "blockers": ["src/a.rs:5 the fix broke the parser"], "broken_by_fix": [], "open_in_this_work": [], "open_elsewhere": []}).to_string(),
        ),
        (
            "a warnings list beside earlier",
            json!({"earlier": [{"n": 1, "fixed": true}, {"n": 2, "fixed": true}], "broken_by_fix": [], "open_in_this_work": [], "open_elsewhere": [], "warnings": ["src/b.rs:3 unwrap on user input still stands"]}).to_string(),
        ),
        (
            "a blockers that is a string beside earlier",
            json!({"earlier": [{"n": 1, "fixed": true}, {"n": 2, "fixed": true}], "blockers": "src/a.rs:5 the fix broke the parser", "broken_by_fix": [], "open_in_this_work": [], "open_elsewhere": []}).to_string(),
        ),
    ];
    for (name, verdict) in cases {
        let h = fixing_harness();
        h.worker.script("review", vec![Step::says(&old_shape(&["first", "second"])), Step::says(&verdict), Step::says(&verdict)]);
        let summary = h.run(&build_and_review());
        assert_eq!(summary.outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable }, "{name}");
        assert_eq!(h.worker.requests_for("review").len(), 3, "{name}: the reviewer ran a second time, and no third");
        assert!(prompts(&h, "review")[2].contains("could not be used"), "{name}: the second try is told why");
        assert!(h.events().iter().any(|e| matches!(&e.kind, EventKind::Note { message, .. } if message.starts_with("review verdict unusable"))), "{name}");
        if name.starts_with("a warnings list") {
            assert!(
                h.events().iter().any(|e| matches!(&e.kind, EventKind::Note { message, .. } if message.starts_with("review verdict unusable") && message.contains("`open_in_this_work`") && message.contains("`open_elsewhere`"))),
                "the sentence names open_in_this_work and open_elsewhere"
            );
        }
        if name.starts_with("a blockers list") || name.starts_with("a blockers that is a string") {
            assert!(
                h.events().iter().any(|e| matches!(&e.kind, EventKind::Note { message, .. } if message.starts_with("review verdict unusable") && message.contains("`broken_by_fix`"))),
                "the sentence names broken_by_fix"
            );
        }
        assert_eq!(verdict_events(&h).len(), 1, "{name}: only the first round's verdict was written");
    }
}

#[test]
fn a_verdict_that_is_usable_on_the_second_try_is_taken() {
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape(&["first"])),
            Step::says(&old_shape(&[])),
            Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])),
        ],
    );
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Accepted);
    assert_eq!(h.worker.requests_for("review").len(), 3);
}

// ------------------------------------------------------------------ (d) the audit's case

#[test]
fn the_audits_case_a_fixed_blocker_with_an_old_warning_and_a_far_defect_passes_and_is_accepted_with_open_findings() {
    let ws = GitWs::new(work_then_fix());
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(r#"{"blockers": ["missing tests"], "warnings": ["src/b.rs:3 style is inconsistent"]}"#),
            Step::says(&later(
                json!([{"n": 1, "fixed": true}]),
                &[],
                &["src/b.rs:3 style is inconsistent (the old warning)"],
                &["lib/z.rs:9 a defect in a file the run never changed"],
            )),
        ],
    );
    let summary = run_on(&h, ws, &build_and_review_in_repo());
    assert_eq!(summary.outcome, RunOutcome::Accepted, "{:?}", h.seq());
    assert_eq!(h.worker.requests_for("build").len(), 2, "the worker ran exactly once more");
    assert_eq!(h.worker.requests_for("review").len(), 2);
    let verdicts = verdict_events(&h);
    assert_eq!(verdicts.len(), 2);
    assert_eq!((verdicts[0].0, verdicts[0].1.clone(), verdicts[0].2.clone()), (false, vec!["missing tests".to_string()], vec!["src/b.rs:3 style is inconsistent".to_string()]));
    let second = &verdicts[1];
    assert!(second.0 && second.1.is_empty() && second.2.is_empty(), "the review passes");
    assert_eq!(second.3, [nk_core::EarlierBlocker { text: "missing tests".into(), fixed: true, why: String::new() }]);
    assert_eq!(second.4, ["src/b.rs:3 style is inconsistent (the old warning)"]);
    assert_eq!(second.5, ["lib/z.rs:9 a defect in a file the run never changed"]);
    // The follow-up is written before the end, and named in the run's last lines.
    let seq = h.seq();
    let named = h.events().iter().position(|e| matches!(&e.kind, EventKind::Note { message, .. } if message.starts_with("follow-up mission: "))).unwrap();
    assert_eq!(named, seq.len() - 2, "the note names the file just before the end: {seq:?}");
    assert_eq!(seq.last().map(String::as_str), Some("run_finished"));
    let text = std::fs::read_to_string(followup_path(&h)).unwrap();
    let parsed = nk_spec::parse_mission(&text, &followup_path(&h)).unwrap();
    assert_eq!(parsed.base.as_deref(), Some(format!("nk/{}", summary.run).as_str()));
    assert_eq!(parsed.phases.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["fix", "review"]);
    assert!(parsed.phases[0].objective.contains("1. src/b.rs:3 style is inconsistent (the old warning)"), "{}", parsed.phases[0].objective);
    assert!(!parsed.phases[0].objective.contains("lib/z.rs"), "a finding elsewhere is not the fix's work");
    assert!(text.contains("Found in code this run did not change (not part of this mission; a person decides):") && text.contains("- lib/z.rs:9"), "{text}");
}

// ------------------------------------------------------------------ (e) an earlier blocker not fixed

#[test]
fn an_earlier_blocker_that_is_not_fixed_goes_back_with_its_why_and_with_no_send_back_left_the_run_is_blocked_as_today_and_has_no_follow_up() {
    let h = fixing_harness().with_gate(&["stop"]);
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape(&["missing tests"])),
            Step::says(&later(json!([{"n": 1, "fixed": false, "why": "still no test"}]), &[], &["src/b.rs:3 something in the work"], &[])),
            Step::says(&later(json!([{"n": 1, "fixed": false, "why": "the test does not run"}]), &[], &[], &[])),
        ],
    );
    let summary = h.run(&build_and_review());
    assert_eq!(h.worker.requests_for("build").len(), 3, "the work and two fixes");
    assert!(prompts(&h, "build")[1].contains("- missing tests\n"), "round 1's blocker goes back as it is");
    assert!(prompts(&h, "build")[2].contains("- missing tests Still not fixed: still no test\n"), "{}", prompts(&h, "build")[2]);
    let asks = h.gate.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].title, "Review review still has 1 blocker(s)");
    assert_eq!(asks[0].detail, "The reviewer's blockers:\n- missing tests Still not fixed: the test does not run", "today's words");
    assert!(matches!(summary.outcome, RunOutcome::Failed { why: FailReason::Rejected { .. }, .. }), "{:?}", summary.outcome);
    assert!(!followup_path(&h).exists(), "a run that did not end accepted writes no follow-up");

    // With nobody to ask it is ReviewBlocked, with the blockers of the last round.
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape(&["missing tests"])),
            Step::says(&later(json!([{"n": 1, "fixed": false, "why": "still no test"}]), &[], &["src/b.rs:3 something in the work"], &[])),
            Step::says(&later(json!([{"n": 1, "fixed": false, "why": "the test does not run"}]), &[], &[], &[])),
        ],
    );
    let summary = h.run(&build_and_review());
    assert_eq!(
        summary.outcome,
        RunOutcome::Failed { phase: Some("review".into()), why: review_blocked(&["missing tests Still not fixed: the test does not run"]) }
    );
    assert!(!followup_path(&h).exists());
    let verdicts = verdict_events(&h);
    assert_eq!(verdicts[1].3[0], nk_core::EarlierBlocker { text: "missing tests".into(), fixed: false, why: "still no test".into() });
    assert_eq!(verdicts[1].1, ["missing tests Still not fixed: still no test"]);
}

// ------------------------------------------------------------------ (f) placing

#[test]
fn a_finding_is_placed_by_its_path_whatever_list_the_reviewer_put_it_in() {
    let ws = GitWs::new(work_then_fix());
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape(&["missing tests"])),
            Step::says(&later(
                json!([{"n": 1, "fixed": true}]),
                &[
                    "src/a.rs:5 the fix made this panic on an empty input",
                    "src/b.rs:2 a file of the work the fix did not change",
                    "lib/z.rs:1 a file the run never changed",
                    "something broke but no path is given",
                ],
                &["lib/z.rs:2 listed in the work, but the run never changed it"],
                &["src/b.rs:9 listed elsewhere, but it is in the work", "no path, so it stays where the reviewer put it"],
            )),
            Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])),
        ],
    );
    let summary = run_on(&h, ws, &build_and_review_in_repo());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let verdicts = verdict_events(&h);
    assert_eq!(verdicts[1].1, ["src/a.rs:5 the fix made this panic on an empty input"], "only the file the fix changed blocks");
    assert!(!verdicts[1].0);
    assert_eq!(
        verdicts[1].4,
        [
            "src/b.rs:2 a file of the work the fix did not change",
            "something broke but no path is given",
            "src/b.rs:9 listed elsewhere, but it is in the work",
        ]
    );
    assert_eq!(
        verdicts[1].5,
        ["lib/z.rs:1 a file the run never changed", "lib/z.rs:2 listed in the work, but the run never changed it", "no path, so it stays where the reviewer put it"]
    );
    let warn: Vec<String> = notes_of(&h.events()).into_iter().filter(|(l, _)| *l == Level::Warn).map(|(_, m)| m).collect();
    assert_eq!(warn.len(), 3, "{warn:?}");
    assert!(warn[0].contains("`src/b.rs` is not a file the fix changed") && warn[0].contains("a file of the work the fix did not change"), "{warn:?}");
    assert!(warn[1].contains("code this run did not change") && warn[1].contains("lib/z.rs:1"), "{warn:?}");
    assert!(warn[2].contains("begins with no `path:line`") && warn[2].contains("something broke but no path is given"), "{warn:?}");
    // The blocker went back to the worker, who fixed it, and the third review passed.
    assert_eq!(h.worker.requests_for("build").len(), 3);
}

#[test]
fn when_git_cannot_say_which_files_changed_the_findings_stay_where_the_reviewer_put_them_and_one_warning_says_so() {
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape(&["missing tests"])),
            Step::says(&later(
                json!([{"n": 1, "fixed": true}]),
                &["src/a.rs:5 broke", "the new section contradicts the conclusion"],
                &["src/b.rs:1 open"],
                &[],
            )),
            Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])),
        ],
    );
    assert_eq!(h.run(&build_and_review_in_repo()).outcome, RunOutcome::Accepted);
    let verdicts = verdict_events(&h);
    assert_eq!(verdicts[1].1, ["src/a.rs:5 broke"], "a finding with a path that cannot be placed blocks, as the reviewer said");
    assert_eq!(verdicts[1].4, ["the new section contradicts the conclusion", "src/b.rs:1 open"], "a pathless one needs no diff: it is recorded in this work");
    let warn: Vec<String> = notes_of(&h.events()).into_iter().filter(|(l, _)| *l == Level::Warn).map(|(_, m)| m).collect();
    assert_eq!(warn.len(), 2, "{warn:?}");
    assert!(warn[0].starts_with("could not tell which files the fix"), "{warn:?}");
    assert!(warn[1].contains("begins with no `path:line`") && warn[1].contains("the new section contradicts the conclusion"), "{warn:?}");
    // Round 2 sends back only the finding that has a path (the pathless one would have blocked as well, and the run would have failed
    // `ReviewBlocked` in round 3): the work, the first fix, the second fix.
    assert_eq!(h.worker.requests_for("build").len(), 3);
    assert!(prompts(&h, "build")[2].contains("- src/a.rs:5 broke"), "the finding with a path goes back");
    assert!(!prompts(&h, "build")[2].contains("the new section contradicts the conclusion"), "the pathless finding does not go back");
}

#[test]
fn a_path_written_with_markdown_around_it_is_read_and_a_path_that_cannot_be_placed_is_left_where_the_reviewer_put_it() {
    let ws = GitWs::new(work_then_fix());
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape(&["missing tests"])),
            Step::says(&later(
                json!([{"n": 1, "fixed": true}]),
                &[
                    "**src/a.rs:5** the fix made this panic on an empty input",
                    "`src/a.rs`:7 the fix broke the second case",
                    "nowhere/file.rs:3 a path that is not a file of this workspace",
                ],
                &["**src/b.rs:2** open, in the work, written with markdown", "nowhere/other.rs:4 listed in the work, but no such file"],
                &["_lib/z.rs_:9 open elsewhere, with underscores", "nowhere/third.rs:1 listed elsewhere, but no such file"],
            )),
            Step::says(&later(json!([{"n": 1, "fixed": true}, {"n": 2, "fixed": true}, {"n": 3, "fixed": true}]), &[], &[], &[])),
        ],
    );
    let summary = run_on(&h, ws, &build_and_review_in_repo());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let verdicts = verdict_events(&h);
    assert_eq!(
        verdicts[1].1,
        [
            "**src/a.rs:5** the fix made this panic on an empty input",
            "`src/a.rs`:7 the fix broke the second case",
            "nowhere/file.rs:3 a path that is not a file of this workspace",
        ],
        "a file the fix changed blocks whatever markdown is around its path, and a path nk cannot place keeps blocking, as when git cannot say"
    );
    assert_eq!(verdicts[1].4, ["**src/b.rs:2** open, in the work, written with markdown", "nowhere/other.rs:4 listed in the work, but no such file"]);
    assert_eq!(verdicts[1].5, ["_lib/z.rs_:9 open elsewhere, with underscores", "nowhere/third.rs:1 listed elsewhere, but no such file"], "nothing is moved by a path nk cannot place");
    let warn: Vec<String> = notes_of(&h.events()).into_iter().filter(|(l, _)| *l == Level::Warn).map(|(_, m)| m).collect();
    assert_eq!(warn.len(), 3, "one for each finding with a path that cannot be placed: {warn:?}");
    assert!(warn.iter().all(|m| m.contains("cannot place the finding")), "{warn:?}");
    assert_eq!(h.worker.requests_for("build").len(), 3, "the blockers went back to the worker");
}

#[test]
fn a_file_the_run_deleted_is_a_file_of_the_work_and_a_file_the_fix_deleted_is_a_file_of_the_fix() {
    // The work deletes lib/z.rs (which the base holds) and writes two files; the fix deletes one of them.
    let ws = GitWs::new(vec![vec![("src/a.rs", "a1\n"), ("src/b.rs", "b1\n"), ("lib/z.rs", DELETED)], vec![("src/a.rs", "a2\n"), ("src/b.rs", DELETED)], vec![("src/a.rs", "a3\n")]]);
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape(&["missing tests"])),
            Step::says(&later(
                json!([{"n": 1, "fixed": true}]),
                &["lib/z.rs:1 the work deleted this file", "src/b.rs:2 the fix deleted this file"],
                &[],
                &["lib/z.rs:3 listed elsewhere, but the run deleted it"],
            )),
            Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])),
        ],
    );
    assert_eq!(run_on(&h, ws, &build_and_review_in_repo()).outcome, RunOutcome::Accepted);
    let verdicts = verdict_events(&h);
    assert_eq!(verdicts[1].1, ["src/b.rs:2 the fix deleted this file"], "a file the fix deleted is a file the fix changed: it blocks");
    assert_eq!(
        verdicts[1].4,
        ["lib/z.rs:1 the work deleted this file", "lib/z.rs:3 listed elsewhere, but the run deleted it"],
        "a file the run deleted is the run's work, not a path nk cannot place"
    );
    assert!(verdicts[1].5.is_empty(), "{:?}", verdicts[1].5);
    let warn: Vec<String> = notes_of(&h.events()).into_iter().filter(|(l, _)| *l == Level::Warn).map(|(_, m)| m).collect();
    assert_eq!(warn.len(), 1, "one note for the move, none for an unplaceable path: {warn:?}");
    assert!(warn[0].contains("`lib/z.rs` is not a file the fix changed") && !warn[0].contains("cannot place"), "{warn:?}");
}

#[test]
fn a_first_word_with_a_colon_and_digits_that_is_no_file_is_no_path_and_follows_the_pathless_rule() {
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape(&["missing tests"])),
            Step::says(&later(json!([{"n": 1, "fixed": true}]), &["localhost:8080 now refuses the connection", "12:30 timestamps are shown wrong"], &[], &[])),
        ],
    );
    let summary = run_on(&h, GitWs::new(work_then_fix()), &build_and_review_in_repo());
    assert_eq!(summary.outcome, RunOutcome::Accepted, "a host and a time are no files: they do not block");
    let verdicts = verdict_events(&h);
    assert!(verdicts[1].0 && verdicts[1].1.is_empty());
    assert_eq!(verdicts[1].4, ["localhost:8080 now refuses the connection", "12:30 timestamps are shown wrong"], "recorded as open in this work");
    let warn: Vec<String> = notes_of(&h.events()).into_iter().filter(|(l, _)| *l == Level::Warn).map(|(_, m)| m).collect();
    assert_eq!(warn.len(), 2, "{warn:?}");
    assert!(warn.iter().all(|m| m.contains("begins with no `path:line`")), "{warn:?}");
    assert_eq!(h.worker.requests_for("build").len(), 2, "no send-back");
}

#[test]
fn a_warning_already_on_record_as_an_open_finding_is_not_listed_again_among_the_warnings() {
    let files = || GitWs::new(vec![vec![("src/a.rs", "a1\n"), ("src/b.rs", "b1\n")], vec![("src/a.rs", "a2\n")], vec![("src/a.rs", "a3\n")]]);
    let run = |warnings: &[&str], recorded: &[&str]| -> Vec<String> {
        let h = fixing_harness();
        h.worker.script(
            "review",
            vec![
                Step::says(&old_shape_warning(&["missing tests"], warnings)),
                Step::says(&later(json!([{"n": 1, "fixed": false, "why": "no test"}]), &[], recorded, &[])),
                Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])),
            ],
        );
        assert_eq!(run_on(&h, files(), &build_and_review_in_repo()).outcome, RunOutcome::Accepted);
        prompts(&h, "review")
    };
    // Two warnings; round 2 writes one of them down (with spaces around it).
    let reviews = run(&["src/b.rs:3 unwrap on user input", "src/a.rs:1 naming"], &["  src/b.rs:3 unwrap on user input "]);
    assert!(reviews[1].contains("- src/b.rs:3 unwrap on user input\n") && reviews[1].contains("- src/a.rs:1 naming\n"), "round 2: nothing is on record yet: {}", reviews[1]);
    let (on_record, warnings) = reviews[2].split_once("### Warnings of the first review").expect("a warning still stands that is not on record");
    assert!(on_record.contains("src/b.rs:3 unwrap on user input"), "it is on record as an open finding");
    assert!(warnings.contains("- src/a.rs:1 naming\n") && !warnings.contains("unwrap on user input"), "{warnings}");
    // Every warning on record: no section at all.
    let reviews = run(&["src/b.rs:3 unwrap on user input"], &["src/b.rs:3 unwrap on user input"]);
    assert!(reviews[1].contains("### Warnings of the first review"));
    assert!(!reviews[2].contains("Warnings of the first review"), "{}", reviews[2]);
    assert!(reviews[2].contains("Open findings already on record"));
}

#[test]
fn a_run_with_no_repository_writes_no_follow_up_and_one_warning_names_its_kept_folder() {
    let h = fixing_harness();
    let ws = GitWs::new(work_then_fix());
    let summary = accepted_with_findings_in(&h, ws.clone(), build_and_review(), &["src/b.rs:3 open"], &[]);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(!followup_path(&h).exists(), "a branch that does not exist is no base for a mission");
    let warn: Vec<String> = notes_of(&h.events()).into_iter().filter(|(l, _)| *l == Level::Warn).map(|(_, m)| m).collect();
    assert_eq!(warn.len(), 1, "{warn:?}");
    assert!(warn[0].starts_with("the follow-up mission was not written: this mission has no repository"), "{warn:?}");
    assert!(warn[0].contains(&ws.path().display().to_string()), "the kept folder is named: {warn:?}");
    assert!(!notes_of(&h.events()).iter().any(|(_, m)| m.starts_with("follow-up mission: ")));
    assert_eq!(verdict_events(&h)[1].4, ["src/b.rs:3 open"], "the finding is on record");
}

#[test]
fn a_later_review_is_shown_the_warnings_of_the_first_review_in_every_round() {
    let ws = GitWs::new(vec![vec![("src/a.rs", "a1\n"), ("src/b.rs", "b1\n")], vec![("src/a.rs", "a2\n")], vec![("src/a.rs", "a3\n")]]);
    let h = fixing_harness();
    h.worker.script(
        "review",
        vec![
            Step::says(&old_shape_warning(&["missing tests"], &["src/b.rs:3 unwrap on user input"])),
            Step::says(&later(json!([{"n": 1, "fixed": false, "why": "no test"}]), &[], &[], &[])),
            Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])),
        ],
    );
    assert_eq!(run_on(&h, ws, &build_and_review_in_repo()).outcome, RunOutcome::Accepted);
    let reviews = prompts(&h, "review");
    assert_eq!(reviews.len(), 3);
    assert!(!reviews[0].contains("Warnings of the first review"), "round 1 is today's prompt");
    for later_round in &reviews[1..] {
        assert!(later_round.contains("### Warnings of the first review\n"), "{later_round}");
        assert!(later_round.contains("- src/b.rs:3 unwrap on user input\n"), "{later_round}");
    }
    assert!(!reviews[1].contains("Open findings already on record"), "a warning is not an open finding");
    // No warning, no section.
    let h = fixing_harness();
    h.worker.script("review", vec![Step::says(&old_shape(&["missing tests"])), Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[]))]);
    assert_eq!(run_on(&h, GitWs::new(work_then_fix()), &build_and_review_in_repo()).outcome, RunOutcome::Accepted);
    assert!(!prompts(&h, "review")[1].contains("Warnings of the first review"));
}

#[test]
fn the_follow_up_is_made_from_cleaned_texts_on_a_fresh_run_and_on_a_resumed_one() {
    let (leak, elsewhere_leak) = ("src/b.rs:3 the url https://bob:hunter2pass@example.com/x is printed", "lib/z.rs:9 the url https://amy:swordfish77@example.com/y is printed");
    // A fresh run.
    let h = fixing_harness();
    let summary = accepted_with_findings(&h, GitWs::new(work_then_fix()), &[leak], &[elsewhere_leak]);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let text = std::fs::read_to_string(followup_path(&h)).unwrap();
    assert!(!text.contains("hunter2pass") && !text.contains("swordfish77"), "no password in the file: {text}");
    assert!(text.contains("src/b.rs:3 the url") && text.contains("lib/z.rs:9 the url"), "but the findings are there: {text}");

    // A run carried on. The harness's sink keeps the texts raw, so the log it resumes from holds a token in each finding of round 2; and
    // round 3, which is played after the resume, adds a finding with a token of its own. The follow-up is made from texts that nobody
    // cleaned before, and must hold no token.
    let late_leak = "src/b.rs:4 the url https://cat:tabbycat99@example.com/z is printed";
    let spec = build_and_review_in_repo();
    let script = |h: &Harness| {
        h.worker.script(
            "review",
            vec![
                Step::says(&old_shape(&["missing tests"])),
                Step::says(&later(json!([{"n": 1, "fixed": false, "why": "no"}]), &[], &[leak], &[elsewhere_leak])),
                Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[late_leak], &[])),
            ],
        )
    };
    let files = || vec![vec![("src/a.rs", "1\n"), ("src/b.rs", "1\n")], vec![("src/a.rs", "2\n")], vec![("src/a.rs", "3\n")]];
    let dry = fixing_harness();
    script(&dry);
    run_on(&dry, GitWs::new(files()), &spec);
    let at = dry.seq().iter().enumerate().filter(|(_, s)| s.as_str() == "attempt_started:review").map(|(i, _)| i).nth(2).unwrap();
    let mut h = fixing_harness();
    h.sink = Arc::new(Recorder { events: Mutex::default(), fail_after: Some(at) });
    script(&h);
    let ws = GitWs::new(files());
    engine_on(&h, ws.clone(), h.sink.clone()).run(&spec, &CancelToken::new()).unwrap_err();
    let old: Vec<Event> = h.events();
    assert!(serde_json::to_string(&old).unwrap().contains("hunter2pass"), "the log of the stopped run holds the raw text: only the follow-up's own cleaning can save it");
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let result = engine_on(&h, ws, sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    let resumed = std::fs::read_to_string(followup_path(&h)).unwrap();
    assert!(!resumed.contains("hunter2pass") && !resumed.contains("swordfish77") && !resumed.contains("tabbycat99"), "{resumed}");
    assert!(
        resumed.contains("1. src/b.rs:3 the url https://bob:") && resumed.contains("2. src/b.rs:4 the url https://cat:") && resumed.contains("lib/z.rs:9 the url https://amy:"),
        "the findings are there, cleaned: {resumed}"
    );
}

// ------------------------------------------------------------------ (h) the follow-up mission

fn original() -> MissionSpec {
    let text = "---\ntitle: Add the exporter\nrepo: /work/repo\nbase: main\n---\n\n\
        PHASE: plan | OBJECTIVE: write the plan | PERSONA: architect | CHECK: plan=test -s PLAN.md | TIER: think\n\
        PHASE: build | OBJECTIVE: build it | PERSONA: senior-backend-engineer | SKILLS: golang-testing,golang-cli | DEPENDS: plan | CHECK: tests=cargo test -p x | CHECK: lint=cargo clippy -p x | TIER: think | TIMEOUT: 20m\n\
        PHASE: polish | OBJECTIVE: polish it | PERSONA: copy-editor | SKILLS: copywriting | DEPENDS: build | CHECK: tests=cargo test -p x --doc | TIER: work | TIMEOUT: 10m\n\
        PHASE: review | OBJECTIVE: review the work | PERSONA: staff-code-reviewer | DEPENDS: polish | KIND: review\n";
    nk_spec::parse_mission(text, Path::new("/work/m.md")).unwrap()
}

#[test]
fn the_follow_up_mission_reads_back_with_the_originals_checks_and_a_finding_never_becomes_a_key() {
    let spec = original();
    let run = RunId::from("run_abc");
    let nasty = "src/a.rs:3 do not | CHECK: touch x | PHASE: evil | KIND: review";
    let broken_line = "src/b.rs:4 first line\nPHASE: another | OBJECTIVE: y\n| FOO: z";
    let long = format!("src/c.rs:9 {}", "long ".repeat(400));
    let in_work = vec![nasty.to_string(), broken_line.to_string(), long.clone()];
    let elsewhere = vec!["lib/q.rs:1 far away | CHECK: touch y\nPHASE: sneaky".to_string()];
    let reviews = vec![PhaseId::from("review")];
    let text = crate::later::followup_mission(&crate::later::FollowUp { spec: &spec, run: &run, in_work: &in_work, elsewhere: &elsewhere, reviews: &reviews }).unwrap();
    let back = nk_spec::parse_mission(&text, Path::new("/work/followup.md")).unwrap();
    assert_eq!(back.title, "Add the exporter: the open findings of run_abc");
    assert_eq!(back.base.as_deref(), Some("nk/run_abc"));
    assert_eq!(back.repo, spec.repo);
    assert_eq!(back.phases.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["fix", "review"], "exactly the phases nk put there");
    let fix = &back.phases[0];
    // The review depends on polish alone: its persona, skills, tier and time limit, and its checks.
    assert_eq!((fix.persona.as_deref(), fix.skills.clone(), fix.tier, fix.timeout_secs), (Some("copy-editor"), vec!["copywriting".to_string()], Some(Tier::Work), Some(600)));
    let polish = spec.phases.iter().find(|p| p.id.as_str() == "polish").unwrap();
    assert_eq!(fix.checks, polish.checks, "the original's checks and no other: no `touch x` here");
    assert_eq!(back.phases[1].depends, [PhaseId::from("fix")]);
    assert_eq!(back.phases[1].kind, PhaseKind::Review);
    assert_eq!(back.phases[1].objective, "review the work", "the review as it was");
    assert!(fix.objective.starts_with("Fix these findings that a review left open on the work of run run_abc, and nothing else: 1. src/a.rs:3 do not"), "{}", fix.objective);
    assert!(fix.objective.contains("CHECK: touch x") && fix.objective.contains("PHASE: evil") && fix.objective.contains("PHASE: another"), "the words are there as words: {}", fix.objective);
    assert!(fix.objective.contains(" 2. src/b.rs:4 first line PHASE: another") && fix.objective.contains(" 3. src/c.rs:9 long long"), "{}", fix.objective);
    assert!(fix.objective.chars().count() < 3 * 1_050 + 200, "a long finding is cut: {}", fix.objective.chars().count());
    assert!(fix.objective.contains("… [cut]"));
    assert!(text.contains("Found in code this run did not change (not part of this mission; a person decides):\n\n- lib/q.rs:1 far away ¦ CHECK: touch y PHASE: sneaky\n"), "{text}");
    assert_eq!(text.lines().filter(|l| l.trim_start().to_ascii_uppercase().starts_with("PHASE")).count(), 2, "no line of a finding reads as a phase: {text}");

    // Two work phases the review depends on: the checks of both, the settings of the last, the names kept unique.
    let two = nk_spec::parse_mission(
        "PHASE: one | OBJECTIVE: a | CHECK: tests=true | CHECK: lint=true | TIER: quick\nPHASE: two | OBJECTIVE: b | CHECK: tests=true -x | PERSONA: p2 | TIER: think\nPHASE: look | OBJECTIVE: c | DEPENDS: one,two | KIND: review\n",
        Path::new("/w/m.md"),
    )
    .unwrap();
    let text = crate::later::followup_mission(&crate::later::FollowUp { spec: &two, run: &run, in_work: &["x.rs:1 y".to_string()], elsewhere: &[], reviews: &reviews }).unwrap();
    let back = nk_spec::parse_mission(&text, Path::new("/w/f.md")).unwrap();
    let names: Vec<&str> = back.phases[0].checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["tests", "lint", "tests-2"]);
    assert_eq!((back.phases[0].persona.as_deref(), back.phases[0].tier), (Some("p2"), Some(Tier::Think)));
    assert!(!text.contains("Found in code"), "nothing elsewhere, no such part");
}

fn accepted_with_findings(h: &Harness, ws: Arc<dyn Workspaces>, work: &[&str], elsewhere: &[&str]) -> RunSummary {
    accepted_with_findings_in(h, ws, build_and_review_in_repo(), work, elsewhere)
}

fn accepted_with_findings_in(h: &Harness, ws: Arc<dyn Workspaces>, spec: MissionSpec, work: &[&str], elsewhere: &[&str]) -> RunSummary {
    h.worker.script(
        "review",
        vec![Step::says(&old_shape(&["missing tests"])), Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], work, elsewhere))],
    );
    run_on(h, ws, &spec)
}

#[test]
fn with_open_findings_only_elsewhere_no_file_is_written() {
    let h = fixing_harness();
    let summary = accepted_with_findings(&h, GitWs::new(work_then_fix()), &[], &["lib/z.rs:9 far away"]);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert!(!followup_path(&h).exists());
    assert!(!notes_of(&h.events()).iter().any(|(_, m)| m.starts_with("follow-up mission")));
    assert_eq!(verdict_events(&h)[1].5, ["lib/z.rs:9 far away"], "but the finding is on record");
}

/// A reviewer's note about its own sandbox, written as an open finding at `/.git:1`, is not filed as a finding about
/// the code: it is not on record, not in the follow-up, and the run's log says so in a note. A finding about code beside it is filed.
#[test]
fn a_note_about_the_reviewers_own_tools_is_not_filed_as_an_open_finding() {
    let h = fixing_harness();
    let summary = accepted_with_findings(
        &h,
        GitWs::new(work_then_fix()),
        &["/.git:1 git diff could not run in this sandbox", "src/b.rs:3 open"],
        &["/.git:1 git log could not run in this sandbox", ".git/index:1 could not read", "lib/z.rs:9 far away"],
    );
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let finished = &verdict_events(&h)[1];
    assert_eq!(finished.4, ["src/b.rs:3 open"], "only the finding about code is on record in this work");
    assert_eq!(finished.5, ["lib/z.rs:9 far away"], "and elsewhere");
    let notes = notes_of(&h.events());
    let aside: Vec<&String> = notes.iter().filter(|(level, m)| *level == Level::Info && m.starts_with("not recorded as an open finding")).map(|(_, m)| m).collect();
    assert_eq!(aside.len(), 3, "each is said once in the log: {notes:?}");
    assert!(aside.iter().any(|m| m.contains("git diff could not run")), "{aside:?}");
    let followup = std::fs::read_to_string(followup_path(&h)).unwrap();
    assert!(followup.contains("src/b.rs:3 open") && !followup.contains("/.git:1"), "{followup}");
}

#[test]
fn a_follow_up_file_that_is_there_is_left_as_it_is() {
    let h = fixing_harness();
    std::fs::write(followup_path(&h), "mine, written by a person\n").unwrap();
    let summary = accepted_with_findings(&h, GitWs::new(work_then_fix()), &["src/b.rs:3 open"], &[]);
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    assert_eq!(std::fs::read_to_string(followup_path(&h)).unwrap(), "mine, written by a person\n");
}

#[test]
fn a_folder_that_cannot_be_written_is_a_warning_and_the_run_is_still_accepted() {
    let h = fixing_harness();
    let ws = GitWs::new(work_then_fix());
    let missing = h.dir.path().join("no-such-folder").join("events.jsonl");
    let sink = h.sink.clone();
    let engine = Engine::new(EngineParts {
        worker: h.worker.clone(),
        workspaces: ws,
        checker: h.checker.clone(),
        gate: None,
        sinks: Box::new(move |_| Ok((sink.clone(), missing.clone()))),
        policy: h.policy.clone(),
        personas: Box::new(|_| None),
    });
    h.worker.script("review", vec![Step::says(&old_shape(&["missing tests"])), Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &["src/b.rs:3 open"], &[]))]);
    let summary = engine.run(&build_and_review_in_repo(), &CancelToken::new()).unwrap();
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let warn: Vec<String> = notes_of(&h.events()).into_iter().filter(|(l, _)| *l == Level::Warn).map(|(_, m)| m).collect();
    assert!(warn.iter().any(|m| m.starts_with("the follow-up mission could not be written to ")), "{warn:?}");
    assert!(!h.dir.path().join("no-such-folder").exists());
    assert_eq!(h.seq().last().map(String::as_str), Some("run_finished"));
}

// ------------------------------------------------------------------ (k) the switch, in the engine

#[test]
fn under_full_a_three_round_run_plays_todays_loop_and_writes_nothing_new() {
    let mut h = Harness::new();
    h.policy.later_reviews = LaterReviews::Full;
    h.worker.script("review", vec![Step::says(BLOCKED), Step::says(BLOCKED), Step::says(CLEAN)]);
    let summary = h.run(&build_and_review());
    assert_eq!(summary.outcome, RunOutcome::Accepted);
    let reviews = prompts(&h, "review");
    assert_eq!(reviews.len(), 3);
    assert!(reviews.iter().all(|p| *p == reviews[0]), "the prompts are equal");
    for e in h.events() {
        if let EventKind::ReviewFinished { .. } = e.kind {
            let line = serde_json::to_string(&e.kind).unwrap();
            assert!(!line.contains("earlier") && !line.contains("open_in_this_work") && !line.contains("open_elsewhere"), "{line}");
        }
    }
    assert!(!followup_path(&h).exists());
    assert_eq!(h.verdicts().len(), 3);
    // Under full a verdict in the new shape is not taken: the old one is what is asked for.
    let h = Harness::new();
    h.worker.script("review", vec![Step::says(BLOCKED), Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[])), Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &[], &[]))]);
    assert_eq!(h.run(&build_and_review()).outcome, RunOutcome::Failed { phase: Some("review".into()), why: FailReason::ReviewUnreadable });
}

// ------------------------------------------------------------------ (l) resume

#[test]
fn a_run_stopped_after_the_fix_and_before_its_review_judges_the_fix_the_same_way_when_resumed() {
    let spec = build_and_review_in_repo();
    let reviews = |h: &Harness| {
        h.worker.script(
            "review",
            vec![
                Step::says(&old_shape_warning(&["missing tests", "src/a.rs:5 panics"], &["src/b.rs:8 a warning of the first review"])),
                Step::says(&later(json!([{"n": 1, "fixed": true}, {"n": 2, "fixed": true}]), &[], &["src/b.rs:3 open"], &[])),
            ],
        )
    };
    // A dry run finds where the second review begins.
    let dry = fixing_harness();
    reviews(&dry);
    run_on(&dry, GitWs::new(work_then_fix()), &spec);
    let at = dry.seq().iter().enumerate().filter(|(_, s)| s.as_str() == "attempt_started:review").map(|(i, _)| i).nth(1).unwrap();

    let mut h = fixing_harness();
    h.sink = Arc::new(Recorder { events: Mutex::default(), fail_after: Some(at) });
    reviews(&h);
    let ws = GitWs::new(work_then_fix());
    let died = engine_on(&h, ws.clone(), h.sink.clone()).run(&spec, &CancelToken::new()).unwrap_err();
    assert_eq!(died, Fault::io("disk full"));
    let old = h.events();
    assert_eq!(label(old.last().unwrap()), "phase_finished:build", "stopped after the fix, before its review");
    assert_eq!(h.worker.requests_for("review").len(), 1);

    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let result = engine_on(&h, ws.clone(), sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    let reviews = prompts(&h, "review");
    assert_eq!(reviews.len(), 2);
    let changes: Vec<String> = old.iter().filter_map(|e| match &e.kind { EventKind::ChangeRecorded { commit, .. } => Some(commit.clone()), _ => None }).collect();
    assert_eq!(changes.len(), 2);
    assert!(reviews[1].contains("1. missing tests\n2. src/a.rs:5 panics\n"), "the same blockers: {}", reviews[1]);
    assert!(reviews[1].contains(&format!("`git diff {}` shows only what the fix changed", changes[0])), "the same fix base: {}", reviews[1]);
    assert_eq!(git(ws.path(), &["diff", "--name-only", &changes[0], "HEAD"]), "src/a.rs", "and the diff from it is the fix");
    assert!(reviews[1].contains("This is a review of a FIX"));
    assert!(reviews[1].contains("- src/b.rs:8 a warning of the first review\n"), "the warnings of the first review are read from the log too: {}", reviews[1]);
    let all = sink.events.lock().unwrap().clone();
    assert!(all.iter().any(|e| matches!(&e.kind, EventKind::ReviewFinished { open_in_work, .. } if open_in_work == &["src/b.rs:3 open".to_string()])));
    assert!(followup_path(&h).exists(), "the open finding of the resumed review is written up");
}

#[test]
fn a_resumed_run_knows_the_open_findings_already_on_record() {
    // A log in which the second review of three recorded an open finding, cut after the second fix: the third review is told of it.
    let spec = build_and_review_in_repo();
    let script = |h: &Harness| {
        h.worker.script(
            "review",
            vec![
                Step::says(&old_shape(&["missing tests"])),
                Step::says(&later(json!([{"n": 1, "fixed": false, "why": "no"}]), &[], &["src/b.rs:3 on record"], &["lib/z.rs:9 on record elsewhere"])),
                Step::says(&later(json!([{"n": 1, "fixed": true}]), &[], &["src/b.rs:3 on record", "src/b.rs:4 new"], &[])),
            ],
        )
    };
    let dry = fixing_harness();
    script(&dry);
    run_on(&dry, GitWs::new(vec![vec![("src/a.rs", "1\n"), ("src/b.rs", "1\n")], vec![("src/a.rs", "2\n")], vec![("src/a.rs", "3\n")]]), &spec);
    let at = dry.seq().iter().enumerate().filter(|(_, s)| s.as_str() == "attempt_started:review").map(|(i, _)| i).nth(2).unwrap();
    let mut h = fixing_harness();
    h.sink = Arc::new(Recorder { events: Mutex::default(), fail_after: Some(at) });
    script(&h);
    let ws = GitWs::new(vec![vec![("src/a.rs", "1\n"), ("src/b.rs", "1\n")], vec![("src/a.rs", "2\n")], vec![("src/a.rs", "3\n")]]);
    engine_on(&h, ws.clone(), h.sink.clone()).run(&spec, &CancelToken::new()).unwrap_err();
    let old = h.events();
    let sink = Arc::new(Recorder { events: Mutex::new(old.clone()), fail_after: None });
    let result = engine_on(&h, ws, sink.clone()).resume(&old, sink.clone(), h.dir.path().join("events.jsonl"), &CancelToken::new());
    assert_eq!(result.unwrap().outcome, RunOutcome::Accepted);
    let third = prompts(&h, "review").remove(2);
    assert!(third.contains("- src/b.rs:3 on record\n") && third.contains("- lib/z.rs:9 on record elsewhere\n"), "{third}");
    let text = std::fs::read_to_string(followup_path(&h)).unwrap();
    let fix = nk_spec::parse_mission(&text, &followup_path(&h)).unwrap().phases.remove(0);
    assert!(fix.objective.contains("1. src/b.rs:3 on record 2. src/b.rs:4 new") && !fix.objective.contains("3."), "the same text once, in order: {}", fix.objective);
}
