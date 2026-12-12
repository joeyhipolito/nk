//! The cost switches of the engine's side (`terse`, `lean_code`, `carry_chars`,
//! `resume_retry`). With every switch at its default a worker's prompt and request are what they
//! were before the switches existed; the goldens below were captured from the code as it stood before them.

use super::*;

/// The workspace folder of the harness, written as `<ws>` so a golden does not hold a temp path.
pub(super) fn plain(h: &Harness, text: &str) -> String {
    text.replace(&h.dir.path().display().to_string(), "<ws>")
}

/// `first`, then `build` (one check, `btests`, scripted by the caller), then `review`.
pub(super) fn three_phases() -> MissionSpec {
    let mut build = work("build", &["first"]);
    build.checks = vec![check("btests")];
    mission(vec![work("first", &[]), build, review("review", &["build"])])
}

const WORK_GOLDEN: &str = "# Mission: Test mission

## Your phase: build

do build

## What earlier phases did

### first

first said hello

## Acceptance checks

The phase passes only when these commands exit 0 (each line can be pasted into `sh` as it is):

- btests: `true`

The work started from commit base123. The checks see it as $NK_BASE; in your own shell, write the commit itself.

## Standing rules

- Work inside the workspace folder, `<ws>`, and change nothing outside it.
- Do not commit, push, switch branches, open pull requests or change git config. The engine records your work itself.
- git cannot write here (add, stash, restore, checkout -- <file>); to put a file back use `git show HEAD:<file> > <file>`, or `git diff HEAD -- <file> | git apply -R` (which also brings back an executable bit).
- Run the acceptance checks before you finish, and fix what they report.
- Run builds, tests and checks in the foreground with a timeout; never start a command in the background and then sleep to wait for it, and to wait for a file or a condition use one command that loops with a timeout.
- Nobody can answer questions. If something truly cannot be done, say what and why in your final message instead of asking.
- End with a short summary of what you changed and anything a reviewer should know.
";

const RETRY_GOLDEN: &str = "# Mission: Test mission

## Your phase: build

do build

## What earlier phases did

### first

first said hello

## What failed last time

Check `btests` failed (it exited 1). Its output ended:
1 test failed: parse_empty

## Acceptance checks

The phase passes only when these commands exit 0 (each line can be pasted into `sh` as it is):

- btests: `true`

The work started from commit base123. The checks see it as $NK_BASE; in your own shell, write the commit itself.

## Standing rules

- Work inside the workspace folder, `<ws>`, and change nothing outside it.
- Do not commit, push, switch branches, open pull requests or change git config. The engine records your work itself.
- git cannot write here (add, stash, restore, checkout -- <file>); to put a file back use `git show HEAD:<file> > <file>`, or `git diff HEAD -- <file> | git apply -R` (which also brings back an executable bit).
- Run the acceptance checks before you finish, and fix what they report.
- Run builds, tests and checks in the foreground with a timeout; never start a command in the background and then sleep to wait for it, and to wait for a file or a condition use one command that loops with a timeout.
- Nobody can answer questions. If something truly cannot be done, say what and why in your final message instead of asking.
- End with a short summary of what you changed and anything a reviewer should know.
";

const REVIEW_GOLDEN: &str = "# Mission: Test mission

## Your phase: review

do review

## What earlier phases did

### first

first said hello

### build

done

## How to report

Do not change any file. The work you are reviewing is committed in this workspace on top of commit base123; `git diff base123` shows it.\x20

END your final message with one JSON object, and nothing after it:

{\"blockers\": [\"each problem that must be fixed before this can ship\"], \"warnings\": [\"things worth knowing that do not block\"]}

Use an empty `blockers` list only when you found nothing that must be fixed. A missing or unreadable verdict fails the phase.

## Standing rules

- Work inside the workspace folder, `<ws>`, and change nothing outside it.
- Change no file and run no command that changes anything: no installs, no formatters, no git commands that write. Reading files and read-only commands such as `git diff` and `git log` are fine. If you do change a file, the change is thrown away and your verdict is not used.
- Do not commit, push, switch branches, open pull requests or change git config.
- Nobody can answer questions. If something truly cannot be checked, say what and why in your verdict instead of asking.
";

/// Runs the three phases with `build` failing its check once, under `policy`.
pub(super) fn run_three(policy: Policy) -> Harness {
    let mut h = Harness::new();
    h.policy = policy;
    h.checker.script("btests", vec![Ok(failing("1 test failed: parse_empty")), Ok(passing())]);
    h.worker.script("first", vec![Step { text: "first said hello".into(), ..Step::done() }]);
    h.worker.script("review", vec![Step::says(CLEAN)]);
    let summary = h.run(&three_phases());
    assert_eq!(summary.outcome, RunOutcome::Accepted, "{:?}", h.seq());
    h
}

pub(super) fn base_policy() -> Policy {
    Policy { baseline: Baseline::Off, ..Policy::default() }
}

#[test]
fn with_every_switch_at_its_default_a_work_a_retry_and_a_review_prompt_are_what_they_were() {
    let h = run_three(base_policy());
    let sent = h.worker.requests_for("build");
    assert_eq!(plain(&h, &sent[0].prompt), WORK_GOLDEN);
    assert_eq!(plain(&h, &sent[1].prompt), RETRY_GOLDEN);
    assert_eq!(plain(&h, &h.worker.requests_for("review")[0].prompt), REVIEW_GOLDEN);
    // Nothing else about the request changed either: no session, the model of the tier it is on.
    assert_eq!((sent[0].resume_session.as_deref(), sent[1].resume_session.as_deref()), (None, None));
    assert_eq!((sent[0].model.as_str(), sent[1].model.as_str()), ("claude-sonnet-5-5", "claude-opus-5-5"));
    assert_eq!((sent[0].may_write, h.worker.requests_for("review")[0].may_write), (true, false));
}
