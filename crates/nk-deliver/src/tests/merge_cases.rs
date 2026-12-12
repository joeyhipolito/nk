//! Patch and merge deliveries, and delivering twice.

use super::*;
use nk_core::FaultKind;

// ----------------------------------------------------------------------- patch

#[test]
fn patch_dry_run_names_the_command_and_changes_nothing() {
    let fx = Fx::with_run();
    let before = snapshot(&fx.repo);
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    let dry = d.dry_run();
    assert_eq!(dry.refusal, None);
    let text = dry.render();
    assert!(text.contains(&format!("git format-patch --stdout --binary {}..{}", fx.base, d.branch_tip)), "{text}");
    assert!(text.contains(&format!("> {}", fx.root.join("x.patch").display())), "{text}");
    assert!(text.contains("record the delivery in"), "{text}");
    assert!(!fx.root.join("x.patch").exists());
    assert!(!d.run_dir.join(DELIVERY_FILE).exists());
    assert_eq!(snapshot(&fx.repo), before);
}

#[test]
fn patch_apply_writes_a_file_that_git_can_apply_and_touches_nothing_else() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    let before = snapshot(&fx.repo);
    let d = plan(&events, fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    let done = d.apply().unwrap();
    assert_eq!(done.mode, "patch");
    assert_eq!(done.patch, Some(fx.root.join("x.patch")));
    assert_eq!(snapshot(&fx.repo), before, "a patch changes no ref, index or file in the repository");
    // The patch rebuilds the work on a fresh copy of the base.
    let copy = fx.root.join("copy");
    git(&fx.root, &["clone", "-q", fx.repo.to_str().unwrap(), "copy"]);
    git(&copy, &["am", "-q", fx.root.join("x.patch").to_str().unwrap()]);
    assert_eq!(fs::read_to_string(copy.join("a.txt")).unwrap(), "hello\n");
    assert_eq!(fs::read_to_string(copy.join("c.txt")).unwrap(), "new\n");
    assert_eq!(git(&copy, &["rev-list", "--count", &format!("{}..HEAD", fx.base)]), "2");
    // And it is recorded.
    assert_eq!(delivery_json(events.parent().unwrap()), done);
}

#[test]
fn patch_into_a_folder_uses_a_readable_file_name() {
    let fx = Fx::with_run();
    let out = fx.root.join("patches");
    fs::create_dir(&out).unwrap();
    let d = plan(&fx.accepted(), Mode::Patch { out: out.clone() }, &fx.settings()).unwrap();
    let done = d.apply().unwrap();
    assert_eq!(done.patch, Some(out.join(format!("add-greeting-{SHORT}.patch"))));
    assert!(done.patch.unwrap().is_file());
}

#[test]
fn a_patch_whose_file_is_already_there_with_the_same_contents_counts_as_written() {
    // The loop died after writing the file and before saying so: the next try finds it and is done.
    let fx = Fx::with_run();
    let events = fx.accepted();
    let d = plan(&events, fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    let first = d.apply().unwrap();
    let written = fs::read(fx.root.join("x.patch")).unwrap();
    // Cut off before the delivery was recorded: the record is not there.
    fs::remove_file(d.run_dir.join(DELIVERY_FILE)).unwrap();
    let again = plan(&events, fx.patch_mode("x.patch"), &fx.settings()).unwrap().apply().unwrap();
    assert_eq!(again.patch, first.patch, "the same file, counted as written");
    assert_eq!(fs::read(fx.root.join("x.patch")).unwrap(), written, "and not touched");
    // Another file under that name is still never overwritten.
    fs::remove_file(d.run_dir.join(DELIVERY_FILE)).unwrap();
    fs::write(fx.root.join("y.patch"), "mine\n").unwrap();
    assert!(plan(&events, fx.patch_mode("y.patch"), &fx.settings()).unwrap().apply().is_err());
    assert_eq!(fs::read_to_string(fx.root.join("y.patch")).unwrap(), "mine\n");
}

#[test]
fn patch_never_overwrites_a_file_and_needs_its_folder_to_exist() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    fs::write(fx.root.join("taken.patch"), "mine\n").unwrap();
    let d = plan(&events, fx.patch_mode("taken.patch"), &fx.settings()).unwrap();
    assert!(d.dry_run().refusal.unwrap().contains("already exists"));
    assert_eq!(d.apply().unwrap_err().kind, FaultKind::Invalid);
    assert_eq!(fs::read_to_string(fx.root.join("taken.patch")).unwrap(), "mine\n");
    let d = plan(&events, Mode::Patch { out: fx.root.join("no/such/folder/x.patch") }, &fx.settings()).unwrap();
    assert!(d.apply().unwrap_err().message.contains("is not a folder"));
    assert!(!d.run_dir.join(DELIVERY_FILE).exists());
}

