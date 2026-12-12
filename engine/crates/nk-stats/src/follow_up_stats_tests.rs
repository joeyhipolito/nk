//! `nk stats` over made logs says how many runs ended accepted with open findings, how many open findings a run on
//! average, how the follow-up runs ended, and for each first run how many follow-ups it took to reach an accepted run with none open.

use std::path::Path;

use crate::facts::scan;
use crate::render::{render_summary, to_json};
use crate::summary::{Chain, Window, summarise_at};
use crate::testkit::*;

/// Writes a run (`n` makes its id) that starts from the branch of `follows` when given, passes its work and its review, and ends
/// accepted with the given open findings. Returns its id.
fn accepted_run(dir: &Path, n: u32, start_ms: u64, follows: Option<&str>, in_work: &[&str], elsewhere: &[&str]) -> String {
    let mut s = Script::new(n, start_ms);
    if let Some(first) = follows {
        s.based_on(first);
    }
    s.start("fix it", Some("/r/app"), &[("fix", PhaseKind::Work, Some("senior-backend-engineer")), ("review", PhaseKind::Review, None)]);
    s.work_ok("fix", "sonnet", Tier::Work, Some(0.5), 60_000, 1_000, 200);
    s.review_pass_open("review", in_work, elsewhere);
    s.finish(RunOutcome::Accepted);
    s.write(dir);
    s.run_id()
}

/// A run that starts from `follows`'s branch and fails its check.
fn failed_follow_up(dir: &Path, n: u32, start_ms: u64, follows: &str) -> String {
    let mut s = Script::new(n, start_ms);
    s.based_on(follows);
    s.start("fix it", Some("/r/app"), &[("fix", PhaseKind::Work, Some("senior-backend-engineer"))]);
    s.work_failed_check("fix", 1, "sonnet", Tier::Work, Some(0.5), "tests");
    let why = FailReason::CheckFailed { check: "tests".into() };
    s.fail_phase("fix", why.clone());
    s.finish(RunOutcome::Failed { phase: Some("fix".into()), why });
    s.write(dir);
    s.run_id()
}

fn text_of(dir: &Path) -> (crate::summary::Summary, String) {
    let summary = summarise_at(&scan(dir).unwrap(), Window::All, 10_000_000);
    let text = render_summary(&summary);
    (summary, text)
}

#[test]
fn a_first_run_with_two_open_findings_and_a_follow_up_that_ends_with_none_is_a_chain_of_one() {
    let dir = tempfile::tempdir().unwrap();
    let first = accepted_run(dir.path(), 1, 1_000, None, &["a.rs:1 one", "b.rs:2 two"], &[]);
    let second = accepted_run(dir.path(), 2, 2_000_000, Some(&first), &[], &[]);
    let (summary, text) = text_of(dir.path());
    let open = &summary.open;
    assert_eq!((open.accepted_with_open, open.accepted), (1, 2));
    assert_eq!(open.share_of_accepted, Some(0.5));
    assert_eq!(open.mean_open, Some(2.0));
    assert_eq!((open.follow_ups, open.follow_up_accepted_clean, open.follow_up_accepted_with_open, open.follow_up_failed), (1, 1, 0, 0));
    assert_eq!(open.chains, vec![Chain { first: first.clone(), follow_ups: Some(1) }], "the follow-up {second} is not a first run");
    assert!(text.contains("Accepted with open findings: 1 of 2 accepted runs (50.0%)\n"), "{text}");
    assert!(text.contains("  open findings a run on average, over those runs: 2\n"), "{text}");
    assert!(
        text.contains("Follow-up runs: 1 (accepted with none open 1, accepted with open findings 0, failed 0, cancelled 0, running 0)\n"),
        "{text}"
    );
    assert!(text.contains(&format!("  {first}: 1 follow-up\n")), "{text}");
}

#[test]
fn a_follow_up_that_ends_with_one_more_open_finding_and_nothing_after_is_not_yet() {
    let dir = tempfile::tempdir().unwrap();
    let first = accepted_run(dir.path(), 1, 1_000, None, &["a.rs:1 one", "b.rs:2 two"], &[]);
    accepted_run(dir.path(), 2, 2_000_000, Some(&first), &["c.rs:3 three"], &[]);
    let (summary, text) = text_of(dir.path());
    let open = &summary.open;
    assert_eq!((open.accepted_with_open, open.accepted), (2, 2));
    assert_eq!(open.mean_open, Some(1.5), "two findings and one, over the two runs that have any");
    assert_eq!((open.follow_ups, open.follow_up_accepted_clean, open.follow_up_accepted_with_open), (1, 0, 1));
    assert_eq!(open.chains, vec![Chain { first: first.clone(), follow_ups: None }]);
    assert!(text.contains("Accepted with open findings: 2 of 2 accepted runs (100.0%)\n"), "{text}");
    assert!(text.contains("  open findings a run on average, over those runs: 1.5\n"), "{text}");
    assert!(text.contains(&format!("  {first}: not yet\n")), "{text}");
}

