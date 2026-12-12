//! The forms the planner's rule 11 gives are real
//! checks, and the rule says when they hold. Each is held against a real repository (made in a
//! temporary folder, with its own git settings): its result before the work and after it is the one
//! the rule says, and so is its result for a file that is new, one that was deleted, one that was
//! renamed and a binary one.

use crate::PlanRequest;
use crate::prompt::{CHECK_FORMS, CheckForm, build_prompt};
use std::path::Path;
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

const ORIGINAL: &str = "one\ntwo\nthree\n";

/// A repository with `README.md` (three lines), `make-line.sh`, `gone.txt`, `old.txt` and `blob.bin`,
/// committed: the state before the work.
fn repository() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    std::fs::write(dir.path().join("README.md"), ORIGINAL).unwrap();
    std::fs::write(dir.path().join("make-line.sh"), "echo line\n").unwrap();
    std::fs::write(dir.path().join("gone.txt"), "a\nb\nc\n").unwrap();
    std::fs::write(dir.path().join("old.txt"), "same\ncontent\nhere\n").unwrap();
    std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "before"]);
    let base = git(dir.path(), &["rev-parse", "HEAD"]);
    (dir, base)
}

/// What the engine does after an attempt: the work is a commit.
fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn do_the_work_and_commit(dir: &Path) {
    let mut readme = std::fs::read_to_string(dir.join("README.md")).unwrap();
    readme.push_str("four\n");
    std::fs::write(dir.join("README.md"), readme).unwrap();
    commit(dir, "attempt 1");
}

/// The form's command with `file` made `target`.
fn command_for(command: &str, target: &str) -> String {
    command.replace("-- file", &format!("-- {target}")).replace(":file", &format!(":{target}")).replace("<(sed '$d' file)", &format!("<(sed '$d' {target})"))
}

/// Runs `script` as the engine's check runs, under bash with pipefail, in the repository, with
/// `NK_BASE` and `NK_PHASE_BASE`. Returns whether it passed and what it printed.
fn run(dir: &Path, script: &str, base: &str, phase_base: &str) -> (bool, Vec<u8>) {
    let out = Command::new("bash")
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("NK_BASE", base)
        .env("NK_PHASE_BASE", phase_base)
        .args(["-o", "pipefail", "-c", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    (out.status.success(), out.stdout)
}

fn passes(dir: &Path, command: &str, target: &str, base: &str, phase_base: &str) -> bool {
    run(dir, &command_for(command, target), base, phase_base).0
}

fn target_of(form: &CheckForm) -> &'static str {
    if form.file_changed_by_the_work { "README.md" } else { "make-line.sh" }
}

fn form(meaning: &str) -> &'static CheckForm {
    CHECK_FORMS.iter().find(|f| f.meaning == meaning).unwrap_or_else(|| panic!("no form {meaning:?}"))
}

#[test]
fn each_form_in_rule_11_does_before_the_work_and_after_it_what_the_rule_says() {
    for form in &CHECK_FORMS {
        let (repo, base) = repository();
        let target = target_of(form);
        let before = passes(repo.path(), form.command, target, &base, &base);
        assert_eq!(before, form.passes_before, "`{}` ({}) before the work", form.command, form.meaning);
        do_the_work_and_commit(repo.path());
        let after = passes(repo.path(), form.command, target, &base, &base);
        assert_eq!(after, form.passes_after, "`{}` ({}) after the work", form.command, form.meaning);
    }
}

#[test]
fn the_forms_that_prove_a_change_fail_before_it_and_the_guards_never_fail_so_they_cannot_be_the_only_check() {
    let proving: Vec<&CheckForm> = CHECK_FORMS.iter().filter(|f| !f.passes_before && f.passes_after).collect();
    assert_eq!(proving.len(), 2, "the two that say a file changed");
    for meaning in ["this phase leaves the file alone", "the whole mission leaves the file alone"] {
        let guard = form(meaning);
        assert!(guard.passes_before && guard.passes_after && guard.note.contains("guard"), "{meaning}");
    }
    assert!(form("this phase leaves the file alone").command.contains("$NK_PHASE_BASE"));
    assert!(form("the whole mission leaves the file alone").command.contains("$NK_BASE\""));
}

