//! The precedence (history, then Jev, then the plan), the words of each note, reviews, and the
//! hand-over to the engine. Jev is a canned map or a fake `curl`; no network.

use super::*;
use nk_core::Fault;
use nk_route::{PastAttempt, PastPhase};
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

fn phase(id: &str, kind: PhaseKind, tier: Option<Tier>, depends: &[&str]) -> PhaseSpec {
    PhaseSpec {
        id: id.into(),
        kind,
        objective: format!("Make {id} true"),
        persona: Some("senior-backend-engineer".to_string()),
        skills: Vec::new(),
        depends: depends.iter().map(|d| PhaseId::from(*d)).collect(),
        runtime: None,
        tier,
        checks: Vec::new(),
        max_attempts: None,
        timeout_secs: None,
    }
}

fn spec(phases: Vec<PhaseSpec>) -> MissionSpec {
    MissionSpec { title: "t".to_string(), repo: None, base: None, allow_unchecked: true, phases }
}

const DEFAULTS: (Runtime, Tier) = (Runtime::Claude, Tier::Work);

/// `n` past first attempts of work phases on `tier`, `passed` of them passing.
fn past(kind: PhaseKind, tier: Tier, planned: Tier, n: usize, passed: usize) -> Vec<PastPhase> {
    (0..n)
        .map(|i| PastPhase {
            run: format!("run{i}"),
            phase: format!("p{i}"),
            at_ms: i as u64,
            kind,
            runtime: Runtime::Claude,
            repo: None,
            persona: Some("senior-backend-engineer".to_string()),
            planner_tier: planned,
            reviews_tier: None,
            files_named: 0,
            attempts: vec![PastAttempt { tier, model: "m".to_string(), cost_cents: Some(10.0), passed: i < passed }],
        })
        .collect()
}

fn jev_says(tier: Tier, p: f64) -> impl FnOnce(&[&PhaseSpec]) -> HashMap<PhaseId, Score> {
    move |phases| phases.iter().map(|ph| (ph.id.clone(), Ok((tier, p)))).collect()
}

fn never_asked(phases: &[&PhaseSpec]) -> HashMap<PhaseId, Score> {
    panic!("Jev should not have been asked about {:?}", phases.iter().map(|p| p.id.as_str()).collect::<Vec<_>>());
}

fn only(notes: &[(PhaseId, String)], id: &str) -> String {
    notes.iter().find(|(n, _)| n.as_str() == id).map(|(_, text)| text.clone()).unwrap_or_default()
}

// ------------------------------------------------------------------------ precedence

#[test]
fn with_no_history_jev_picks_the_tier_and_the_note_says_so_and_names_the_plans() {
    let (routed, notes) = plan_tiers(&spec(vec![phase("build", PhaseKind::Work, Some(Tier::Think), &[])]), DEFAULTS, &[], jev_says(Tier::Work, 0.91));
    assert_eq!(routed.phases[0].tier, Some(Tier::Work));
    assert_eq!(notes.len(), 1);
    assert_eq!(only(&notes, "build"), "Starting on work: Jev scored this as ordinary implementation (0.91); no history for phases like this yet. The plan said think.");
}

#[test]
fn each_tier_jev_can_pick_has_its_words() {
    for (tier, words) in [(Tier::Quick, "mechanical, checkable work"), (Tier::Work, "ordinary implementation"), (Tier::Think, "design, security or cross-cutting work")] {
        let (_, notes) = plan_tiers(&spec(vec![phase("a", PhaseKind::Work, None, &[])]), DEFAULTS, &[], jev_says(tier, 0.5));
        assert!(only(&notes, "a").contains(&format!("Jev scored this as {words} (0.50)")), "{}", only(&notes, "a"));
    }
}

#[test]
fn a_tier_the_history_proves_beats_jev_and_jev_is_not_even_asked() {
    // 40 of 40 first attempts passed on the work tier; the plan said think.
    let history = past(PhaseKind::Work, Tier::Work, Tier::Think, 40, 40);
    let (routed, notes) = plan_tiers(&spec(vec![phase("build", PhaseKind::Work, Some(Tier::Think), &[])]), DEFAULTS, &history, never_asked);
    assert_eq!(routed.phases[0].tier, Some(Tier::Work));
    let note = only(&notes, "build");
    assert!(note.starts_with("Starting on "), "{note}");
    assert!(note.contains("40 of 40") && note.ends_with("The plan said think."), "{note}");
    assert!(!note.contains("Jev"), "{note}");
}

#[test]
fn a_plan_tier_the_history_proves_bad_goes_one_up_without_jev() {
    // Every first attempt on the plan's own tier (work) failed.
    let history = past(PhaseKind::Work, Tier::Work, Tier::Work, 20, 0);
    let (routed, notes) = plan_tiers(&spec(vec![phase("build", PhaseKind::Work, Some(Tier::Work), &[])]), DEFAULTS, &history, never_asked);
    assert_eq!(routed.phases[0].tier, Some(Tier::Think));
    assert!(only(&notes, "build").ends_with("The plan said work."), "{}", only(&notes, "build"));
}

