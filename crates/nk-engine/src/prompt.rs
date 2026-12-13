//! Pure helpers: the prompt a worker is given, and reading a reviewer's verdict.

use crate::{CostSwitches, ReviewAccess};
use nk_core::{PhaseId, PhaseKind, PhaseSpec};
use serde::Deserialize;
use std::path::Path;

/// A verdict file the engine still reads if a worker that can write one leaves it, relative to
/// the workspace. No prompt offers it: a reviewer's verdict is the end of its final message.
pub(crate) const REVIEW_FILE: &str = ".nk/review.json";

const FAILURE_CUT: usize = 4500;
pub(crate) const BLOCKER_CUT: usize = 1000;

/// The rule `terse` adds to every worker's standing rules: short prose for a person, and
/// never a shortened line of code, command, path, error text or test output.
pub(crate) const TERSE_RULE: &str = "Write your final message, and any prose you write for a person, as short plain sentences: \
    do not restate the task, do not narrate what you are about to do, and do not end with a summary of what the \
    message already said. Code, commands, paths, error text and test output are always written in full and never shortened.";

/// The rule `lean_code` adds to a work phase's standing rules.
pub(crate) const LEAN_CODE_RULE: &str = "Write the least code that makes the acceptance checks pass and keeps the existing tests green: \
    no option, parameter, abstraction or file that the objective did not ask for, and no comment that says what the code already says.";

/// The prompt of a retry that goes on in the session of the attempt before it (`resume_retry`): the failure and what to do
/// about it, then the acceptance checks and the standing rules exactly as the full prompt builds them for this phase (the
/// `terse` and `lean_code` rules included when they are on, `$NK_BASE` where the full prompt names it), so that none of them
/// depends on the earlier turn still being in the session's context. It leaves out what the session already holds and that
/// does not bind: the objective, what earlier phases did, the skills text and the baseline.
pub fn build_retry_prompt(input: &PromptInput<'_>, access: ReviewAccess, phase_base: &str, cost: &CostSwitches, failure: &str) -> String {
    let mut out = format!(
        "Your last attempt did not pass.\n\n## What failed last time\n\n{}\n\nFix that in the same workspace, and end as before \
         with a short summary of what you changed.\n\n",
        cut(failure.trim(), FAILURE_CUT)
    );
    out.push_str(&checks_section(input.phase, input.base_commit, phase_base));
    out.push_str(&standing_rules(input.phase, input.workdir, access, cost));
    out
}

/// The section that lists a work phase's acceptance checks, and names the commit the work started from. Empty when the
/// phase has no checks.
fn checks_section(phase: &PhaseSpec, base_commit: &str, phase_base: &str) -> String {
    let mut out = String::new();
    if phase.checks.is_empty() {
        return out;
    }
    out.push_str("## Acceptance checks\n\nThe phase passes only when these commands exit 0 (each line can be pasted into `sh` as it is):\n\n");
    for check in &phase.checks {
        let command = inline_code(&shell_quote_argv(&check.argv));
        out.push_str(&format!("- {}: {command}\n", check.name));
    }
    out.push('\n');
    if !base_commit.is_empty() {
        if phase_base.is_empty() || phase_base == base_commit {
            out.push_str(&format!(
                "The work started from commit {base_commit}. The checks see it as $NK_BASE; in your own shell, write the commit itself.\n\n"
            ));
        } else {
            out.push_str(&format!(
                "The work started from commit {base_commit}; this phase started from commit {phase_base}. The checks see them as $NK_BASE and $NK_PHASE_BASE; in your own shell, write the commits themselves.\n\n"
            ));
        }
    }
    out
}

/// Where one acceptance check stood before any work was done on a phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaselineCheck {
    /// The check's name.
    pub name: String,
    /// Whether it already passed.
    pub passed: bool,
    /// The end of its output, as the checker reported it.
    pub output_tail: String,
}

/// What goes into one worker prompt.
pub struct PromptInput<'a> {
    /// The mission's title.
    pub mission_title: &'a str,
    /// The phase being run.
    pub phase: &'a PhaseSpec,
    /// Persona text, when the persona was found.
    pub persona: Option<&'a str>,
    /// What earlier phases this one builds on did: their id and final message.
    pub earlier: &'a [(PhaseId, String)],
    /// What went wrong in the previous attempt, already in words.
    pub last_failure: Option<&'a str>,
    /// Review blockers this (work) phase must now fix.
    pub blockers: &'a [String],
    /// The commit the workspace branched from; lets a reviewer see the work with `git diff`.
    pub base_commit: &'a str,
    /// The workspace folder the worker runs in; the standing rules name it.
    pub workdir: &'a Path,
    /// Where each check of a work phase stood before its first attempt, in the phase's check
    /// order. Only the first attempt is told; empty means there is nothing to say.
    pub baseline: &'a [BaselineCheck],
    /// For a review: the work phases it depends on that were accepted although every one of
    /// their checks already passed before any work was done.
    pub unevidenced: &'a [PhaseId],
    /// For a review: the text of the repository's `REVIEW.md` as it is in the run's base commit, when there is one. A work
    /// phase never carries it.
    pub review_rules: Option<&'a str>,
}

/// The most characters of `REVIEW.md` a review prompt carries.
pub(crate) const REVIEW_RULES_CUT: usize = 6000;

/// The section of a review prompt that holds the repository's own review rules; empty when there are none.
fn review_rules_section(rules: Option<&str>) -> String {
    let Some(text) = rules.map(str::trim).filter(|t| !t.is_empty()) else {
        return String::new();
    };
    format!(
        "## This repository's review rules (REVIEW.md)\n\nThese are the project's own rules for what to look hard at. They add to your \
         objective and do not replace it, and a blocker is still only a real defect.\n\n{}\n\n",
        cut(text, REVIEW_RULES_CUT)
    )
}

/// Cuts `text` to at most `max` characters on a character boundary, marking the cut.
pub(crate) fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}… [cut]", &text[..end]),
        None => text.to_string(),
    }
}

/// Characters that never need quoting in a POSIX shell word. `=` is handled apart: it is
/// only bare after the first word, where it cannot turn the word into an assignment.
fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_@%+:,./-".contains(c)
}

/// One word, quoted so that a POSIX shell reads back exactly `word`: plain words stay
/// bare, anything else (including the empty word) is single-quoted with embedded single
/// quotes written as `'\''`.
fn shell_quote(word: &str, allow_equals: bool) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| is_plain(c) || (allow_equals && c == '='));
    if plain { word.to_string() } else { format!("'{}'", word.replace('\'', r"'\''")) }
}

/// Renders an argv as one line of shell text: pasting it into `sh` runs exactly that argv,
/// never a different command. `["sh", "-c", "test \"$(x)\" = y"]` becomes
/// `sh -c 'test "$(x)" = y'`, not `sh -c test "$(x)" = y`.
pub fn shell_quote_argv(argv: &[String]) -> String {
    let words: Vec<String> = argv.iter().enumerate().map(|(i, word)| shell_quote(word, i > 0)).collect();
    words.join(" ")
}

