//! Pull request deliveries, against a local bare remote and a fake `gh`.

use super::*;
use nk_core::FaultKind;

#[test]
fn pull_request_pushes_the_branch_under_a_readable_name_and_opens_it_with_gh() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    let events = fx.accepted();
    let settings = fx.settings_with_gh();
    let d = plan(&events, fx.pr_mode(), &settings).unwrap();
    let tip = d.branch_tip.clone();
    let remote_main = branch_on_remote(&bare, "main").unwrap();
    let local_branches_before = git(&fx.repo, &["for-each-ref", "refs/heads", "--format=%(refname) %(objectname)"]);
    let file_before = fs::read_to_string(fx.repo.join("a.txt")).unwrap();

    let done = d.apply().unwrap();

    assert_eq!(done.mode, "pull_request");
    assert_eq!(done.pull_request.as_deref(), Some(PR_URL));
    assert_eq!(done.pushed_as, Some(pr_name()));
    assert_eq!(done.remote.as_deref(), Some("origin"));
    assert_eq!(done.target.as_deref(), Some("main"));
    assert_eq!(branch_on_remote(&bare, &pr_name()), Some(tip), "the run's branch is on the remote");
    assert_eq!(branch_on_remote(&bare, "main"), Some(remote_main), "the base branch on the remote is not touched");
    assert_eq!(branch_on_remote(&bare, &fx.branch()), None, "only the readable name was pushed");
    assert_eq!(git(&fx.repo, &["for-each-ref", "refs/heads", "--format=%(refname) %(objectname)"]), local_branches_before);
    assert_eq!(fs::read_to_string(fx.repo.join("a.txt")).unwrap(), file_before);

    let calls = fx.gh_calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0], "--version");
    assert_eq!(calls[1], format!("pr create --base=main --head={} --title=Add greeting --body-file -", pr_name()));
    let body = fs::read_to_string(fx.root.join("gh-body.txt")).unwrap();
    assert_eq!(body, d.message.body, "the body comes from the log");
    assert_eq!(delivery_json(events.parent().unwrap()), done);
}

#[test]
fn pull_request_dry_run_lists_the_commands_and_pushes_and_opens_nothing() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    let d = plan(&fx.accepted(), fx.pr_mode(), &fx.settings_with_gh()).unwrap();
    let text = d.dry_run().render();
    assert!(text.contains("$ gh --version"), "{text}");
    assert!(text.contains(&format!("git push origin refs/heads/{}:refs/heads/{}", fx.branch(), pr_name())), "{text}");
    assert!(text.contains(&format!("gh pr create --base=main --head={} '--title=Add greeting' --body-file -", pr_name())), "{text}");
    assert!(!text.contains("--force"), "{text}");
    assert_eq!(branch_on_remote(&bare, &pr_name()), None);
    assert!(fx.gh_calls().is_empty());
    assert!(!d.run_dir.join(DELIVERY_FILE).exists());
}

#[test]
fn pull_request_is_refused_when_the_remote_rejects_the_push_and_gh_never_opens_anything() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    script(&bare.join("hooks/pre-receive"), "#!/bin/sh\necho 'no pushes today' >&2\nexit 1\n");
    let events = fx.accepted();
    let d = plan(&events, fx.pr_mode(), &fx.settings_with_gh()).unwrap();
    let err = d.apply().unwrap_err();
    assert_eq!(err.kind, FaultKind::Io);
    assert!(err.message.contains("pushing") && err.message.contains("no pushes today"), "{}", err.message);
    assert!(err.message.contains("no pull request was opened"), "{}", err.message);
    assert_eq!(branch_on_remote(&bare, &pr_name()), None);
    assert_eq!(fx.gh_calls(), vec!["--version".to_string()]);
    assert!(!events.parent().unwrap().join(DELIVERY_FILE).exists());
}

#[test]
fn pull_request_never_forces_over_a_branch_of_the_same_name_with_other_history() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    // Someone already pushed different work to the very name we would use.
    git(&fx.repo, &["checkout", "-q", "-b", "decoy", "main"]);
    commit(&fx.repo, &[("decoy.txt", "theirs\n")], "decoy");
    let decoy_tip = git(&fx.repo, &["rev-parse", "HEAD"]);
    git(&fx.repo, &["push", "-q", "origin", &format!("decoy:refs/heads/{}", pr_name())]);
    git(&fx.repo, &["checkout", "-q", "main"]);
    let events = fx.accepted();
    let d = plan(&events, fx.pr_mode(), &fx.settings_with_gh()).unwrap();
    let err = d.apply().unwrap_err();
    assert!(err.message.contains("pushing"), "{}", err.message);
    assert_eq!(branch_on_remote(&bare, &pr_name()), Some(decoy_tip), "their branch is untouched");
    assert_eq!(fx.gh_calls(), vec!["--version".to_string()]);
    assert!(!events.parent().unwrap().join(DELIVERY_FILE).exists());
}