#[test]
fn a_little_history_that_proves_nothing_leaves_it_to_jev_and_says_so() {
    let history = past(PhaseKind::Work, Tier::Work, Tier::Work, 3, 3);
    let (routed, notes) = plan_tiers(&spec(vec![phase("build", PhaseKind::Work, Some(Tier::Work), &[])]), DEFAULTS, &history, jev_says(Tier::Quick, 0.97));
    assert_eq!(routed.phases[0].tier, Some(Tier::Quick));
    assert_eq!(only(&notes, "build"), "Starting on quick: Jev scored this as mechanical, checkable work (0.97); the history of phases like this does not prove a tier yet. The plan said work.");
}

#[test]
fn when_jev_cannot_answer_the_plans_tier_stands_and_the_reason_is_in_the_note() {
    let failing = |phases: &[&PhaseSpec]| -> HashMap<PhaseId, Score> { phases.iter().map(|p| (p.id.clone(), Err(Fault::io("Jev did not answer within 3.0s")))).collect() };
    let (routed, notes) = plan_tiers(&spec(vec![phase("build", PhaseKind::Work, Some(Tier::Think), &[])]), DEFAULTS, &[], failing);
    assert_eq!(routed.phases[0].tier, Some(Tier::Think));
    assert_eq!(only(&notes, "build"), "Starting on think: the plan's tier; no history for phases like this yet, and Jev could not say (Jev did not answer within 3.0s).");
    // A phase the scorer left out is told apart from one that failed.
    let (_, notes) = plan_tiers(&spec(vec![phase("build", PhaseKind::Work, None, &[])]), DEFAULTS, &[], |_| HashMap::new());
    assert!(only(&notes, "build").contains("Jev was not asked"), "{}", only(&notes, "build"));
}

#[test]
fn low_confidence_is_not_second_guessed() {
    let (routed, notes) = plan_tiers(&spec(vec![phase("a", PhaseKind::Work, Some(Tier::Think), &[])]), DEFAULTS, &[], jev_says(Tier::Work, 0.31));
    assert_eq!(routed.phases[0].tier, Some(Tier::Work), "a weak answer is still Jev's answer");
    assert!(only(&notes, "a").contains("(0.31)"));
}

// ---------------------------------------------------------------------------- reviews

#[test]
fn a_review_is_not_sent_to_jev_and_never_starts_below_the_work_it_reviews() {
    let mission = spec(vec![phase("build", PhaseKind::Work, Some(Tier::Quick), &[]), phase("review", PhaseKind::Review, Some(Tier::Quick), &["build"])]);
    let asked = Mutex::new(Vec::new());
    let (routed, notes) = plan_tiers(&mission, DEFAULTS, &[], |phases| {
        *asked.lock().unwrap() = phases.iter().map(|p| p.id.to_string()).collect::<Vec<_>>();
        phases.iter().map(|p| (p.id.clone(), Ok((Tier::Think, 0.9)))).collect()
    });
    assert_eq!(*asked.lock().unwrap(), ["build"], "only the work phase is scored");
    assert_eq!(routed.phases[0].tier, Some(Tier::Think));
    assert_eq!(routed.phases[1].tier, Some(Tier::Think), "the reviewer is as strong as the writer it reads");
    let note = only(&notes, "review");
    assert!(note.ends_with("The plan said quick."), "{note}");
    assert!(!note.contains("Jev"), "{note}");
}

#[test]
fn a_review_is_never_below_the_work_tier_even_when_the_plan_said_quick() {
    let mission = spec(vec![phase("build", PhaseKind::Work, Some(Tier::Quick), &[]), phase("review", PhaseKind::Review, Some(Tier::Quick), &["build"])]);
    let (routed, _) = plan_tiers(&mission, DEFAULTS, &[], jev_says(Tier::Quick, 0.9));
    assert_eq!(routed.phases[0].tier, Some(Tier::Quick));
    assert_eq!(routed.phases[1].tier, Some(Tier::Work));
}

// ------------------------------------------------------------------------- the spec

#[test]
fn a_tier_is_written_only_when_it_changes_and_everything_else_is_untouched() {
    let mission = spec(vec![phase("same", PhaseKind::Work, None, &[]), phase("kept", PhaseKind::Work, Some(Tier::Work), &[]), phase("moved", PhaseKind::Work, Some(Tier::Think), &[])]);
    let answers = |phases: &[&PhaseSpec]| -> HashMap<PhaseId, Score> {
        phases.iter().map(|p| (p.id.clone(), Ok((if p.id.as_str() == "moved" { Tier::Quick } else { Tier::Work }, 0.8)))).collect()
    };
    let (routed, notes) = plan_tiers(&mission, DEFAULTS, &[], answers);
    assert_eq!(routed.phases[0].tier, None, "no plan tier and the default chosen: left as it was");
    assert_eq!(routed.phases[1].tier, Some(Tier::Work));
    assert_eq!(routed.phases[2].tier, Some(Tier::Quick));
    let strip = |mut m: MissionSpec| {
        for p in &mut m.phases {
            p.tier = None;
        }
        m
    };
    assert_eq!(strip(routed), strip(mission), "only tiers change");
    assert_eq!(notes.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["same", "kept", "moved"], "one note per phase, in order");
}

