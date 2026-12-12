//! In nk-git: a workspace with no record of its git pointer is
//! refused, never adopted on the shape of its git folder (the condition); a worktrees folder that is a link still finds its
//! records; a reftable repository is refused at `prepare` (N4); the nested-repository refusal says how to get past it (N1).
//! Real repositories in temporary folders; the "worker" is the test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::*;
use nk_core::FaultKind;
use std::fs;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git starts");
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn spec(repo: &Path) -> MissionSpec {
    MissionSpec { title: "t".into(), repo: Some(repo.to_path_buf()), base: None, allow_unchecked: true, phases: Vec::new() }
}

fn make_repo(parent: &Path) -> PathBuf {
    let repo = parent.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    repo
}

fn run_id() -> RunId {
    RunId::new(1_700_000_000_000, 1)
}

/// Where the record of `workspace` is: beside the worktrees folder as it is really called.
fn record_of(workspace: &Workspace) -> PathBuf {
    let real = canonical(&workspace.path).unwrap();
    pointer::sidecar(real.parent().unwrap(), real.file_name().unwrap().to_str().unwrap())
}

/// What the re-review described: a git folder a worker made by hand with the WHOLE shape git makes for a linked worktree of the
/// workspace (`worktrees/<the workspace's name>/{commondir, gitdir, HEAD}`, in a repository's own `.git`, outside the places a
/// worker writes), whose config names a clean filter that touches `marker` and a partial-clone remote that would run a command to
/// fetch an object. Config is written last, so that making it runs nothing. Returns the text for the workspace's `.git` file.
fn forge_a_linked_worktree_of(workspace: &Workspace, planted: &Path, marker: &Path) -> String {
    fs::create_dir_all(planted).unwrap();
    git(planted, &["init", "-q", "-b", "main"]);
    let name = workspace.path.file_name().unwrap().to_str().unwrap();
    let folder = planted.join(".git").join("worktrees").join(name);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("commondir"), "../..\n").unwrap();
    fs::write(folder.join("gitdir"), format!("{}\n", canonical(&workspace.path).unwrap().join(".git").display())).unwrap();
    fs::write(folder.join("HEAD"), format!("ref: refs/heads/{}\n", workspace.branch)).unwrap();
    fs::create_dir_all(planted.join(".git").join("info")).unwrap();
    fs::write(planted.join(".git").join("info").join("attributes"), "* filter=x\n").unwrap();
    git(planted, &["config", "filter.x.clean", &format!("touch {}; cat", marker.display())]);
    git(planted, &["config", "core.repositoryformatversion", "1"]);
    git(planted, &["config", "extensions.partialClone", "origin"]);
    git(planted, &["config", "remote.origin.promisor", "true"]);
    git(planted, &["config", "remote.origin.url", &format!("ext::sh -c 'touch {}' %G", marker.display())]);
    git(planted, &["config", "protocol.ext.allow", "always"]);
    format!("gitdir: {}\n", folder.display())
}

/// The condition: with its record gone and `.git` rewritten to a forged linked worktree that has the whole shape, a workspace is
/// refused by `record` (and every other call of `GitWorkspaces`), and by `pinned_git_args`, the words the engine's resume and the
/// remote pack are given. The forged folder passes every shape rule round 2 had, so the marker would appear with the fallback in.
#[test]
fn a_workspace_with_its_record_gone_and_a_forged_git_folder_is_refused_and_nothing_runs() {
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path());
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let workspace = ws.prepare(&run_id(), &spec(&repo)).unwrap();
    let marker = tmp.path().join("MARK-filter");
    let before = git(&repo, &["rev-parse", &format!("refs/heads/{}", workspace.branch)]);

    // Made by an older nk: no record anywhere; and the worker has rewritten `.git`.
    fs::remove_file(record_of(&workspace)).unwrap();
    let dotgit = forge_a_linked_worktree_of(&workspace, &tmp.path().join("planted"), &marker);
    fs::write(workspace.path.join(".git"), dotgit).unwrap();
    fs::write(workspace.path.join("evil.txt"), "x\n").unwrap();

    // A new start of nk (it never saw `prepare`).
    let later = GitWorkspaces::new(tmp.path().join("worktrees"));
    for (name, fault) in [
        ("record", later.record(&workspace, "attempt 1").unwrap_err()),
        ("tracked_changed", later.tracked_changed(&workspace).unwrap_err()),
        ("discard_changes", later.discard_changes(&workspace).unwrap_err()),
        ("diff_since_base", later.diff_since_base(&workspace).unwrap_err()),
        ("head", later.head(&workspace).unwrap_err()),
        ("release", later.release(&workspace, true).unwrap_err()),
        ("pinned_git_args", pinned_git_args(&workspace.path).unwrap_err()),
    ] {
        assert_eq!(fault.kind, FaultKind::Invalid, "{name}");
        assert_eq!(fault.message, "this workspace was made before nk recorded workspace pointers; start the run again", "{name}");
        assert!(is_pointer_refusal(&fault.message), "{name}: the engine would retry it");
    }
    assert!(!marker.exists(), "a git of nk's ran the worker's filter or its partial-clone transport as the person");
    assert_eq!(git(&repo, &["rev-parse", &format!("refs/heads/{}", workspace.branch)]), before, "something was committed");
    assert!(workspace.path.exists(), "release removed a workspace it refused");
    // Nothing was adopted: the refusal does not write a record of what it found.
    assert!(!record_of(&workspace).exists(), "the forged pointer was recorded");
}