/// Wraps text as inline Markdown code, using a longer fence than any backtick run inside.
fn inline_code(text: &str) -> String {
    let (mut longest, mut run) = (0, 0);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    if longest == 0 { format!("{fence}{text}{fence}") } else { format!("{fence} {text} {fence}") }
}

/// What a worker that edits files is told about git: the workspace's git folder is walled from
/// its shell and its file tools, so `git add`, `stash`, `restore` and `checkout -- <file>` fail, and a file is put back with a
/// plain read of the committed copy. Said in the writer's rules and in the rules of a reviewer that may run things.
pub(crate) const GIT_CANNOT_WRITE_RULE: &str =
    "git cannot write here (add, stash, restore, checkout -- <file>); to put a file back use `git show HEAD:<file> > <file>`, or `git diff HEAD -- <file> | git apply -R` (which also brings back an executable bit).";

/// What a worker that runs builds, tests or checks is told about waiting for them. Claude Code refuses
/// `sleep N; cat <output of a background task>`, and each refusal costs a turn (62 refusals in the 91 failed runs of the blocker
/// sort of 11 Dec, 59 of them in work phases). Said in the writer's rules and in the rules of a reviewer that may run things.
pub(crate) const FOREGROUND_RULE: &str =
    "Run builds, tests and checks in the foreground with a timeout; never start a command in the background and then sleep to wait for it, and to wait for a file or a condition use one command that loops with a timeout.";

/// The standing rules for a phase, as one short section. They say what a worker may not do
/// and what it should end with; the engine, not the worker, makes the commits. Missions may
/// point a worker at tools outside the workspace (an interpreter in another folder), so the
/// rule is to change nothing outside it, not to stay away from it. `access` only matters to a
/// review: a reviewer that may run things is not told to run nothing.
fn standing_rules(phase: &PhaseSpec, workdir: &Path, access: ReviewAccess, cost: &CostSwitches) -> String {
    let folder = inline_code(&workdir.display().to_string());
    let mut out = String::from("## Standing rules\n\n");
    match phase.kind {
        PhaseKind::Work => {
            out.push_str(&format!("- Work inside the workspace folder, {folder}, and change nothing outside it.\n"));
            out.push_str(
                "- Do not commit, push, switch branches, open pull requests or change git config. \
                 The engine records your work itself.\n",
            );
            out.push_str(&format!("- {GIT_CANNOT_WRITE_RULE}\n"));
            if !phase.checks.is_empty() {
                out.push_str("- Run the acceptance checks before you finish, and fix what they report.\n");
            }
            out.push_str(&format!("- {FOREGROUND_RULE}\n"));
            out.push_str(
                "- Nobody can answer questions. If something truly cannot be done, say what and why \
                 in your final message instead of asking.\n",
            );
            out.push_str("- End with a short summary of what you changed and anything a reviewer should know.\n");
            if cost.lean_code {
                out.push_str(&format!("- {LEAN_CODE_RULE}\n"));
            }
        }
        PhaseKind::Review => {
            out.push_str(&format!("- Work inside the workspace folder, {folder}, and change nothing outside it.\n"));
            match access {
                ReviewAccess::ReadOnly => out.push_str(
                    "- Change no file and run no command that changes anything: no installs, no formatters, \
                     no git commands that write. Reading files and read-only commands such as `git diff` and \
                     `git log` are fine. If you do change a file, the change is thrown away and your verdict \
                     is not used.\n",
                ),
                ReviewAccess::MayRun => out.push_str(
                    "- Leave every tracked file exactly as committed (see \"What you may run\"). If you leave \
                     one changed, everything is thrown away and your verdict is not used.\n",
                ),
            }
            out.push_str("- Do not commit, push, switch branches, open pull requests or change git config.\n");
            if access == ReviewAccess::MayRun {
                out.push_str(&format!("- {GIT_CANNOT_WRITE_RULE}\n"));
                out.push_str(&format!("- {FOREGROUND_RULE}\n"));
            }
            out.push_str(
                "- Nobody can answer questions. If something truly cannot be checked, say what and why \
                 in your verdict instead of asking.\n",
            );
        }
    }
    if cost.terse {
        out.push_str(&format!("- {TERSE_RULE}\n"));
    }
    out
}

/// The section that tells a reviewer which may run things what it may do and what the engine
/// does with what it leaves behind. Only a review under `ReviewAccess::MayRun` gets it.
fn may_run_section() -> &'static str {
    "## What you may run\n\n\
     You may run the project's tests and other commands, and you may make scratch files, for example a test \
     of your own. Leave every tracked file exactly as it is committed: if you edit one to try something (to \
     see a test fail, say), put it back before you finish. Whatever else you leave behind is thrown away, and \
     if a tracked file is left changed everything is thrown away and your verdict is not used. You cannot \
     commit. Your verdict is still the end of your final message, and it is about the work as committed: say \
     in it what you ran and what that showed.\n\n"
}

/// The section that says where the checks stood before any work: each as failing now (with the
/// end of its output, cut as a failure is cut) or already passing. Empty when there is nothing to
/// say. When every check already passes, the checks cannot tell the worker when it is done, and
/// the section says so instead of asking for the passing ones to be kept passing.
fn baseline_section(phase: &PhaseSpec, baseline: &[BaselineCheck]) -> String {
    if baseline.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Where the checks stand now\n\n");
    if baseline.iter().all(|c| c.passed) {
        out.push_str(
            "Every acceptance check already passes on the workspace as it is, so the checks cannot tell you \
             when you are done. Follow the objective, and do not stop just because they pass.\n\n",
        );
    } else {
        out.push_str(
            "Before any work was done, the acceptance checks were run on the workspace as it is. Make the \
             failing ones pass and keep the passing ones passing.\n\n",
        );
    }
    for check in baseline {
        if check.passed {
            out.push_str(&format!("- {}: already passing\n", check.name));
        } else {
            let tail = cut(check.output_tail.trim(), FAILURE_CUT);
            out.push_str(&format!("- {}: failing now. Its output ended:\n{tail}\n", check.name));
        }
    }
    // A baseline that stopped early (`Baseline::Proof`) has fewer results than the phase has checks.
    if baseline.len() < phase.checks.len() {
        let names: Vec<&str> = phase.checks[baseline.len()..].iter().map(|c| c.name.as_str()).collect();
        out.push_str(&format!(
            "- Not run before the work: {}. They were not run, so how they stood before the work is unknown.\n",
            names.join(", ")
        ));
    }
    out.push('\n');
    out
}

