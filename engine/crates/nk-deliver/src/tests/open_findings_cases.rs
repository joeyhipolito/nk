//! The plan of an accepted run with open findings says the count and names the follow-up file, and goes ahead as for
//! any accepted run. With no open finding the plan is what it was.

use super::*;

fn finding(text: &str) -> String {
    text.to_string()
}

/// The accepted run of a fixture whose last review left `in_work` and `elsewhere`, planned as a squash merge into `main`.
fn planned(fx: &Fx) -> Delivery {
    plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap()
}

#[test]
fn a_plan_with_open_findings_says_the_count_and_names_the_follow_up_file() {
    let mut fx = Fx::with_run();
    fx.open = (vec![finding("a.txt:1 the greeting is not tested"), finding("b.txt:2 no error path")], vec![finding("lib/z.rs:9 far away")]);
    let log = fx.accepted();
    let file = log.parent().unwrap().join("followup.md");
    fs::write(&file, "# follow-up\n").unwrap();
    let d = plan(&log, fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    let open = d.open_findings.clone().unwrap();
    assert_eq!((open.in_work, open.elsewhere, open.follow_up.clone()), (2, 1, Some(file.clone())));
    assert_eq!(
        d.warnings,
        vec![
            "the run was accepted with 3 open findings (2 in this run's work, 1 in code it did not change); delivering it goes ahead as for any accepted run"
                .to_string(),
            format!("follow-up mission: {} (read it, then nk check and nk run)", file.display()),
        ]
    );
    // It goes ahead as for any accepted run: the steps are those of a run with no open finding.
    let plain = planned(&Fx::with_run());
    assert_eq!(d.dry_run().render().lines().count(), plain.dry_run().render().lines().count());
    assert!(d.refusal().is_none());
}

#[test]
fn one_open_finding_is_singular_and_only_in_code_the_run_did_not_change_says_there_is_no_follow_up_file() {
    let mut fx = Fx::with_run();
    fx.open = (Vec::new(), vec![finding("lib/z.rs:9 far away")]);
    let d = planned(&fx);
    assert_eq!(
        d.warnings,
        vec![
            "the run was accepted with 1 open finding (1 in code it did not change); delivering it goes ahead as for any accepted run".to_string(),
            "there is no follow-up mission: the open findings are all in code the run did not change, which is not part of one".to_string(),
        ]
    );
    assert_eq!(d.open_findings.unwrap().follow_up, None);
}

#[test]
fn open_findings_in_the_work_with_no_file_say_so_plainly() {
    let mut fx = Fx::with_run();
    fx.open = (vec![finding("a.txt:1 x")], Vec::new());
    let d = planned(&fx);
    assert_eq!(d.warnings[0], "the run was accepted with 1 open finding (1 in this run's work); delivering it goes ahead as for any accepted run");
    assert_eq!(d.warnings[1], "there are open findings in the run's work but no follow-up mission (followup.md) in the run's folder");
}

#[test]
fn a_plan_with_no_open_finding_is_what_it_was() {
    let fx = Fx::with_run();
    let log = fx.accepted();
    // A follow-up file the run does not need (it has no open finding) is not mentioned either.
    fs::write(log.parent().unwrap().join("followup.md"), "# stray\n").unwrap();
    let d = plan(&log, fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert!(d.warnings.is_empty(), "{:?}", d.warnings);
    assert!(d.open_findings.is_none());
    let json = serde_json::to_string(&d).unwrap();
    assert!(!json.contains("open_findings"), "the plan of a run with none has no new key: {json}");
    let steps = d.dry_run().render();
    assert!(!steps.contains("open finding") && !steps.contains("follow-up"), "{steps}");
}

#[test]
fn the_message_says_the_warnings_of_every_verdict_and_the_open_findings_not_only_the_last_review() {
    let mut fx = Fx::with_run();
    fx.first_warnings = vec!["src/b.rs:3 unwrap on user input".to_string(), "src/b.rs:9 a name".to_string()];
    fx.open = (vec![finding("a.txt:1 the greeting is not tested")], vec![finding("lib/z.rs:9 far away")]);
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    let body = &d.message.body;
    assert!(body.contains("Review warnings:\n- review: src/b.rs:3 unwrap on user input\n- review: src/b.rs:9 a name"), "the first review's warnings are said: {body}");
    assert!(
        body.contains("Open findings a review left (they block nothing):\n- a.txt:1 the greeting is not tested (in this run's work)\n- lib/z.rs:9 far away (in code this run did not change)"),
        "{body}"
    );
    // A run with neither says neither section, as it always did.
    let other = Fx::with_run();
    let plain = plan(&other.accepted(), other.patch_mode("x.patch"), &other.settings()).unwrap();
    assert!(!plain.message.body.contains("Open findings"), "{}", plain.message.body);
}

#[test]
fn under_full_the_message_says_the_warnings_of_the_last_whole_work_review_only() {
    // Round 1 warned and blocked; the worker fixed both; round 2 judged the whole work again and warned of nothing (`--later-reviews
    // full`, or a log from before reviews of a fix existed): the old warning is not stood as standing, and no open finding is invented.
    let mut fx = Fx::with_run();
    fx.first_warnings = vec!["src/b.rs:3 unwrap on user input".to_string()];
    fx.whole_work_again = true;
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert!(!d.message.body.contains("Review warnings:") && !d.message.body.contains("unwrap on user input"), "{}", d.message.body);
    assert!(!d.message.body.contains("Open findings"), "{}", d.message.body);
    // When the last whole-work verdict does warn, those are said, and once.
    let mut fx = Fx::with_run();
    fx.first_warnings = vec!["src/b.rs:3 unwrap on user input".to_string()];
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert!(d.message.body.contains("Review warnings:\n- review: src/b.rs:3 unwrap on user input"), "a review of a fix has none of its own, so the first review's are said: {}", d.message.body);
}

/// A token a reviewer quoted (the log of an older nk holds it raw) does not reach the commit message or the pull request body.
#[test]
fn a_token_a_review_quoted_never_reaches_the_commit_message_or_the_pull_request_body() {
    use nk_core::{Event, MissionSpec, PhaseKind, PhaseSpec};
    let token = format!("ghp_{}", "aB3dE6gH9jK2mN5pQ8sT1vW4yZ7xC0fR".repeat(2));
    let run = RunId::new(1_700_000_000_000, 7);
    let phase = nk_core::PhaseId::from("review");
    let spec = MissionSpec {
        title: format!("title {token}"),
        repo: None,
        base: None,
        allow_unchecked: true,
        phases: vec![PhaseSpec {
            id: phase.clone(),
            kind: PhaseKind::Review,
            objective: format!("look at {token}"),
            persona: None,
            skills: Vec::new(),
            depends: Vec::new(),
            runtime: None,
            tier: None,
            checks: Vec::new(),
            max_attempts: None,
            timeout_secs: None,
        }],
    };
    // The events as an older nk wrote them: raw, not through a cleaner (a log of today is cleaned at its door).
    let at = |seq: u64, phase: Option<&nk_core::PhaseId>, attempt: Option<u32>, kind: EventKind| Event {
        seq,
        at_ms: 1_700_000_000_000 + seq,
        run: run.clone(),
        phase: phase.cloned(),
        attempt,
        kind,
    };
    let events = vec![
        at(1, None, None, EventKind::RunStarted { title: spec.title.clone(), repo: None, phases: vec![phase.clone()], spec: spec.clone(), effort_recorded: false }),
        at(2, Some(&phase), None, EventKind::PhaseStarted { kind: PhaseKind::Review }),
        at(
            3,
            Some(&phase),
            Some(1),
            EventKind::ReviewFinished {
                passed: true,
                blockers: Vec::new(),
                warnings: vec![format!("config.py:12 hardcodes {token}")],
                earlier: Vec::new(),
                open_in_work: vec![format!("a.txt:1 also {token}")],
                open_elsewhere: vec![format!("lib/z.rs:9 and {token}")],
            },
        ),
    ];
    let state = nk_log::RunState::fold(&events);
    let message = crate::build_message(&spec, &state, &run);
    for text in [message.commit_message(), message.body.clone(), message.subject.clone()] {
        assert!(!text.contains(&token) && !text.contains("ghp_"), "{text}");
    }
    assert!(message.body.contains("config.py:12 hardcodes [redacted]"), "{}", message.body);
    assert!(message.body.contains("a.txt:1 also [redacted] (in this run's work)"), "{}", message.body);
    assert!(message.subject.contains("title [redacted]"), "{}", message.subject);
}