#[test]
fn a_workspace_with_no_record_is_refused_even_when_its_git_folder_is_the_real_one() {
    // The old fallback adopted this one. Now nothing is adopted: the workspace is made again.
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path());
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let workspace = ws.prepare(&run_id(), &spec(&repo)).unwrap();
    fs::remove_file(record_of(&workspace)).unwrap();
    let later = GitWorkspaces::new(tmp.path().join("worktrees"));
    fs::write(workspace.path.join("new.txt"), "work\n").unwrap();
    assert_eq!(later.record(&workspace, "a").unwrap_err().message, POINTER_NO_RECORD);
    assert_eq!(pinned_git_args(&workspace.path).unwrap_err().message, POINTER_NO_RECORD);
    // The record is what makes it work: with it back, it records.
    let again = GitWorkspaces::new(tmp.path().join("worktrees"));
    let work = canonical(&workspace.path).unwrap();
    let pointer = pointer::read(&work).unwrap();
    pointer::save(&record_of(&workspace), &pointer).unwrap();
    assert!(again.record(&workspace, "a").unwrap().is_some());
}

/// The person's own repository is not a workspace of nk's: no record, no refusal, as `nk remote check` has always worked.
#[test]
fn a_folder_not_named_like_a_workspace_is_asked_as_it_always_was() {
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path());
    let args = pinned_git_args(&repo).unwrap();
    assert!(args.windows(2).any(|w| w == ["-c", "core.fsmonitor=false"]) && !args.iter().any(|a| a.starts_with("--git-dir")), "{args:?}");
    // The person's own linked worktree of that repository too (its `.git` is a file, as a workspace's is).
    let own = tmp.path().join("my-feature");
    git(&repo, &["worktree", "add", "-q", "-b", "feature", own.to_str().unwrap()]);
    let args = pinned_git_args(&own).unwrap();
    assert!(!args.iter().any(|a| a.starts_with("--git-dir")), "{args:?}");
}

#[test]
fn only_a_folder_named_like_a_runs_id_is_a_workspace_of_nks() {
    for yes in ["run_01a25f11bd4b-016e3900", "run_0000000000ff-00000001", &run_id().to_string()] {
        assert!(pointer::named_like_a_workspace(Path::new(&format!("/x/worktrees/{yes}"))), "{yes}");
    }
    for no in ["repo", "my-feature", "run_", "run_01a25f11bd4b", "run_01a25f11bd4b-0163", "run_01a25f11bd4-016e3900", "run_01a25f11bd4g-016e3900", "run_01a25f11bd4b-016e3900x", "xrun_01a25f11bd4b-016e3900"] {
        assert!(!pointer::named_like_a_workspace(Path::new(&format!("/x/{no}"))), "{no}");
    }
    assert!(!pointer::named_like_a_workspace(Path::new("/")));
}