// ----------------------------------------------------------------------- merge

#[test]
fn squash_merge_into_a_clean_checked_out_branch_makes_one_commit_and_updates_the_files() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    let d = plan(&events, fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    let run_branch_before = git(&fx.repo, &["rev-parse", &fx.branch()]);
    let done = d.apply().unwrap();
    assert_eq!(done.mode, "squash");
    let commit_id = done.commit.clone().unwrap();
    assert_eq!(git(&fx.repo, &["rev-parse", "main"]), commit_id);
    assert_eq!(git(&fx.repo, &["rev-list", "--parents", "-n1", "main"]), format!("{commit_id} {}", fx.base));
    assert_eq!(git(&fx.repo, &["rev-list", "--count", &format!("{}..main", fx.base)]), "1");
    assert_eq!(fs::read_to_string(fx.repo.join("a.txt")).unwrap(), "hello\n");
    assert_eq!(fs::read_to_string(fx.repo.join("c.txt")).unwrap(), "new\n");
    assert_eq!(git(&fx.repo, &["status", "--porcelain"]), "");
    assert_eq!(git(&fx.repo, &["log", "-1", "--format=%an <%ae>"]), "Test Person <test@example.test>");
    assert_eq!(git(&fx.repo, &["log", "-1", "--format=%B"]), d.message.commit_message().trim_end());
    assert_eq!(git(&fx.repo, &["rev-parse", &fx.branch()]), run_branch_before, "the run's branch stays as it was");
    // The merged tree is exactly the run's tree.
    assert_eq!(git(&fx.repo, &["rev-parse", "main^{tree}"]), git(&fx.repo, &["rev-parse", &format!("{}^{{tree}}", fx.branch())]));
    assert_eq!(delivery_json(events.parent().unwrap()), done);
    assert_eq!(done.target.as_deref(), Some("main"));
}

#[test]
fn merge_commit_style_keeps_the_runs_own_commits_in_history() {
    let fx = Fx::with_run();
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::MergeCommit), &fx.settings()).unwrap();
    let done = d.apply().unwrap();
    assert_eq!(done.mode, "merge_commit");
    let commit_id = done.commit.unwrap();
    assert_eq!(git(&fx.repo, &["rev-list", "--parents", "-n1", "main"]), format!("{commit_id} {} {}", fx.base, d.branch_tip));
    assert_eq!(git(&fx.repo, &["rev-list", "--count", &format!("{}..main", fx.base)]), "3");
}

#[test]
fn merge_onto_a_target_that_moved_keeps_both_sides_work() {
    let fx = Fx::with_run();
    commit(&fx.repo, &[("d.txt", "unrelated\n")], "someone else's work");
    let moved_tip = git(&fx.repo, &["rev-parse", "main"]);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    d.apply().unwrap();
    assert_eq!(git(&fx.repo, &["rev-parse", "main~1"]), moved_tip);
    assert_eq!(fs::read_to_string(fx.repo.join("d.txt")).unwrap(), "unrelated\n");
    assert_eq!(fs::read_to_string(fx.repo.join("a.txt")).unwrap(), "hello\n");
}