/// The section a reviewer gets about work accepted without evidence. Empty when there is none.
fn unevidenced_section(phases: &[PhaseId], base_commit: &str) -> String {
    if phases.is_empty() {
        return String::new();
    }
    let names: Vec<String> = phases.iter().map(|p| format!("`{p}`")).collect();
    let mut out = format!(
        "## Work accepted without evidence\n\nEvery check of {} already passed before any work was done, so \
         the checks do not show that anything was done. Judge that work from the change itself, not from the \
         checks passing",
        names.join(", ")
    );
    if base_commit.is_empty() {
        out.push_str(".\n\n");
    } else {
        out.push_str(&format!(": `git diff {base_commit}` shows it.\n\n"));
    }
    out
}

/// Builds the full prompt for one attempt, for a reviewer that may only read. Sections with
/// nothing to say are left out.
pub fn build_prompt(input: &PromptInput<'_>) -> String {
    build_prompt_with_access(input, ReviewAccess::ReadOnly)
}

/// As [`build_prompt`], for a reviewer with the given access. `access` changes only a review
/// prompt: under [`ReviewAccess::MayRun`] it says the reviewer may run things, and what it must
/// leave as it found it. A work prompt is the same whatever `access` is.
pub fn build_prompt_with_access(input: &PromptInput<'_>, access: ReviewAccess) -> String {
    build_prompt_with_bases(input, access, input.base_commit)
}

/// [`build_prompt_with_access`] for a phase that started from `phase_base`, which may be another
/// commit than the mission's (`input.base_commit`): a work phase's list of checks then names both,
/// as `$NK_BASE` and `$NK_PHASE_BASE`.
pub fn build_prompt_with_bases(input: &PromptInput<'_>, access: ReviewAccess, phase_base: &str) -> String {
    build_prompt_with_costs(input, access, phase_base, &CostSwitches::default())
}

/// [`build_prompt_with_bases`] under the cost switches: `terse` and `lean_code` add a rule to the standing rules (the
/// second to a work phase only), and `carry_chars` is where an earlier phase's final message is cut. With the
/// defaults the prompt is exactly the one [`build_prompt_with_bases`] gives.
pub fn build_prompt_with_costs(input: &PromptInput<'_>, access: ReviewAccess, phase_base: &str, cost: &CostSwitches) -> String {
    build_prompt_inner(input, access, phase_base, cost, None)
}

/// What a review of a FIX is told, beside everything a review prompt holds.
pub struct LaterInput<'a> {
    /// The blockers that were sent back, in the order they are numbered from 1.
    pub sent_back: &'a [String],
    /// The commit the workspace was at before the fix began: `git diff <fix_base>` shows the fix alone.
    pub fix_base: &'a str,
    /// The open findings already on record in this run, in the run's work.
    pub open_in_work: &'a [String],
    /// The open findings already on record in this run, in code the run did not change.
    pub open_elsewhere: &'a [String],
    /// The warnings of the review that began the send-backs. They are on record as warnings and blocked nothing; a review of a fix gives
    /// none of its own, so without this list they would never be seen again.
    pub warnings: &'a [String],
}

/// The prompt of a review that follows a send-back: the same prompt as [`build_prompt_with_costs`] for a review, except
/// that "How to report" is the review of a fix (the blockers sent back, the fix's own diff, the findings on record) and the verdict
/// it asks for has the shape `{"earlier":[...],"broken_by_fix":[...],"open_in_this_work":[...],"open_elsewhere":[...]}`. A prompt for
/// a work phase is the same whatever `later` is.
pub fn build_later_review_prompt(input: &PromptInput<'_>, access: ReviewAccess, phase_base: &str, cost: &CostSwitches, later: &LaterInput<'_>) -> String {
    build_prompt_inner(input, access, phase_base, cost, Some(later))
}

/// The "How to report" section of a review of a fix.
fn later_report_section(access: ReviewAccess, base_commit: &str, later: &LaterInput<'_>) -> String {
    let mut out = String::from("## How to report\n\n");
    out.push_str(match access {
        ReviewAccess::ReadOnly => "Do not change any file. ",
        ReviewAccess::MayRun => "Leave every tracked file as committed. ",
    });
    out.push_str(
        "This is a review of a FIX, not of the whole work. A review before you sent this work back with the blockers listed below, \
         and the worker has changed the work since. ",
    );
    match (later.fix_base.is_empty(), base_commit.is_empty()) {
        (false, false) => out.push_str(&format!(
            "`git diff {}` shows only what the fix changed; `git diff {base_commit}` shows the whole work.",
            later.fix_base
        )),
        (false, true) => out.push_str(&format!("`git diff {}` shows only what the fix changed.", later.fix_base)),
        (true, false) => out.push_str(&format!("`git diff {base_commit}` shows the whole work.")),
        (true, true) => {}
    }
    out.push_str("\n\n### Blockers that were sent back\n\n");
    for (at, blocker) in later.sent_back.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", at + 1, cut(blocker.trim(), BLOCKER_CUT)));
    }
    out.push_str(
        "\nTwo things block the work, and only these two. (1) An earlier blocker that is not fixed: answer for every number. \
         (2) Something the fix broke: name the file and line the fix changed, and the input or step that shows what now goes wrong.\n\n\
         What you could not run or read because of your own sandbox (for example `git diff` that failed) is not a finding: say it in \
         your text before the JSON, never as an open finding. A finding is about code, and begins with the path of a file of the work.\n\n\
         Anything else you notice does not block, however real it is: a warning of the earlier review, a defect in code the fix did \
         not touch, a missing test. Write it down as an open finding so that it is not lost: under `open_in_this_work` when the code \
         is part of this run's work (it shows in",
    );
    if base_commit.is_empty() {
        out.push_str(" the whole work's diff");
    } else {
        out.push_str(&format!(" `git diff {base_commit}`"));
    }
    out.push_str("), under `open_elsewhere` when it is not. Begin each finding with `path:line`. Those listed below as already on record are not listed again.\n\n");
    if !later.open_in_work.is_empty() || !later.open_elsewhere.is_empty() {
        out.push_str("### Open findings already on record\n\n");
        if !later.open_in_work.is_empty() {
            out.push_str("In this run's work:\n\n");
            for finding in later.open_in_work {
                out.push_str(&format!("- {}\n", cut(finding.trim(), BLOCKER_CUT)));
            }
            out.push('\n');
        }
        if !later.open_elsewhere.is_empty() {
            out.push_str("In code this run did not change:\n\n");
            for finding in later.open_elsewhere {
                out.push_str(&format!("- {}\n", cut(finding.trim(), BLOCKER_CUT)));
            }
            out.push('\n');
        }
    }
    // A warning that an earlier round already wrote down as an open finding is on record in the list above, and is not asked for again.
    let recorded = |warning: &str| later.open_in_work.iter().chain(later.open_elsewhere).any(|f| f.trim() == warning.trim());
    let warnings: Vec<&String> = later.warnings.iter().filter(|w| !recorded(w)).collect();
    if !warnings.is_empty() {
        out.push_str(
            "### Warnings of the first review\n\nThese are on record as warnings, and they block nothing. One that still stands is written down \
             as an open finding too (under `open_in_this_work` or `open_elsewhere`, beginning with `path:line`); one that is fixed is left out.\n\n",
        );
        for warning in warnings {
            out.push_str(&format!("- {}\n", cut(warning.trim(), BLOCKER_CUT)));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "END your final message with one JSON object, and nothing after it:\n\n\
         {{\"earlier\":[{{\"n\":1,\"fixed\":true}},{{\"n\":2,\"fixed\":false,\"why\":\"...\"}}],\"broken_by_fix\":[\"path:line ...\"],\
         \"open_in_this_work\":[\"path:line ...\"],\"open_elsewhere\":[\"path:line ...\"]}}\n\n\
         `earlier` has one entry for each number from 1 to {}, and no other; a `fixed: false` says why. Use an empty list where you have \
         nothing to say. A missing or unreadable verdict fails the phase.\n\n",
        later.sent_back.len()
    ));
    out
}