// ------------------------------------------------------------------ the hand-over

/// A fake curl that records its standard input and answers `work` at 0.91.
fn jev_with_fake_curl(dir: &std::path::Path, answer: &str) -> Jev {
    let key = dir.join("key");
    std::fs::write(&key, "vck_tiers_test_key").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let curl = dir.join("curl");
    std::fs::write(&curl, format!("#!/bin/sh\n/bin/cat > {}\n{answer}\n", dir.join("stdin").display())).unwrap();
    std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
    Jev::from_key_file(&key).unwrap().with_curl(curl).with_timeout(std::time::Duration::from_secs(30))
}

const WORK_091: &str = r#"printf '%s' '{"answers":{"pick":{"choice":"work","probabilities":{"work":0.91,"think":0.05}}}}'"#;

#[test]
fn ask_jev_scores_every_phase_it_is_given_all_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let jev = jev_with_fake_curl(dir.path(), WORK_091);
    let (a, b) = (phase("a", PhaseKind::Work, None, &[]), phase("b", PhaseKind::Work, None, &[]));
    let scored = ask_jev(&jev, &[&a, &b]);
    assert_eq!(scored.len(), 2);
    for id in ["a", "b"] {
        let (tier, p) = scored[&PhaseId::from(id)].clone().unwrap();
        assert_eq!(tier, Tier::Work);
        assert!((p - 0.91).abs() < 1e-9);
    }
}

/// The spec a runner was given, and the notes that were waiting for it on its thread.
type Seen = (MissionSpec, Vec<(PhaseId, String)>);

/// A runner that records the spec it was given and the notes waiting for it on its thread.
struct Recording {
    seen: Mutex<Option<Seen>>,
}

impl MissionRunner for Recording {
    fn run(&self, spec: &MissionSpec, _cancel: &CancelToken) -> Outcome<RunSummary> {
        *self.seen.lock().unwrap() = Some((spec.clone(), take_notes()));
        Ok(RunSummary { run: "r".into(), outcome: nk_core::RunOutcome::Accepted, duration_ms: 1, cost_usd: Some(0.0), attempts: 1, log_path: PathBuf::new() })
    }
}

#[test]
fn the_routed_runner_hands_the_engine_the_chosen_spec_and_leaves_the_notes_for_its_own_thread() {
    let dir = tempfile::tempdir().unwrap();
    let inner = Arc::new(Recording { seen: Mutex::new(None) });
    let runner = RoutedRunner { inner: inner.clone(), jev: Arc::new(jev_with_fake_curl(dir.path(), WORK_091)), runs_dir: dir.path().join("no-runs-yet"), defaults: DEFAULTS };
    let mission = spec(vec![phase("build", PhaseKind::Work, Some(Tier::Think), &[]), phase("review", PhaseKind::Review, None, &["build"])]);
    runner.run(&mission, &CancelToken::new()).unwrap();
    let (given, notes) = inner.seen.lock().unwrap().take().unwrap();
    assert_eq!(given.phases[0].tier, Some(Tier::Work), "Jev's tier reached the engine");
    assert_eq!(given.phases[1].tier, None, "the review lands on the engine's default tier, so nothing is written");
    assert_eq!(notes.len(), 2, "a note per phase was waiting");
    assert!(notes[0].1.starts_with("Starting on work: Jev scored this as ordinary implementation (0.91)"), "{}", notes[0].1);
    assert!(take_notes().is_empty(), "nothing is left behind for the next run");
    assert_eq!(mission.phases[0].tier, Some(Tier::Think), "the caller's own spec is not changed");
}

#[test]
fn a_runs_that_history_folder_cannot_be_read_is_just_no_history() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a-file-not-a-folder");
    std::fs::write(&file, "x").unwrap();
    let inner = Arc::new(Recording { seen: Mutex::new(None) });
    let runner = RoutedRunner { inner: inner.clone(), jev: Arc::new(jev_with_fake_curl(dir.path(), WORK_091)), runs_dir: file, defaults: DEFAULTS };
    runner.run(&spec(vec![phase("build", PhaseKind::Work, None, &[])]), &CancelToken::new()).unwrap();
    let (_, notes) = inner.seen.lock().unwrap().take().unwrap();
    assert!(notes[0].1.contains("no history for phases like this yet"), "{}", notes[0].1);
}

#[test]
fn notes_left_on_one_thread_are_not_seen_on_another() {
    leave_notes(vec![("a".into(), "x".to_string())]);
    let elsewhere = std::thread::spawn(take_notes).join().unwrap();
    assert!(elsewhere.is_empty());
    assert_eq!(take_notes().len(), 1);
    assert!(take_notes().is_empty(), "taking leaves none");
}