#[test]
fn the_file_as_it_was_prints_the_bytes_the_phase_found_and_head_in_its_place_would_not() {
    let show = form("the file as it was");
    let (repo, base) = repository();
    let (ok, before) = run(repo.path(), &command_for(show.command, "README.md"), &base, &base);
    assert!(ok);
    assert_eq!(before, ORIGINAL.as_bytes(), "before the work it prints the file");
    do_the_work_and_commit(repo.path());
    let (ok, after) = run(repo.path(), &command_for(show.command, "README.md"), &base, &base);
    assert!(ok);
    assert_eq!(after, ORIGINAL.as_bytes(), "after the work it still prints the file as it was, not as it is now");
    // The form with HEAD in its place prints the work: the bytes tell the two apart where the exit status cannot.
    let (ok, head) = run(repo.path(), &command_for(&show.command.replace("$NK_PHASE_BASE", "HEAD").replace("\"HEAD\"", "HEAD"), "README.md"), &base, &base);
    assert!(ok);
    assert_ne!(head, ORIGINAL.as_bytes(), "git show HEAD:file prints the work itself");
    assert!(String::from_utf8_lossy(&head).ends_with("four\n"));
}

/// Applies `work` to a fresh repository, commits it, and returns the repository and its base.
fn after(work: impl Fn(&Path)) -> (tempfile::TempDir, String) {
    let (repo, base) = repository();
    work(repo.path());
    commit(repo.path(), "attempt 1");
    (repo, base)
}

/// The result of every form for `target`: changed, one line added, as it was, this phase leaves it alone,
/// the mission leaves it alone.
fn results(repo: &Path, base: &str, target: &str) -> [bool; 5] {
    let mut out = [false; 5];
    for (slot, f) in out.iter_mut().zip(CHECK_FORMS.iter()) {
        *slot = passes(repo, f.command, target, base, base);
    }
    out
}

#[test]
fn for_a_file_the_work_adds_the_changed_forms_pass_and_the_file_as_it_was_fails() {
    let (repo, base) = after(|dir| std::fs::write(dir.join("new.txt"), "only line\n").unwrap());
    // changed, one line added, as it was, phase guard, mission guard
    assert_eq!(results(repo.path(), &base, "new.txt"), [true, true, false, false, false], "there is nothing at the base to show, and the guards fail on a file that appeared");
    let (repo_before, base_before) = repository();
    assert!(!passes(repo_before.path(), CHECK_FORMS[0].command, "new.txt", &base_before, &base_before), "before the work a file that is not there is not changed");
}

#[test]
fn for_a_file_the_work_deletes_the_changed_form_passes_and_the_file_as_it_was_still_prints() {
    let (repo, base) = after(|dir| std::fs::remove_file(dir.join("gone.txt")).unwrap());
    assert_eq!(results(repo.path(), &base, "gone.txt"), [true, false, true, false, false], "numstat says 0 added and 3 deleted, not one line added");
    let (ok, bytes) = run(repo.path(), &command_for(form("the file as it was").command, "gone.txt"), &base, &base);
    assert!(ok);
    assert_eq!(bytes, b"a\nb\nc\n");
}

#[test]
fn for_a_file_the_work_renames_the_old_name_shows_and_the_new_name_does_not() {
    let (repo, base) = after(|dir| {
        git(dir, &["mv", "old.txt", "renamed.txt"]);
    });
    let old = results(repo.path(), &base, "old.txt");
    let new = results(repo.path(), &base, "renamed.txt");
    assert_eq!((old[0], old[2]), (true, true), "the old name changed and can still be shown as it was: {old:?}");
    assert_eq!((new[0], new[2]), (true, false), "the new name changed, and there was nothing at that name to show: {new:?}");
}