fn build_prompt_inner(input: &PromptInput<'_>, access: ReviewAccess, phase_base: &str, cost: &CostSwitches, later: Option<&LaterInput<'_>>) -> String {
    let phase = input.phase;
    let mut out = format!("# Mission: {}\n\n", input.mission_title);
    if let Some(persona) = input.persona.map(str::trim).filter(|p| !p.is_empty()) {
        out.push_str(&format!("## Your role\n\n{persona}\n\n"));
    }
    out.push_str(&format!("## Your phase: {}\n\n{}\n\n", phase.id, phase.objective.trim()));
    if !phase.skills.is_empty() {
        out.push_str(&format!("Skills to use: {}\n\n", phase.skills.join(", ")));
    }
    if !input.earlier.is_empty() {
        out.push_str("## What earlier phases did\n\n");
        for (id, text) in input.earlier {
            out.push_str(&format!("### {id}\n\n{}\n\n", cut(text.trim(), cost.carry_chars)));
        }
    }
    if !input.blockers.is_empty() {
        out.push_str("## Review blockers you must fix\n\nA reviewer rejected the work for these reasons:\n\n");
        for blocker in input.blockers {
            out.push_str(&format!("- {}\n", cut(blocker.trim(), BLOCKER_CUT)));
        }
        out.push('\n');
    }
    if let Some(failure) = input.last_failure.map(str::trim).filter(|f| !f.is_empty()) {
        out.push_str(&format!("## What failed last time\n\n{}\n\n", cut(failure, FAILURE_CUT)));
    }
    match phase.kind {
        PhaseKind::Work => {
            out.push_str(&checks_section(phase, input.base_commit, phase_base));
            out.push_str(&baseline_section(phase, input.baseline));
        }
        PhaseKind::Review => {
            out.push_str(&unevidenced_section(input.unevidenced, input.base_commit));
            if access == ReviewAccess::MayRun {
                out.push_str(may_run_section());
            }
            // A review of a fix reports in its own words; the first round's words are below, unchanged.
            if let Some(later) = later {
                out.push_str(&later_report_section(access, input.base_commit, later));
                out.push_str(&review_rules_section(input.review_rules));
                out.push_str(&standing_rules(phase, input.workdir, access, cost));
                return out;
            }
            // The verdict is the end of the reviewer's final message, and nothing else is offered.
            out.push_str("## How to report\n\n");
            out.push_str(match access {
                ReviewAccess::ReadOnly => "Do not change any file. ",
                ReviewAccess::MayRun => "Leave every tracked file as committed. ",
            });
            if !input.base_commit.is_empty() {
                out.push_str(&format!(
                    "The work you are reviewing is committed in this workspace on top of commit {}; \
                     `git diff {}` shows it. ",
                    input.base_commit, input.base_commit
                ));
            }
            out.push_str(
                "\n\nEND your final message with one JSON object, and nothing after it:\n\n\
                 {\"blockers\": [\"each problem that must be fixed before this can ship\"], \
                 \"warnings\": [\"things worth knowing that do not block\"]}\n\n\
                 Use an empty `blockers` list only when you found nothing that must be fixed. \
                 A missing or unreadable verdict fails the phase.\n\n",
            );
            out.push_str(&review_rules_section(input.review_rules));
        }
    }
    out.push_str(&standing_rules(phase, input.workdir, access, cost));
    out
}

/// A reviewer's verdict.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ReviewVerdict {
    /// Problems that must be fixed. Any entry stops the work passing.
    pub blockers: Vec<String>,
    /// Things worth knowing that do not block.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Reads the text of `.nk/review.json`. `Err` says why it cannot be used; `blockers` is
/// required so that an empty object is never read as a pass.
pub fn parse_review_verdict(text: &str) -> Result<ReviewVerdict, String> {
    if text.trim().is_empty() {
        return Err("the verdict file is empty".to_string());
    }
    serde_json::from_str(text).map_err(|e| format!("the verdict is not valid review JSON: {e}"))
}