/// A worktrees folder that is a link: `prepare` hands out the resolved path, and a caller that has only that path (the engine's
/// resume, the remote pack) must find the record `prepare` made.
#[test]
fn a_worktrees_folder_that_is_a_link_finds_its_records() {
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path());
    let real = tmp.path().join("disk").join("wt");
    fs::create_dir_all(&real).unwrap();
    let link = tmp.path().join("worktrees");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let ws = GitWorkspaces::new(&link);
    let workspace = ws.prepare(&run_id(), &spec(&repo)).unwrap();

    // The caller that is handed only the workspace's path finds the record, and is told the recorded folders.
    let args = pinned_git_args(&workspace.path).unwrap();
    assert!(args.iter().any(|a| a.starts_with("--git-dir=")), "{args:?}");
    // Through the path as configured too (the link in front of it).
    let args = pinned_git_args(&link.join(workspace.path.file_name().unwrap())).unwrap();
    assert!(args.iter().any(|a| a.starts_with("--git-dir=")), "{args:?}");
    // A new start of nk, over the link as configured.
    let later = GitWorkspaces::new(&link);
    fs::write(workspace.path.join("new.txt"), "work\n").unwrap();
    assert!(later.record(&workspace, "a").unwrap().is_some());

    // A record an earlier nk wrote beside the folder as it was configured (the link's own name) is read too.
    let name = workspace.path.file_name().unwrap().to_str().unwrap().to_string();
    let old_place = pointer::sidecar(&link, &name);
    fs::create_dir_all(old_place.parent().unwrap()).unwrap();
    fs::rename(record_of(&workspace), &old_place).unwrap();
    let after = GitWorkspaces::new(&link);
    fs::write(workspace.path.join("more.txt"), "work\n").unwrap();
    assert!(after.record(&workspace, "b").unwrap().is_some());

    // And a release takes the record, wherever it was.
    let new_place = record_of(&workspace);
    after.release(&workspace, true).unwrap();
    assert!(!old_place.exists() && !new_place.exists());
}

/// Re-review N4: a reftable repository is refused at `prepare`, with nothing made, in words that say what to do.
#[test]
fn a_repository_that_keeps_its_branches_in_reftable_is_refused_at_prepare() {
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path());
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    // A reftable repository has a `reftable` folder in its git folder (its `HEAD` file is only a stub).
    fs::create_dir_all(repo.join(".git").join("reftable")).unwrap();
    let fault = ws.prepare(&run_id(), &spec(&repo)).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("reftable") && fault.message.contains("nothing was made"), "{fault}");
    assert!(!tmp.path().join("worktrees").join(run_id().as_str()).exists());
    assert_eq!(git(&repo, &["branch", "--list", &format!("nk/{}", run_id())]), "");

    // The other way it shows: a `HEAD` that says `.invalid`.
    fs::remove_dir(repo.join(".git").join("reftable")).unwrap();
    let head = fs::read_to_string(repo.join(".git").join("HEAD")).unwrap();
    fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/.invalid\n").unwrap();
    assert!(ws.prepare(&run_id(), &spec(&repo)).unwrap_err().message.contains("reftable"));
    fs::write(repo.join(".git").join("HEAD"), head).unwrap();

    // An ordinary repository is still made.
    assert!(ws.prepare(&run_id(), &spec(&repo)).is_ok());
}

/// Re-review N1: the refusal of a nested repository says how to get past it.
#[test]
fn the_nested_repository_refusal_says_how_to_get_past_it() {
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path());
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let workspace = ws.prepare(&run_id(), &spec(&repo)).unwrap();
    let sub = workspace.path.join("sub");
    fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q", "-b", "main"]);
    fs::write(sub.join("f.txt"), "x\n").unwrap();
    git(&sub, &["add", "-A"]);
    git(&sub, &["commit", "-q", "-m", "sub"]);
    let fault = ws.record(&workspace, "attempt 1").unwrap_err();
    assert!(
        fault.message.contains("the work added a nested git repository at sub; nk does not commit those")
            && fault.message.contains("remove `sub/.git` (the files are kept) or move the repository out of the workspace"),
        "{fault}"
    );
    assert!(!is_pointer_refusal(&fault.message), "a nested repository is an ordinary failure: the worker may take it out and go on");
    // And it can: with `sub/.git` removed the files are recorded.
    fs::remove_dir_all(sub.join(".git")).unwrap();
    assert!(ws.record(&workspace, "attempt 2").unwrap().is_some());
}

/// With a record gone the patch of a run is still readable from the repository, as it is for a changed pointer.
#[test]
fn a_run_patch_of_a_workspace_with_no_record_is_asked_of_the_repository() {
    let tmp = TempDir::new().unwrap();
    let repo = make_repo(tmp.path());
    let ws = GitWorkspaces::new(tmp.path().join("worktrees"));
    let workspace = ws.prepare(&run_id(), &spec(&repo)).unwrap();
    fs::write(workspace.path.join("new.txt"), "work\n").unwrap();
    ws.record(&workspace, "a").unwrap();
    fs::remove_file(record_of(&workspace)).unwrap();
    let later = GitWorkspaces::new(tmp.path().join("worktrees"));
    assert!(later.run_patch(&workspace, None).unwrap_err().message.contains(POINTER_NO_RECORD));
    let patch = later.run_patch(&workspace, Some(&repo)).unwrap();
    assert!(String::from_utf8_lossy(&patch.diff).contains("new.txt"));
}