#[test]
fn for_a_binary_file_the_changed_form_works_and_the_one_line_form_cannot() {
    let (repo, base) = after(|dir| std::fs::write(dir.join("blob.bin"), [0u8, 9, 9, 9, 9]).unwrap());
    let r = results(repo.path(), &base, "blob.bin");
    assert!(r[0], "changed: a binary file differs like any other");
    assert!(!r[1], "exactly one line added: git prints `-` and `-` for a binary file, so it cannot pass");
    let (_, printed) = run(repo.path(), &command_for(r#"git diff --numstat "$NK_PHASE_BASE" -- file | cut -f1,2"#, "blob.bin"), &base, &base);
    assert_eq!(String::from_utf8_lossy(&printed).trim(), "-\t-");
}

#[test]
fn the_examples_the_first_round_gave_were_not_checks_and_these_are() {
    let (repo, base) = repository();
    let numstat = r#"git diff --numstat "$NK_BASE" -- README.md"#;
    let exit_code = r#"git diff --exit-code "$NK_BASE" -- README.md"#;
    assert!(passes(repo.path(), numstat, "README.md", &base, &base), "numstat exits 0 before the work: it proves nothing alone");
    assert!(passes(repo.path(), exit_code, "README.md", &base, &base), "--exit-code passes BEFORE the work ...");
    do_the_work_and_commit(repo.path());
    assert!(!passes(repo.path(), exit_code, "README.md", &base, &base), "... and fails after it: the opposite of changed");
    assert!(passes(repo.path(), numstat, "README.md", &base, &base), "numstat still exits 0");
}

#[test]
fn in_a_later_phase_the_mission_guard_fails_before_the_phase_has_done_anything_and_the_phase_guard_does_not() {
    let (repo, base) = repository();
    do_the_work_and_commit(repo.path());
    // The first phase's change is committed; the second phase starts here and has done nothing.
    let phase_base = git(repo.path(), &["rev-parse", "HEAD"]);
    let phase_guard = form("this phase leaves the file alone");
    let mission_guard = form("the whole mission leaves the file alone");
    assert!(passes(repo.path(), phase_guard.command, "README.md", &base, &phase_base), "the phase has not touched the file");
    assert!(!passes(repo.path(), mission_guard.command, "README.md", &base, &phase_base), "the mission guard fails: an earlier phase changed the file");
    // And the changed form against the mission base already passes in the second phase; against the phase base it does not.
    let changed = form("this file was changed");
    assert!(!passes(repo.path(), changed.command, "README.md", &base, &phase_base));
    let wrong = changed.command.replace("$NK_PHASE_BASE", "$NK_BASE");
    assert!(passes(repo.path(), &wrong, "README.md", &base, &phase_base), "the same form against the mission base already passes");
}

#[test]
fn the_prompt_carries_each_form_with_what_it_does_the_two_bases_and_the_warning_about_exit_codes() {
    let prompt = build_prompt(&PlanRequest::new("make the parser reject unterminated strings"), None, None);
    for form in &CHECK_FORMS {
        let line = format!("- \"{}\": `{}` ({})", form.meaning, form.command, form.note);
        assert!(prompt.contains(&line), "missing {line}");
    }
    for needle in [
        "`$NK_BASE` is the commit the whole mission started from",
        "`$NK_PHASE_BASE` is the commit the workspace was at when this phase started",
        "a later phase's check against `$NK_BASE` also sees what the earlier phases did, and can pass before this phase has done anything",
        "`git diff --numstat` exits 0 whatever it prints",
        "`git diff --exit-code` (or `--quiet`) with no `!` passes BEFORE the work and fails after it",
        "NK_BASE=$(git rev-parse HEAD) NK_PHASE_BASE=$(git rev-parse HEAD) bash -o pipefail -c",
        "for a path that was there when the phase started",
        "it FAILS before the phase when an earlier phase changed the file",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}");
    }
}