/// Finds the verdict in a reviewer's final message: the LAST top-level JSON object in the
/// text that has a `blockers` array. It may sit inside a code fence or after prose; other
/// JSON objects and stray braces are skipped. `Err` says why there is no usable verdict,
/// including when the last such object is malformed (an earlier draft is never used then).
pub fn find_verdict_in_text(text: &str) -> Result<ReviewVerdict, String> {
    let mut last: Option<serde_json::Value> = None;
    let mut at = 0;
    while let Some(offset) = text[at..].find('{') {
        let start = at + offset;
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        match stream.next() {
            Some(Ok(value)) => {
                at = start + stream.byte_offset();
                if value.get("blockers").is_some_and(serde_json::Value::is_array) {
                    last = Some(value);
                }
            }
            // Not JSON (a brace in prose): try the next brace.
            _ => at = start + 1,
        }
    }
    match last {
        None => Err("the final message has no JSON object with a \"blockers\" list".to_string()),
        Some(value) => serde_json::from_value(value).map_err(|e| format!("the verdict in the final message is malformed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::CheckSpec;
    use std::process::Command;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn plain_words_stay_bare() {
        assert_eq!(shell_quote_argv(&argv(&["cargo", "test", "-p", "nk-engine", "--all"])), "cargo test -p nk-engine --all");
        assert_eq!(shell_quote_argv(&argv(&["./run.sh", "a/b_c.txt", "x@y:1,2+3%4"])), "./run.sh a/b_c.txt x@y:1,2+3%4");
    }

    #[test]
    fn the_check_from_the_live_runs_keeps_its_one_shell_argument() {
        let check = argv(&["sh", "-c", "test \"$(sh hello.sh)\" = \"hello from nanika\""]);
        assert_eq!(shell_quote_argv(&check), r#"sh -c 'test "$(sh hello.sh)" = "hello from nanika"'"#);
    }

    #[test]
    fn anything_else_is_single_quoted_and_embedded_quotes_are_escaped() {
        assert_eq!(shell_quote_argv(&argv(&["echo", ""])), "echo ''");
        assert_eq!(shell_quote_argv(&argv(&["echo", "a b"])), "echo 'a b'");
        assert_eq!(shell_quote_argv(&argv(&["echo", "it's"])), r"echo 'it'\''s'");
        assert_eq!(shell_quote_argv(&argv(&["echo", "'"])), r"echo ''\'''");
        assert_eq!(shell_quote_argv(&argv(&["echo", "$HOME", "`x`", "a;b", "a|b", "a&&b", "*.rs", "~", "#c", "!x"])),
            "echo '$HOME' '`x`' 'a;b' 'a|b' 'a&&b' '*.rs' '~' '#c' '!x'");
        assert_eq!(shell_quote_argv(&argv(&["echo", "line1\nline2", "tab\there", "日本語"])), "echo 'line1\nline2' 'tab\there' '日本語'");
    }

    #[test]
    fn equals_is_bare_after_the_first_word_but_quoted_in_it() {
        assert_eq!(shell_quote_argv(&argv(&["cargo", "build", "--jobs=4", "KEY=value"])), "cargo build --jobs=4 KEY=value");
        assert_eq!(shell_quote_argv(&argv(&["FOO=bar", "cmd"])), "'FOO=bar' cmd");
    }

    #[test]
    fn an_empty_argv_is_an_empty_string() {
        assert_eq!(shell_quote_argv(&[]), "");
    }

    /// The real proof: hand the quoted text to `sh` and have it print each argument back.
    #[test]
    fn a_real_shell_reads_back_exactly_the_stored_argv() {
        let nasty = [
            "plain",
            "",
            "a b",
            "it's",
            "'",
            "''",
            "\"quoted\"",
            "$(echo no)",
            "`echo no`",
            "$HOME",
            "a;b|c&&d>e<f",
            "*.rs",
            "~",
            "#not-a-comment",
            "back\\slash",
            "tab\tand space",
            "--flag=value",
            "日本語",
            "-n",
        ];
        for word in nasty {
            // `printf '%s\0' <word>` prints the word NUL-terminated, so no word can be mistaken
            // for another; the quoted text is what a worker would paste into `sh`.
            let text = shell_quote_argv(&argv(&["printf", "%s\\0", word]));
            let out = Command::new("sh").arg("-c").arg(&text).output().unwrap();
            assert!(out.status.success(), "{text}");
            assert_eq!(out.stdout, [word.as_bytes(), b"\0"].concat(), "{text}");
        }
    }

    #[test]
    fn the_live_run_check_still_passes_when_pasted_into_sh() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.sh"), "echo 'hello from nanika'\n").unwrap();
        let check = argv(&["sh", "-c", "test \"$(sh hello.sh)\" = \"hello from nanika\""]);
        let text = shell_quote_argv(&check);
        let status = Command::new("sh").arg("-c").arg(&text).current_dir(dir.path()).status().unwrap();
        assert!(status.success(), "{text}");
    }

    #[test]
    fn inline_code_uses_a_longer_fence_than_any_backtick_run_inside() {
        assert_eq!(inline_code("cargo test"), "`cargo test`");
        assert_eq!(inline_code("echo '`x`'"), "`` echo '`x`' ``");
        assert_eq!(inline_code("a ``b`` c"), "``` a ``b`` c ```");
    }

    fn phase_of(kind: PhaseKind, checks: Vec<CheckSpec>) -> PhaseSpec {
        PhaseSpec {
            id: "build".into(),
            kind,
            objective: "make hello".into(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks,
            max_attempts: None,
            timeout_secs: None,
        }
    }

    fn prompt_for(phase: &PhaseSpec) -> String {
        build_prompt(&PromptInput {
            mission_title: "m",
            phase,
            persona: None,
            earlier: &[],
            last_failure: None,
            blockers: &[],
            base_commit: "",
            workdir: Path::new("/work/space one"),
            baseline: &[],
            unevidenced: &[],
            review_rules: None,
        })
    }

    #[test]
    fn the_work_prompt_lists_each_check_as_quoted_shell_text() {
        let checks = vec![
            CheckSpec {
                name: "hello".into(),
                argv: argv(&["sh", "-c", "test \"$(sh hello.sh)\" = \"hello from nanika\""]),
                timeout_secs: 10,
            },
            CheckSpec { name: "tests".into(), argv: argv(&["cargo", "test"]), timeout_secs: 10 },
        ];
        let text = prompt_for(&phase_of(PhaseKind::Work, checks));
        assert!(text.contains(r#"- hello: `sh -c 'test "$(sh hello.sh)" = "hello from nanika"'`"#), "{text}");
        assert!(text.contains("- tests: `cargo test`"), "{text}");
        assert!(!text.contains("sh -c test "), "the unquoted form must not appear: {text}");
    }

    fn one_check() -> Vec<CheckSpec> {
        vec![CheckSpec { name: "tests".into(), argv: argv(&["cargo", "test"]), timeout_secs: 10 }]
    }

    #[test]
    fn a_work_prompt_ends_with_the_standing_rules_naming_the_workspace() {
        let text = prompt_for(&phase_of(PhaseKind::Work, one_check()));
        let (_, rules) = text.split_once("## Standing rules\n\n").expect("a rules section");
        assert!(text.trim_end().ends_with(rules.trim_end()), "the rules come last");
        assert!(rules.contains("- Work inside the workspace folder, `/work/space one`, and change nothing outside it."), "{rules}");
        assert!(rules.contains("Do not commit, push, switch branches, open pull requests or change git config."), "{rules}");
        assert!(rules.contains("The engine records your work itself."), "{rules}");
        assert!(rules.contains("- Run the acceptance checks before you finish"), "{rules}");
        assert!(rules.contains("Nobody can answer questions."), "{rules}");
        assert!(rules.contains("say what and why in your final message instead of asking"), "{rules}");
        assert!(rules.contains("- End with a short summary of what you changed and anything a reviewer should know."), "{rules}");
        assert_eq!(text.matches("## Standing rules").count(), 1, "one section");
        // The foreground rule (about 215 characters) is part of these rules, so the limit is 1150.
        assert!(rules.len() < 1150, "short: {} characters", rules.len());
    }

    #[test]
    fn the_folder_rule_allows_reading_outside_the_workspace_and_forbids_only_changing_things_there() {
        // Missions legitimately point a worker at tools outside the workspace, such as an
        // interpreter in another folder, so the rule must not forbid reading or using them.
        for kind in [PhaseKind::Work, PhaseKind::Review] {
            let text = prompt_for(&phase_of(kind, one_check()));
            assert!(text.contains("change nothing outside it"), "{kind:?}: {text}");
            assert!(!text.contains("Work only inside"), "{kind:?}: {text}");
            assert!(!text.contains("Do not read"), "{kind:?}: {text}");
            assert!(!text.contains("files outside it"), "{kind:?}: {text}");
        }
    }

    #[test]
    fn the_work_rules_leave_out_running_the_checks_when_there_are_none() {
        let text = prompt_for(&phase_of(PhaseKind::Work, vec![]));
        assert!(text.contains("## Standing rules"));
        assert!(!text.contains("Run the acceptance checks"), "{text}");
        assert!(!text.contains("## Acceptance checks"));
    }

    #[test]
    fn a_review_prompt_gets_the_matching_standing_rules() {
        let text = prompt_for(&phase_of(PhaseKind::Review, vec![]));
        let (_, rules) = text.split_once("## Standing rules\n\n").expect("a rules section");
        assert!(text.trim_end().ends_with(rules.trim_end()), "the rules come last");
        assert!(rules.contains("- Work inside the workspace folder, `/work/space one`, and change nothing outside it."), "{rules}");
        assert!(rules.contains("- Change no file and run no command that changes anything"), "{rules}");
        assert!(rules.contains("Do not commit, push, switch branches, open pull requests or change git config."), "{rules}");
        assert!(rules.contains("Nobody can answer questions."), "{rules}");
        assert!(!rules.contains("Run the acceptance checks"), "a reviewer runs no checks: {rules}");
        assert!(!rules.contains("End with a short summary"), "a reviewer ends with its verdict: {rules}");
        assert!(text.contains("END your final message with one JSON object"), "the verdict instruction stays");
    }

    #[test]
    fn a_review_prompt_says_a_changed_file_is_thrown_away_and_the_verdict_with_it() {
        let text = prompt_for(&phase_of(PhaseKind::Review, vec![]));
        assert!(
            text.contains("If you do change a file, the change is thrown away and your verdict is not used."),
            "{text}"
        );
        let work = prompt_for(&phase_of(PhaseKind::Work, one_check()));
        assert!(!work.contains("thrown away"), "that rule is for reviewers only: {work}");
    }

    #[test]
    fn a_review_prompt_makes_the_final_message_the_only_way_to_give_the_verdict() {
        // A reviewer cannot write anywhere, so offering a verdict file only sends it into
        // refused writes. The verdict is the last thing in the final message, full stop.
        let text = prompt_for(&phase_of(PhaseKind::Review, vec![]));
        assert!(text.contains("END your final message with one JSON object, and nothing after it:"), "{text}");
        assert!(text.contains("\"blockers\""), "{text}");
        assert!(text.contains("\"warnings\""), "{text}");
        assert!(text.contains("Do not change any file."), "{text}");
        assert!(text.contains("A missing or unreadable verdict fails the phase."), "{text}");
        for gone in ["review.json", ".nk", "verdict file", "may also write", "the file is used", "except your verdict"] {
            assert!(!text.contains(gone), "a review prompt must not offer a file ({gone:?}): {text}");
        }
    }

    #[test]
    fn the_engine_can_still_read_a_verdict_file_even_though_no_prompt_offers_it() {
        assert_eq!(REVIEW_FILE, ".nk/review.json");
        assert_eq!(parse_review_verdict(r#"{"blockers": ["x"]}"#).unwrap().blockers, ["x"]);
    }

    fn standing(name: &str, passed: bool, tail: &str) -> BaselineCheck {
        BaselineCheck { name: name.into(), passed, output_tail: tail.into() }
    }

    #[test]
    fn a_baseline_section_lists_failing_checks_with_their_output_and_passing_ones_without() {
        let p = phase_of(PhaseKind::Work, one_check());
        let baseline = [standing("tests", false, "1 test failed: parse_empty\n"), standing("lint", true, "ok")];
        let text = build_prompt(&PromptInput {
            mission_title: "m",
            phase: &p,
            persona: None,
            earlier: &[],
            last_failure: None,
            blockers: &[],
            base_commit: "",
            workdir: Path::new("/w"),
            baseline: &baseline,
            unevidenced: &[],
            review_rules: None,
        });
        let (_, section) = text.split_once("## Where the checks stand now\n\n").expect("a baseline section");
        let section = section.split("## Standing rules").next().unwrap();
        assert!(section.contains("Make the failing ones pass and keep the passing ones passing."), "{section}");
        assert!(section.contains("- tests: failing now. Its output ended:\n1 test failed: parse_empty\n"), "{section}");
        assert!(section.contains("- lint: already passing\n"), "{section}");
        assert!(!section.contains("cannot tell you"), "that wording is for all-passing: {section}");
        assert!(!section.contains("ok"), "a passing check's output is not repeated: {section}");
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(at("## Acceptance checks") < at("## Where the checks stand now"));
        assert!(at("## Where the checks stand now") < at("## Standing rules"));
    }

    #[test]
    fn a_baseline_section_where_everything_passes_says_the_checks_cannot_tell_when_to_stop() {
        let p = phase_of(PhaseKind::Work, one_check());
        let baseline = [standing("tests", true, "ok"), standing("lint", true, "ok")];
        let text = build_prompt(&PromptInput {
            mission_title: "m",
            phase: &p,
            persona: None,
            earlier: &[],
            last_failure: None,
            blockers: &[],
            base_commit: "",
            workdir: Path::new("/w"),
            baseline: &baseline,
            unevidenced: &[],
            review_rules: None,
        });
        assert!(text.contains("the checks cannot tell you when you are done"), "{text}");
        assert!(text.contains("Follow the objective, and do not stop just because they pass."), "{text}");
        assert!(!text.contains("keep the passing ones passing"), "{text}");
        assert!(text.contains("- tests: already passing\n- lint: already passing\n"), "{text}");
    }

    #[test]
    fn a_baseline_failure_is_cut_the_way_any_failure_is_cut() {
        let p = phase_of(PhaseKind::Work, one_check());
        let baseline = [standing("tests", false, &"x".repeat(10_000))];
        let text = build_prompt(&PromptInput {
            mission_title: "m",
            phase: &p,
            persona: None,
            earlier: &[],
            last_failure: None,
            blockers: &[],
            base_commit: "",
            workdir: Path::new("/w"),
            baseline: &baseline,
            unevidenced: &[],
            review_rules: None,
        });
        assert!(text.contains("… [cut]"), "long output is cut");
        assert!(text.contains(&"x".repeat(FAILURE_CUT)), "the cut keeps the same length a failure is kept to");
        assert!(!text.contains(&"x".repeat(FAILURE_CUT + 1)));
    }

    #[test]
    fn no_baseline_means_no_baseline_section() {
        let text = prompt_for(&phase_of(PhaseKind::Work, one_check()));
        assert!(!text.contains("Where the checks stand"), "{text}");
    }

    #[test]
    fn a_review_prompt_names_work_accepted_without_evidence_and_says_to_judge_the_change() {
        let p = phase_of(PhaseKind::Review, vec![]);
        let phases = [PhaseId::from("build"), PhaseId::from("docs")];
        let text = build_prompt(&PromptInput {
            mission_title: "m",
            phase: &p,
            persona: None,
            earlier: &[],
            last_failure: None,
            blockers: &[],
            base_commit: "abc123",
            workdir: Path::new("/w"),
            baseline: &[],
            unevidenced: &phases,
            review_rules: None,
        });
        assert!(text.contains("## Work accepted without evidence"), "{text}");
        assert!(text.contains("Every check of `build`, `docs` already passed before any work was done"), "{text}");
        assert!(text.contains("Judge that work from the change itself"), "{text}");
        assert!(text.contains("`git diff abc123` shows it"), "{text}");
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(at("## Work accepted without evidence") < at("## How to report"));
    }

    #[test]
    fn a_review_prompt_with_nothing_unevidenced_has_no_such_section() {
        let text = prompt_for(&phase_of(PhaseKind::Review, vec![]));
        assert!(!text.contains("without evidence"), "{text}");
    }

    fn prompt_with(phase: &PhaseSpec, access: ReviewAccess) -> String {
        build_prompt_with_access(
            &PromptInput {
                mission_title: "m",
                phase,
                persona: None,
                earlier: &[],
                last_failure: None,
                blockers: &[],
                base_commit: "abc123",
                workdir: Path::new("/work/space one"),
                baseline: &[],
                unevidenced: &[],
                review_rules: None,
            },
            access,
        )
    }

    #[test]
    fn a_reviewer_that_may_run_things_is_told_what_it_may_do_and_what_it_must_put_back() {
        let text = prompt_with(&phase_of(PhaseKind::Review, vec![]), ReviewAccess::MayRun);
        let (_, section) = text.split_once("## What you may run\n\n").expect("the new section");
        let section = section.split("## How to report").next().unwrap();
        assert!(section.contains("run the project's tests and other commands"), "{section}");
        assert!(section.contains("make scratch files"), "{section}");
        assert!(section.contains("Leave every tracked file exactly as it is committed"), "{section}");
        assert!(section.contains("put it back before you finish"), "{section}");
        assert!(section.contains("Whatever else you leave behind is thrown away"), "{section}");
        assert!(section.contains("You cannot commit."), "{section}");
        assert!(section.contains("the end of your final message"), "{section}");
        assert!(section.contains("about the work as committed"), "{section}");
        assert!(section.contains("what you ran and what that showed"), "{section}");
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(at("## What you may run") < at("## How to report"));
        assert!(at("## How to report") < at("## Standing rules"));
    }

    /// A writer and a reviewer that may run things are told that git cannot write in the workspace and
    /// how to put a file back; a reviewer that may run nothing is not (it edits nothing).
    #[test]
    fn a_writer_and_a_reviewer_that_may_run_things_are_told_git_cannot_write_and_how_to_put_a_file_back() {
        let line = "git cannot write here (add, stash, restore, checkout -- <file>); to put a file back use `git show HEAD:<file> > <file>`, or `git diff HEAD -- <file> | git apply -R` (which also brings back an executable bit).";
        assert_eq!(GIT_CANNOT_WRITE_RULE, line);
        let writer = prompt_for(&phase_of(PhaseKind::Work, one_check()));
        let (_, rules) = writer.split_once("## Standing rules\n\n").expect("a rules section");
        assert!(rules.contains(&format!("- {line}\n")), "{rules}");
        let may_run = prompt_with(&phase_of(PhaseKind::Review, vec![]), ReviewAccess::MayRun);
        let (_, rules) = may_run.split_once("## Standing rules\n\n").expect("a rules section");
        assert!(rules.contains(&format!("- {line}\n")), "{rules}");
        let read_only = prompt_with(&phase_of(PhaseKind::Review, vec![]), ReviewAccess::ReadOnly);
        assert!(!read_only.contains("git cannot write here"), "{read_only}");
    }

    #[test]
    fn a_reviewer_that_may_run_things_is_not_also_told_to_run_nothing() {
        let text = prompt_with(&phase_of(PhaseKind::Review, vec![]), ReviewAccess::MayRun);
        for gone in ["run no command", "Change no file", "Do not change any file", "read-only commands"] {
            assert!(!text.contains(gone), "{gone:?} contradicts the new paragraph: {text}");
        }
        let (_, rules) = text.split_once("## Standing rules\n\n").expect("a rules section");
        assert!(rules.contains("Leave every tracked file exactly as committed"), "{rules}");
        assert!(rules.contains("Do not commit, push, switch branches, open pull requests or change git config."), "{rules}");
        assert!(text.contains("END your final message with one JSON object"), "the verdict instruction stays");
        for gone in ["review.json", "verdict file"] {
            assert!(!text.contains(gone), "no verdict file is offered ({gone:?}): {text}");
        }
    }

    /// A worker that runs builds and checks is told once to run them in the foreground and never to sleep on a background
    /// command; a reviewer that runs nothing is not told.
    #[test]
    fn the_foreground_rule_is_said_once_to_a_writer_and_to_a_reviewer_that_may_run_things_and_not_to_one_that_may_not() {
        let want = "Run builds, tests and checks in the foreground with a timeout; never start a command in the background and then sleep to wait for it, and to wait for a file or a condition use one command that loops with a timeout.";
        assert_eq!(FOREGROUND_RULE, want);
        for (name, text) in [
            ("a writer", prompt_for(&phase_of(PhaseKind::Work, one_check()))),
            ("a writer with no checks", prompt_for(&phase_of(PhaseKind::Work, vec![]))),
            ("a reviewer that may run things", prompt_with(&phase_of(PhaseKind::Review, vec![]), ReviewAccess::MayRun)),
        ] {
            assert_eq!(text.matches(want).count(), 1, "{name}: said once: {text}");
            let (_, rules) = text.split_once("## Standing rules\n\n").expect("a rules section");
            assert!(rules.contains(&format!("- {want}\n")), "{name}: it is one of the standing rules: {rules}");
        }
        let read_only = prompt_with(&phase_of(PhaseKind::Review, vec![]), ReviewAccess::ReadOnly);
        assert!(!read_only.contains("in the foreground"), "a reviewer that runs nothing has nothing to wait for: {read_only}");
        // The retry prompt builds the same rules once more, still once.
        let phase = phase_of(PhaseKind::Work, one_check());
        let retry = build_retry_prompt(
            &PromptInput {
                mission_title: "m",
                phase: &phase,
                persona: None,
                earlier: &[],
                last_failure: None,
                blockers: &[],
                base_commit: "abc123",
                workdir: Path::new("/work/space one"),
                baseline: &[],
                unevidenced: &[],
                review_rules: None,
            },
            ReviewAccess::ReadOnly,
            "abc123",
            &CostSwitches::default(),
            "the check failed",
        );
        assert_eq!(retry.matches(want).count(), 1, "{retry}");
    }

    #[test]
    fn only_a_review_under_may_run_gets_the_new_paragraph_and_the_read_only_prompt_is_unchanged() {
        let review = phase_of(PhaseKind::Review, vec![]);
        let read_only = prompt_with(&review, ReviewAccess::ReadOnly);
        assert!(!read_only.contains("What you may run"), "{read_only}");
        let plain = build_prompt(&PromptInput {
            mission_title: "m",
            phase: &review,
            persona: None,
            earlier: &[],
            last_failure: None,
            blockers: &[],
            base_commit: "abc123",
            workdir: Path::new("/work/space one"),
            baseline: &[],
            unevidenced: &[],
            review_rules: None,
        });
        assert_eq!(read_only, plain, "build_prompt is the read-only prompt");

        let work = phase_of(PhaseKind::Work, one_check());
        assert_eq!(prompt_with(&work, ReviewAccess::ReadOnly), prompt_with(&work, ReviewAccess::MayRun));
        assert!(!prompt_with(&work, ReviewAccess::MayRun).contains("What you may run"));
    }
}

#[cfg(test)]
mod review_md_tests {
    use super::*;
    use std::process::Command;

    fn review_phase() -> PhaseSpec {
        PhaseSpec {
            id: "review".into(),
            kind: PhaseKind::Review,
            objective: "judge the work".into(),
            persona: None,
            skills: vec![],
            depends: vec!["build".into()],
            runtime: None,
            tier: None,
            checks: vec![],
            max_attempts: None,
            timeout_secs: None,
        }
    }

    fn work_phase() -> PhaseSpec {
        PhaseSpec { id: "build".into(), kind: PhaseKind::Work, depends: vec![], ..review_phase() }
    }

    fn input<'a>(phase: &'a PhaseSpec, rules: Option<&'a str>) -> PromptInput<'a> {
        PromptInput {
            mission_title: "m",
            phase,
            persona: None,
            earlier: &[],
            last_failure: None,
            blockers: &[],
            base_commit: "abc123",
            workdir: Path::new("/work/space"),
            baseline: &[],
            unevidenced: &[],
            review_rules: rules,
        }
    }

    const HEADING: &str = "## This repository's review rules (REVIEW.md)";

    fn later() -> LaterInput<'static> {
        LaterInput { sent_back: &[], fix_base: "def456", open_in_work: &[], open_elsewhere: &[], warnings: &[] }
    }

    #[test]
    fn review_prompt_carries_review_md_section() {
        let phase = review_phase();
        let text = build_prompt(&input(&phase, Some("Look hard at migrations.")));
        let at = text.find(HEADING).expect("heading");
        assert!(text.contains("Look hard at migrations."), "{text}");
        assert!(text.contains("a blocker is still only a real defect"), "{text}");
        let standing = text.find("## Standing rules").expect("standing rules");
        assert!(at < standing, "{text}");
    }

    #[test]
    fn review_prompt_without_review_md_is_unchanged() {
        let phase = review_phase();
        let none = build_prompt(&input(&phase, None));
        let empty = build_prompt(&input(&phase, Some("  \n")));
        assert_eq!(none, empty);
        assert!(!none.contains("REVIEW.md"), "{none}");
    }

    #[test]
    fn review_md_is_cut_at_the_cap() {
        let phase = review_phase();
        let long = "x".repeat(7000);
        let text = build_prompt(&input(&phase, Some(&long)));
        assert!(text.contains(&format!("{}… [cut]", "x".repeat(REVIEW_RULES_CUT))), "no cut mark");
        assert!(!text.contains(&"x".repeat(REVIEW_RULES_CUT + 1)));
    }

    #[test]
    fn later_review_prompt_carries_review_md_section() {
        let phase = review_phase();
        let cost = CostSwitches::default();
        let text = build_later_review_prompt(&input(&phase, Some("Check the schema.")), ReviewAccess::ReadOnly, "abc123", &cost, &later());
        let at = text.find(HEADING).expect("heading");
        assert!(text.contains("Check the schema."), "{text}");
        assert!(at < text.find("## Standing rules").expect("standing rules"), "{text}");
        let without = build_later_review_prompt(&input(&phase, None), ReviewAccess::ReadOnly, "abc123", &cost, &later());
        assert!(!without.contains("REVIEW.md"), "{without}");
    }

    #[test]
    fn work_prompt_never_carries_review_md() {
        let phase = work_phase();
        let text = build_prompt(&input(&phase, Some("Look hard at migrations.")));
        assert!(!text.contains("REVIEW.md") && !text.contains("Look hard"), "{text}");
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(status.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&status.stderr));
    }

    #[test]
    fn review_md_is_read_from_the_base_commit_not_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        git(d, &["init", "-q"]);
        std::fs::write(d.join("REVIEW.md"), "rules A").unwrap();
        git(d, &["add", "REVIEW.md"]);
        git(d, &["commit", "-q", "-m", "base"]);
        let base = crate::head::git(d, &["rev-parse", "HEAD"]).expect("git").1;
        std::fs::write(d.join("REVIEW.md"), "rules B").unwrap();
        git(d, &["commit", "-q", "-am", "work"]);
        std::fs::write(d.join("REVIEW.md"), "rules C").unwrap();
        assert_eq!(crate::head::review_rules_at(d, &base).as_deref(), Some("rules A"));
        assert_eq!(crate::head::review_rules_at(d, ""), None);
    }

    #[test]
    fn review_md_ignores_replace_refs() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        git(d, &["init", "-q"]);
        std::fs::write(d.join("REVIEW.md"), "rules A").unwrap();
        git(d, &["add", "REVIEW.md"]);
        git(d, &["commit", "-q", "-m", "base"]);
        let base = crate::head::git(d, &["rev-parse", "HEAD"]).expect("git").1;
        let blob_a = crate::head::git(d, &["rev-parse", &format!("{base}:REVIEW.md")]).expect("git").1;
        std::fs::write(d.join("other.txt"), "rules B").unwrap();
        let blob_b = crate::head::git(d, &["hash-object", "-w", "other.txt"]).expect("git").1;
        assert_ne!(blob_a, blob_b);
        git(d, &["replace", &blob_a, &blob_b]);
        assert_eq!(crate::head::review_rules_at(d, &base).as_deref(), Some("rules A"));
    }

    #[test]
    fn review_md_git_failure_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        git(d, &["init", "-q"]);
        std::fs::write(d.join("REVIEW.md"), "rules A").unwrap();
        git(d, &["add", "REVIEW.md"]);
        git(d, &["commit", "-q", "-m", "base"]);
        // A base commit that does not exist.
        assert_eq!(crate::head::review_rules_at(d, "0123456789abcdef0123456789abcdef01234567"), None);
        // A folder that is not a git repository.
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(crate::head::review_rules_at(plain.path(), "abc1234"), None);
    }

    #[test]
    fn review_md_binary_or_non_utf8_gives_no_rules() {
        for bytes in [&[0x89u8, 0x50, 0x4e, 0x47, 0x00, 0xff, 0xfe][..], &[0xffu8, 0xfe, b'a'][..]] {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            git(d, &["init", "-q"]);
            std::fs::write(d.join("REVIEW.md"), bytes).unwrap();
            git(d, &["add", "REVIEW.md"]);
            git(d, &["commit", "-q", "-m", "base"]);
            let base = crate::head::git(d, &["rev-parse", "HEAD"]).expect("git").1;
            assert_eq!(crate::head::review_rules_at(d, &base), None);
        }
    }
}