#[test]
fn pull_request_checks_gh_before_pushing_anything() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    let mut settings = fx.settings();
    settings.gh = fx.root.join("no-such-gh");
    let events = fx.accepted();
    let d = plan(&events, fx.pr_mode(), &settings).unwrap();
    let err = d.apply().unwrap_err();
    assert!(err.message.contains("nothing was pushed"), "{}", err.message);
    assert_eq!(branch_on_remote(&bare, &pr_name()), None, "nothing reached the remote");
    assert!(!events.parent().unwrap().join(DELIVERY_FILE).exists());
}

#[test]
fn pull_request_that_gh_cannot_open_says_the_branch_was_pushed_and_records_nothing() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    let mut settings = fx.settings_with_gh();
    settings.env.push(("GH_FAIL_PR".into(), "1".into()));
    let events = fx.accepted();
    let d = plan(&events, fx.pr_mode(), &settings).unwrap();
    let err = d.apply().unwrap_err();
    assert!(err.message.contains(&format!("pushed to origin as {}", pr_name())), "{}", err.message);
    assert!(err.message.contains("GraphQL: no"), "{}", err.message);
    assert!(branch_on_remote(&bare, &pr_name()).is_some());
    assert!(!events.parent().unwrap().join(DELIVERY_FILE).exists());
}

#[test]
fn pull_request_needs_a_remote() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    let err = plan(&events, fx.pr_mode(), &fx.settings_with_gh()).unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid);
    assert!(err.message.contains("no remote"), "{}", err.message);
    fx.add_remote();
    let named = Mode::PullRequest { target: None, remote: Some("upstream".into()) };
    let err = plan(&events, named, &fx.settings_with_gh()).unwrap_err();
    assert!(err.message.contains("no remote named upstream"), "{}", err.message);
}

#[test]
fn pull_request_against_a_base_that_moved_on_the_remote_warns_about_conflicts_but_goes_ahead() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    commit(&fx.repo, &[("a.txt", "goodbye\n")], "main edits the same line");
    git(&fx.repo, &["push", "-q", "origin", "main"]);
    let d = plan(&fx.accepted(), fx.pr_mode(), &fx.settings_with_gh()).unwrap();
    assert!(d.warnings.iter().any(|w| w.contains("conflicts with refs/remotes/origin/main in a.txt")), "{:?}", d.warnings);
    assert!(d.refusal().is_none());
    d.apply().unwrap();
    assert!(branch_on_remote(&bare, &pr_name()).is_some());
}

#[test]
fn pull_request_is_refused_when_the_base_already_has_the_work() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    git(&fx.repo, &["merge", "-q", "--ff-only", &fx.branch()]);
    git(&fx.repo, &["push", "-q", "origin", "main"]);
    let d = plan(&fx.accepted(), fx.pr_mode(), &fx.settings_with_gh()).unwrap();
    assert!(d.refusal().unwrap().contains("would be empty"));
    assert!(d.apply().unwrap_err().message.contains("would be empty"));
    assert_eq!(branch_on_remote(&bare, &pr_name()), None);
}

// ------------------------------------------- round 5, item 5: a place with no target

#[test]
fn a_pull_request_of_a_run_whose_place_names_no_target_cannot_tell_either_once_into_names_the_branch() {
    let fx = Fx::with_run();
    fx.add_remote();
    // The run wrote a place down but no target (it started on a detached HEAD, or the place was
    // recovered after a restart): `--into` names the branch, and nothing was written down for it.
    let path = fx.log("no-target", None);
    let log = {
        let mut opened = None;
        for _ in 0..80 {
            if let Ok(log) = RunLog::open(&path) {
                opened = Some(log);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        opened.unwrap()
    };
    log.emit(None, None, EventKind::PlaceRecorded { repository: None, machine: None, base_ref: Some("main".into()), target: None, target_commit: None }).unwrap();
    log.emit(None, None, EventKind::RunFinished { outcome: nk_core::RunOutcome::Accepted }).unwrap();
    let d = plan(&path, fx.pr_mode(), &fx.settings_with_gh()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().moved, Moved::CannotTell, "not yes or no: the run never wrote the remote's commit down");
    let lines: Vec<&String> = d.warnings.iter().filter(|w| w.contains("cannot be told")).collect();
    assert_eq!(lines.len(), 1, "{:?}", d.warnings);
    assert!(!d.warnings.iter().any(|w| w.contains("has moved since the run started")), "{:?}", d.warnings);
}