#[test]
fn a_chain_of_two_follow_ups_counts_both_and_a_failed_follow_up_is_counted_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let first = accepted_run(dir.path(), 1, 1_000, None, &["a.rs:1 one"], &["z.rs:9 far"]);
    let failed = failed_follow_up(dir.path(), 2, 2_000_000, &first);
    let second = accepted_run(dir.path(), 3, 3_000_000, Some(&first), &["a.rs:1 left"], &[]);
    accepted_run(dir.path(), 4, 4_000_000, Some(&second), &[], &[]);
    let (summary, text) = text_of(dir.path());
    let open = &summary.open;
    assert_eq!(open.accepted_with_open, 2, "{failed} failed, so it is not accepted");
    assert_eq!(open.mean_open, Some(1.5), "two findings (one in the work, one elsewhere) and one, over the two runs that have any");
    assert_eq!((open.follow_ups, open.follow_up_failed, open.follow_up_accepted_with_open, open.follow_up_accepted_clean), (3, 1, 1, 1));
    assert_eq!(open.chains, vec![Chain { first: first.clone(), follow_ups: Some(2) }]);
    assert!(text.contains(&format!("  {first}: 2 follow-ups\n")), "{text}");
}

#[test]
fn a_base_that_names_a_run_whose_log_was_not_read_is_not_a_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    accepted_run(dir.path(), 1, 1_000, None, &["a.rs:1 one"], &[]);
    accepted_run(dir.path(), 2, 2_000_000, Some("run_not_in_this_folder"), &[], &[]);
    let (summary, _) = text_of(dir.path());
    assert_eq!(summary.open.follow_ups, 0);
    assert_eq!(summary.open.chains.len(), 1);
    assert_eq!(summary.open.chains[0].follow_ups, None);
}

#[test]
fn a_window_with_no_accepted_run_that_has_open_findings_prints_what_it_printed_before() {
    let dir = tempfile::tempdir().unwrap();
    quick_run(dir.path(), 1, 1_000, Some("/r/app"), 60_000, Some(1.0), true);
    quick_run(dir.path(), 2, 2_000, Some("/r/app"), 30_000, None, false);
    // A follow-up of the first run that ends clean says nothing by itself: no run of the window ended accepted with open findings.
    let first = accepted_run(dir.path(), 3, 3_000, None, &[], &[]);
    accepted_run(dir.path(), 4, 4_000, Some(&first), &[], &[]);
    let (summary, text) = text_of(dir.path());
    assert!(summary.open.is_empty(), "{:?}", summary.open);
    assert!(!text.contains("open findings") && !text.contains("Follow-up") && !text.contains("not yet"), "{text}");
    let json = to_json(&summary).unwrap();
    assert!(!json.contains("\"open\""), "no new key in the JSON of such a window: {json}");
    let facts = to_json(&scan(dir.path()).unwrap()).unwrap();
    assert!(!facts.contains("open_in_work") && !facts.contains("open_elsewhere"), "no new key in the facts of runs with none open");
    // The lines before the table are the ones there were: runs, outcomes, share, work phases, evidence, reviews.
    let head: Vec<&str> = text.lines().take(8).collect();
    assert!(head[0].starts_with("Runs: 4"), "{head:?}");
    assert!(head[5].starts_with("Reviews: "), "{head:?}");
    assert_eq!(head[6], "", "the blank line before the per-run table follows the reviews line directly: {head:?}");
}

#[test]
fn the_summary_with_open_findings_reads_back_from_its_json() {
    let dir = tempfile::tempdir().unwrap();
    let first = accepted_run(dir.path(), 1, 1_000, None, &["a.rs:1 one"], &[]);
    accepted_run(dir.path(), 2, 2_000_000, Some(&first), &[], &[]);
    let (summary, _) = text_of(dir.path());
    let back: crate::summary::Summary = serde_json::from_str(&to_json(&summary).unwrap()).unwrap();
    assert_eq!(back, summary);
    let facts = scan(dir.path()).unwrap();
    let again: Vec<crate::facts::RunFacts> = serde_json::from_str(&to_json(&facts).unwrap()).unwrap();
    assert_eq!(again, facts);
    assert_eq!(facts[1].base.as_deref(), Some(format!("nk/{first}").as_str()));
}