#[test]
fn merge_into_a_branch_that_is_not_checked_out_uses_no_worktree_and_leaves_files_alone() {
    let fx = Fx::with_run();
    git(&fx.repo, &["checkout", "-q", "-b", "side"]);
    commit(&fx.repo, &[("b.txt", "base\nlocal edit in an unrelated branch\n")], "side work");
    write_files(&fx.repo, &[("scratch.txt", "untracked\n")]);
    let events = fx.accepted();
    let files_before = files_of(&fx.repo);
    let side_before = git(&fx.repo, &["rev-parse", "side"]);
    let d = plan(&events, fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().checkout, Checkout::NotCheckedOut);
    let dry = d.dry_run().render();
    assert!(dry.contains("update-ref") && dry.contains("not checked out anywhere"), "{dry}");
    let done = d.apply().unwrap();
    assert_eq!(git(&fx.repo, &["rev-parse", "main"]), done.commit.unwrap());
    assert_eq!(git(&fx.repo, &["rev-list", "--count", &format!("{}..main", fx.base)]), "1");
    assert_eq!(files_of(&fx.repo), files_before, "no file in the working folder changed");
    assert_eq!(git(&fx.repo, &["rev-parse", "side"]), side_before);
    assert_eq!(git(&fx.repo, &["symbolic-ref", "HEAD"]), "refs/heads/side");
    assert_eq!(git(&fx.repo, &["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1, "no temporary worktree is left");
    assert!(!fx.repo.join(".git/worktrees").exists());
}

#[test]
fn merge_into_a_branch_checked_out_in_another_worktree_updates_that_folder() {
    let fx = Fx::with_run();
    git(&fx.repo, &["checkout", "-q", "-b", "side"]);
    let other = fx.root.join("other-checkout");
    git(&fx.repo, &["worktree", "add", "-q", other.to_str().unwrap(), "main"]);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert_eq!(d.target.as_ref().unwrap().checkout, Checkout::Clean { path: other.clone() });
    d.apply().unwrap();
    assert_eq!(fs::read_to_string(other.join("a.txt")).unwrap(), "hello\n");
    assert_eq!(git(&other, &["status", "--porcelain"]), "");
}

#[test]
fn merge_into_a_checked_out_branch_with_uncommitted_changes_is_refused_and_nothing_moves() {
    let fx = Fx::with_run();
    write_files(&fx.repo, &[("b.txt", "base\nmy unsaved thoughts\n")]);
    let events = fx.accepted();
    let before = snapshot(&fx.repo);
    let d = plan(&events, fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    let dry = d.dry_run();
    assert!(dry.refusal.as_ref().unwrap().contains("uncommitted changes"), "{dry:?}");
    assert!(dry.steps.is_empty());
    let err = d.apply().unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid);
    assert!(err.message.contains("uncommitted changes"), "{}", err.message);
    assert_eq!(snapshot(&fx.repo), before);
    assert!(!events.parent().unwrap().join(DELIVERY_FILE).exists());
}

#[test]
fn a_staged_change_in_the_target_folder_also_counts_as_uncommitted() {
    let fx = Fx::with_run();
    write_files(&fx.repo, &[("b.txt", "base\nstaged\n")]);
    git(&fx.repo, &["add", "b.txt"]);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert!(d.refusal().unwrap().contains("uncommitted changes"));
}

#[test]
fn an_unrelated_untracked_file_does_not_block_a_merge_and_survives_it() {
    let fx = Fx::with_run();
    write_files(&fx.repo, &[("notes.txt", "my notes\n"), ("target/build.o", "ignored build output\n")]);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    d.apply().unwrap();
    assert_eq!(fs::read_to_string(fx.repo.join("notes.txt")).unwrap(), "my notes\n");
    assert_eq!(fs::read_to_string(fx.repo.join("target/build.o")).unwrap(), "ignored build output\n");
    assert_eq!(fs::read_to_string(fx.repo.join("a.txt")).unwrap(), "hello\n");
}

#[test]
fn an_untracked_file_in_the_way_of_the_merge_is_kept_and_the_merge_fails_cleanly() {
    let fx = Fx::with_run();
    write_files(&fx.repo, &[("c.txt", "precious, not yet committed\n")]);
    let events = fx.accepted();
    let before = snapshot(&fx.repo);
    let d = plan(&events, fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    let err = d.apply().unwrap_err();
    assert!(err.message.contains("c.txt") || err.message.contains("overwritten"), "{}", err.message);
    assert_eq!(snapshot(&fx.repo), before);
    assert!(!events.parent().unwrap().join(DELIVERY_FILE).exists());
}

#[test]
fn a_conflict_stops_the_delivery_and_leaves_every_ref_index_and_file_as_it_was() {
    let fx = Fx::with_run();
    commit(&fx.repo, &[("a.txt", "goodbye\n")], "main edits the same line");
    let events = fx.accepted();
    for style in [MergeStyle::Squash, MergeStyle::MergeCommit] {
        let before = snapshot(&fx.repo);
        let d = plan(&events, fx.merge_mode(style), &fx.settings()).unwrap();
        let err = d.apply().unwrap_err();
        assert_eq!(err.kind, FaultKind::Invalid);
        assert!(err.message.contains("would conflict in: a.txt"), "{}", err.message);
        assert_eq!(snapshot(&fx.repo), before);
        assert!(!events.parent().unwrap().join(DELIVERY_FILE).exists());
    }
}

#[test]
fn a_conflict_is_just_as_untouched_when_the_target_is_not_checked_out() {
    let fx = Fx::with_run();
    commit(&fx.repo, &[("a.txt", "goodbye\n")], "main edits the same line");
    git(&fx.repo, &["checkout", "-q", "-b", "side"]);
    let before = snapshot(&fx.repo);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert!(d.apply().is_err());
    assert_eq!(snapshot(&fx.repo), before);
}

#[test]
fn merge_is_refused_when_the_target_already_has_the_work() {
    let fx = Fx::with_run();
    git(&fx.repo, &["merge", "-q", "--ff-only", &fx.branch()]);
    let before = snapshot(&fx.repo);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert!(d.apply().unwrap_err().message.contains("already has this work"));
    assert_eq!(snapshot(&fx.repo), before);
}

#[test]
fn merge_looks_again_at_apply_time_and_refuses_what_became_dirty_since_the_plan() {
    let fx = Fx::with_run();
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    assert!(d.refusal().is_none());
    write_files(&fx.repo, &[("a.txt", "edited after the plan\n")]);
    let err = d.apply().unwrap_err();
    assert!(err.message.contains("uncommitted changes"), "{}", err.message);
    assert_eq!(fs::read_to_string(fx.repo.join("a.txt")).unwrap(), "edited after the plan\n");
}

#[test]
fn merge_uses_a_fallback_author_only_when_git_has_no_identity() {
    let fx = Fx::with_run();
    git(&fx.repo, &["config", "--unset", "user.name"]);
    git(&fx.repo, &["config", "--unset", "user.email"]);
    let mut settings = fx.settings();
    settings.env.extend([
        ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
        ("GIT_CONFIG_KEY_0".to_string(), "user.useConfigOnly".to_string()),
        ("GIT_CONFIG_VALUE_0".to_string(), "true".to_string()),
    ]);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &settings).unwrap();
    d.apply().unwrap();
    assert_eq!(
        git(&fx.repo, &["log", "-1", "--format=%an <%ae> / %cn <%ce>"]),
        "Nanika Engine <engine@nanika.local> / Nanika Engine <engine@nanika.local>"
    );
}

#[test]
fn merge_dry_run_lists_each_command_and_changes_nothing() {
    let fx = Fx::with_run();
    let before = snapshot(&fx.repo);
    let d = plan(&fx.accepted(), fx.merge_mode(MergeStyle::Squash), &fx.settings()).unwrap();
    let text = d.dry_run().render();
    let target = d.target.as_ref().unwrap();
    let MergeCheck::Clean { tree } = &target.merge else { panic!("{:?}", target.merge) };
    assert!(text.contains("git merge-tree --write-tree --name-only --no-messages refs/heads/main"), "{text}");
    assert!(text.contains(&format!("git commit-tree {tree} -p {} -F -", target.tip)), "{text}");
    assert!(text.contains("git merge --ff-only '<new commit>'"), "{text}");
    assert_eq!(snapshot(&fx.repo), before);
    assert!(!d.run_dir.join(DELIVERY_FILE).exists());
}

// ------------------------------------------------------------- second delivery

#[test]
fn a_run_that_was_delivered_is_refused_a_second_time() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    plan(&events, fx.patch_mode("first.patch"), &fx.settings()).unwrap().apply().unwrap();
    let err = plan(&events, fx.patch_mode("second.patch"), &fx.settings()).unwrap_err();
    assert_eq!(err.kind, FaultKind::Invalid);
    assert!(err.message.contains("already delivered"), "{}", err.message);
}

#[test]
fn a_plan_made_before_another_delivery_is_refused_when_applied() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    let early = plan(&events, fx.patch_mode("one.patch"), &fx.settings()).unwrap();
    let late = plan(&events, fx.patch_mode("two.patch"), &fx.settings()).unwrap();
    early.apply().unwrap();
    assert!(late.apply().unwrap_err().message.contains("already delivered"));
    assert!(!fx.root.join("two.patch").exists());
}

#[test]
fn delivering_again_on_purpose_keeps_the_earlier_record() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    let run_dir = events.parent().unwrap().to_path_buf();
    let first = plan(&events, fx.patch_mode("first.patch"), &fx.settings()).unwrap().apply().unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let again = Settings { allow_repeat: true, ..fx.settings() };
    let second = plan(&events, fx.patch_mode("second.patch"), &again).unwrap().apply().unwrap();
    assert_eq!(delivery_json(&run_dir), second);
    let names: Vec<String> = fs::read_dir(&run_dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    let archived: Vec<&String> =
        names.iter().filter(|n| n.starts_with("delivery.") && n.ends_with(".json") && n.as_str() != DELIVERY_FILE).collect();
    assert_eq!(archived.len(), 1, "{names:?}");
    let kept: Delivered = serde_json::from_str(&fs::read_to_string(run_dir.join(archived[0])).unwrap()).unwrap();
    assert_eq!(kept, first);
    assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
}
