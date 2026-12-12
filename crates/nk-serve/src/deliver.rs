//! What can be done with an accepted run's change, found with `nk-deliver`, and the words
//! said about it. Nothing here talks to Nanika.
//!
//! The choices are `merge`, `pull request`, `patch` and `leave it`. A choice that cannot
//! work now is left out, with one line saying why, so nobody is offered a button that fails.
//! Delivering never changes a run's result: a refusal or a failure becomes a message and the
//! branch stays.
//!
//! Every message here is [`Clean`] text. What a failed program said (a refused push, `gh` output)
//! is cleaned whole and only then cut, and an address printed by `gh` has a secret in its query
//! masked wherever it is shown or recorded.

use crate::state::DeliveryWords;
use nk_core::FaultKind;
use nk_core::env::{Clean, clean};
use nk_core::cleaned;
use nk_nika::DeliveryHow;
use nk_nika::words;
use nk_deliver::{Checkout, Delivered, Delivery, DryRun, FileLines, FileStat, MergeStyle, Mode, Settings, plan};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// One way to deliver a change, or to decline to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Choice {
    /// One commit on the base branch.
    Merge,
    /// Push the branch under a readable name and open a pull request with `gh`.
    PullRequest,
    /// A patch file kept in the run's folder.
    Patch,
    /// Keep the work on its branch and do nothing else.
    Leave,
}

impl Choice {
    /// The words on the button.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Choice::Merge => "merge",
            Choice::PullRequest => "pull request",
            Choice::Patch => "patch",
            Choice::Leave => "leave it",
        }
    }

    /// The choice an answer names, if it is one of the `offered` ones. Capitals and
    /// surrounding spaces do not matter.
    pub(crate) fn from_answer(answer: &str, offered: &[Choice]) -> Option<Choice> {
        let answer = answer.trim();
        offered.iter().copied().find(|choice| choice.label().eq_ignore_ascii_case(answer))
    }

    /// How `nk-deliver` is asked to do it. `run_dir` is where a patch is kept.
    fn mode(self, run_dir: &Path) -> Option<Mode> {
        match self {
            Choice::Merge => Some(Mode::Merge { style: MergeStyle::Squash, target: None }),
            Choice::PullRequest => Some(Mode::PullRequest { target: None, remote: None }),
            Choice::Patch => Some(Mode::Patch { out: run_dir.to_path_buf() }),
            Choice::Leave => None,
        }
    }
}

/// What the change is, the same whichever way it is delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Facts {
    pub branch: String,
    pub commits: usize,
    /// Each file of the change, with its lines and whether it is text.
    pub files: Vec<FileStat>,
}

impl Facts {
    /// Lines added over every file.
    pub(crate) fn insertions(&self) -> u32 {
        self.files.iter().map(|f| f.insertions).sum()
    }

    /// Lines removed over every file.
    pub(crate) fn deletions(&self) -> u32 {
        self.files.iter().map(|f| f.deletions).sum()
    }
}

/// The choices that can work now and the ones that cannot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Offer {
    /// `None` when no way of delivering could even read the run.
    pub facts: Option<Facts>,
    /// Each choice that would work, with what it would do, in the order they are shown.
    pub available: Vec<(Choice, String)>,
    /// Each choice that would not work, with one line saying why.
    pub left_out: Vec<(Choice, String)>,
    /// Things worth a look that do not stop a delivery.
    pub notes: Vec<String>,
    /// How the run ended, in words, when it did not end accepted (the loop only asks about accepted
    /// runs, so this is for a delivery that was insisted on). `None` for an accepted run.
    pub not_accepted: Option<String>,
    /// The branch a merge would land in, when a merge can be done (the label of its button says it).
    pub target: Option<String>,
    /// The lines the change added and removed, file by file, when the whole change is ten lines or fewer of text.
    pub lines: Option<Vec<FileLines>>,
}

/// The change is shown line by line when it is this many lines (added and removed together) or fewer.
const MOST_LINES_SHOWN: u32 = 10;

impl Offer {
    /// The buttons: every choice that works, then `leave it`.
    pub(crate) fn buttons(&self) -> Vec<Choice> {
        let mut buttons: Vec<Choice> = self.available.iter().map(|(choice, _)| *choice).collect();
        buttons.push(Choice::Leave);
        buttons
    }
}

/// Looks at the run's log and the repository and says what each way of delivering would do
/// now, or why it cannot. Changes nothing a person would notice.
pub(crate) fn assess(log: &Path, settings: &Settings) -> Offer {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    assess_at(log, settings, home.as_deref())
}

/// [`assess`] with the person's home folder given (`None` when it is not known): a folder under it
/// is written from `~` in what a way would do.
pub(crate) fn assess_at(log: &Path, settings: &Settings, home: Option<&Path>) -> Offer {
    let run_dir = log.parent().unwrap_or_else(|| Path::new("."));
    let mut offer = Offer::default();
    for choice in [Choice::Merge, Choice::PullRequest, Choice::Patch] {
        let Some(mode) = choice.mode(run_dir) else { continue };
        let delivery = match plan(log, mode, settings) {
            Ok(delivery) => delivery,
            Err(fault) => {
                offer.left_out.push((choice, short_reason(&one_line(&fault.message).into_string())));
                continue;
            }
        };
        if offer.facts.is_none() {
            offer.facts = Some(Facts { branch: delivery.branch.clone(), commits: delivery.commits.len(), files: delivery.files.clone() });
            offer.not_accepted = delivery.not_accepted();
            // One more read of git, only for a change small enough to be shown; a read that fails shows no lines and nothing else.
            offer.lines = delivery.changed_lines(MOST_LINES_SHOWN).ok().flatten();
            // How the run ended is said first, as its own sentence, not again among the notes.
            offer.notes = delivery.warnings.iter().filter(|w| !w.starts_with(NOT_ACCEPTED_WARNING)).cloned().collect();
        }
        if choice == Choice::PullRequest && !gh_found(&settings.gh) {
            offer.left_out.push((choice, "gh was not found".to_string()));
            continue;
        }
        let dry = delivery.dry_run();
        match &dry.refusal {
            Some(why) => offer.left_out.push((choice, short_reason(&one_line(why).into_string()))),
            None => {
                if choice == Choice::Merge {
                    offer.target = delivery.target.as_ref().map(|t| t.branch.clone());
                }
                offer.available.push((choice, describe(choice, &delivery, &dry, home)));
            }
        }
    }
    offer
}

/// How `nk-deliver`'s warning about a run that did not end accepted begins.
const NOT_ACCEPTED_WARNING: &str = "the run was not accepted (";

/// What the engine writes when the repository has no remote to push to, said shorter.
const NO_REMOTE_LONG: &str = "this repository has no remote to push a pull request branch to";

/// A reason a way cannot be done, shorter where the engine's own words are long. A reason that
/// comes from a fault or from git is kept as it is.
fn short_reason(why: &str) -> String {
    if why == NO_REMOTE_LONG { "this repository has no remote".to_string() } else { why.to_string() }
}

/// What the `leave it` button does.
const LEAVE_WHAT: &str = "nothing is merged; the work stays on its branch.";

/// What a choice would do, in one sentence that follows the button's word and a colon.
///
/// A merge is always `one commit on {target}` (or `its N commits become one commit on {target}`)
/// and always says that nothing is pushed. Where the target is checked out in a folder that is
/// clean, the folder is named. A target no folder has checked out says so. A target whose folder
/// has uncommitted work is never offered (the merge is refused first), but its sentence is still
/// true: the merge waits until that folder is clean.
fn describe(choice: Choice, delivery: &Delivery, dry: &DryRun, home: Option<&Path>) -> String {
    let target = delivery.target.as_ref().map_or("the base branch", |t| t.branch.as_str());
    match choice {
        Choice::Merge => {
            let commits = delivery.commits.len();
            let how = if commits > 1 { format!("its {commits} commits become one commit on {target}") } else { format!("one commit on {target}") };
            match delivery.target.as_ref().map(|t| &t.checkout) {
                Some(Checkout::Clean { path }) => format!("{how}, in {}. Nothing is pushed.", from_home(path, home)),
                Some(Checkout::Dirty { path, .. }) => {
                    format!("{how}, in {}, once it has no uncommitted changes. Nothing is pushed.", from_home(path, home))
                }
                _ => format!("{how} (no folder has it checked out). Nothing is pushed."),
            }
        }
        Choice::PullRequest => {
            let remote = delivery.remote.as_deref().unwrap_or("origin");
            let pushed = pushed_name(dry).unwrap_or_else(|| delivery.branch.clone());
            format!("pushes {pushed} to {remote} and opens a pull request against {target}.")
        }
        Choice::Patch => "a patch file in the run's folder. The repository stays as it is.".to_string(),
        Choice::Leave => LEAVE_WHAT.to_string(),
    }
}

/// The name a pull request's branch would be pushed under, read from the dry run's push step.
fn pushed_name(dry: &DryRun) -> Option<String> {
    let push = dry.steps.iter().find(|s| s.argv.get(1).is_some_and(|a| a == "push"))?;
    let spec = push.argv.get(3)?;
    spec.split_once(":refs/heads/").map(|(_, name)| name.to_string())
}

/// `1 file`, `2 files`.
fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("{n} {word}") } else { format!("{n} {word}s") }
}

/// The first line of `text`, cut short, so a reason fits in a list. The text is cleaned before it
/// is cut: a reason that quotes what a program printed cannot leave a piece of a secret at the cut.
fn one_line(text: &str) -> Clean {
    clean(text).first_line().clip(240)
}

/// Whether the `gh` program starts, within five seconds.
pub(crate) fn gh_found(gh: &Path) -> bool {
    let Ok(mut child) = Command::new(gh).arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

// ------------------------------------------------------------------ doing it

/// What to tell Nanika about a delivery that happened, for `nika run delivered`. The branch is
/// exact; the address of a pull request is words (cleaned text), because a program printed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub how: DeliveryHow,
    pub target: Option<String>,
    pub address: Option<Clean>,
}

/// What came of carrying a choice out: the line to say, and what to record when something
/// was delivered. A refusal or a failure has no record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Done {
    pub line: Clean,
    pub record: Option<Record>,
    /// What came of it, for the answer record.
    pub came: Came,
}

/// What came of carrying a choice out, as the answer record keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Came {
    /// Merged: the commit made on the target.
    Merged { commit: Option<String> },
    /// A pull request was opened: its address.
    PullRequest { address: Option<Clean> },
    /// A patch file was written.
    Patch { path: Option<std::path::PathBuf> },
    /// Left on its branch, as asked.
    Left,
    /// Refused or failed: why, in one line.
    Failed { why: Clean },
}

/// Carries `choice` out: looks at the repository again (time has passed since the question
/// was asked), delivers, and says what happened. Never fails: a refusal and a failure both
/// become a line that says why and how to deliver by hand.
pub(crate) fn carry_out(log: &Path, choice: Choice, run: &str, branch: &str, settings: &Settings) -> Done {
    let run_dir = log.parent().unwrap_or_else(|| Path::new("."));
    let Some(mode) = choice.mode(run_dir) else { return Done { line: left_text(run, branch), record: None, came: Came::Left } };
    match plan(log, mode, settings).and_then(|delivery| delivery.apply()) {
        Ok(delivered) => Done { line: delivered_text(&delivered), record: Some(record_of(&delivered)), came: came_of(&delivered) },
        Err(fault) if fault.kind == FaultKind::Invalid => Done { line: refused_text(&fault.message, run, branch), record: None, came: Came::Failed { why: one_line(&fault.message) } },
        Err(fault) => Done { line: failed_text(&fault.message, run, branch), record: None, came: Came::Failed { why: one_line(&fault.message) } },
    }
}

/// What a delivery that happened came to, for the answer record: the commit of a merge, the address of a pull request, the
/// path of a patch.
fn came_of(delivered: &Delivered) -> Came {
    match delivered.mode.as_str() {
        "patch" => Came::Patch { path: delivered.patch.clone() },
        "pull_request" => Came::PullRequest { address: delivered.pull_request.as_deref().map(clean) },
        _ => Came::Merged { commit: delivered.commit.clone() },
    }
}

/// What `nika run delivered` is told about a delivery.
fn record_of(delivered: &Delivered) -> Record {
    match delivered.mode.as_str() {
        "patch" => Record { how: DeliveryHow::Patch, target: delivered.target.clone(), address: None },
        "pull_request" => Record { how: DeliveryHow::PullRequest, target: delivered.target.clone(), address: delivered.pull_request.as_deref().map(clean) },
        _ => Record { how: DeliveryHow::Merge, target: delivered.target.clone(), address: None },
    }
}

// --------------------------------------------------------------------- words

/// How to deliver by hand, said whenever the loop did not.
pub(crate) fn by_hand_text(run: &str) -> Clean {
    cleaned!("To deliver it yourself: nk deliver {run} --merge (or --pr, or --patch). Add --dry-run to see what it would do first.")
}

/// The card that puts the choices to a person: what the run did, then what is worth a look, then one
/// line for each way that works (beginning with the button's word and a colon), then one line for
/// each way that cannot be done, who may answer, and the branch. `answerers` are the usernames who
/// may answer.
pub(crate) fn offer_text(offer: &Offer, answerers: &[String]) -> Clean {
    words::clipped(&card_lines(offer, answerers, true).join("\n"), 9_000)
}

/// The lines of the card (see [`offer_text`]); without `with_ways` the lines of the ways that work, and of `leave it`, are left out: a
/// client that draws the choices has them on its buttons.
fn card_lines(offer: &Offer, answerers: &[String], with_ways: bool) -> Vec<String> {
    let mut lines = vec![what_the_run_did(offer)];
    for note in offer.notes.iter().take(3) {
        lines.push(as_sentence(one_line(note).as_ref()));
    }
    if with_ways {
        for (choice, what) in &offer.available {
            lines.push(format!("{}: {what}", choice.label()));
        }
        lines.push(format!("{}: {LEAVE_WHAT}", Choice::Leave.label()));
    }
    for (choice, why) in &offer.left_out {
        lines.push(format!("No {}: {}", choice.label(), with_full_stop(one_line(why).as_ref())));
    }
    lines.push(format!("Nothing is merged until {} answers.", names(answerers)));
    if let Some(facts) = &offer.facts {
        lines.push(format!("Branch {}", facts.branch));
    }
    lines
}

/// What the delivery question says beyond its words, for the loop to keep with the entry: the branch a merge lands in, what each button
/// does (the card's sentence for each way that works, then `leave it`'s) and the summary.
pub(crate) fn words_of(offer: &Offer, answerers: &[String]) -> DeliveryWords {
    // The card's sentence follows its way's word ("merge: one commit ..."); beside a button it stands alone, so it begins with a capital.
    let mut does: Vec<String> = offer.available.iter().map(|(_, what)| as_sentence(what)).collect();
    does.push(LEAVE_DOES.to_string());
    DeliveryWords { target: offer.target.clone().unwrap_or_default(), does, summary: summary_text(offer, answerers).to_string() }
}

/// What a button of `leave it` says it does.
const LEAVE_DOES: &str = "Nothing is merged; the work stays on its branch.";

/// The most files the summary lists before it says how many more there are.
const FILES_LISTED: usize = 5;
/// The longest line of a change the summary quotes, in characters.
const LINE_SHOWN_MAX: usize = 200;

/// What a client that draws the choices shows in place of the card's text: the card's lines without the ways, then the change itself as
/// Markdown a client draws as blocks: a list with a line for each file (five at most, then "N more files"), and, when the whole change is ten lines or
/// fewer of text, the lines themselves in a fence marked `diff`.
pub(crate) fn summary_text(offer: &Offer, answerers: &[String]) -> Clean {
    let mut text = card_lines(offer, answerers, false).join("\n");
    if let Some(facts) = offer.facts.as_ref().filter(|f| !f.files.is_empty()) {
        text.push_str("\n\n");
        text.push_str(&file_list(&facts.files));
        if let Some(lines) = offer.lines.as_ref().filter(|l| !l.is_empty()) {
            text.push_str("\n\n");
            text.push_str(&diff_fence(lines));
        }
    }
    words::clipped(&text, 9_000)
}

/// A list with a line for each file, `` - `path` +N -M `` (or `not text`), and for the files past the fifth one last line, `- N more files`.
fn file_list(files: &[FileStat]) -> String {
    let mut lines: Vec<String> = files
        .iter()
        .take(FILES_LISTED)
        .map(|file| {
            // A path with a backtick in it cannot be set in a code span; it is written as it is.
            let path = if file.path.contains('`') { file.path.clone() } else { format!("`{}`", file.path) };
            if file.not_text { format!("- {path} not text") } else { format!("- {path} +{} -{}", file.insertions, file.deletions) }
        })
        .collect();
    if files.len() > FILES_LISTED {
        lines.push(format!("- {}", plural(files.len() - FILES_LISTED, "more file")));
    }
    lines.join("\n")
}

/// The lines of the change in a fence marked `diff`: each file's path, then its added and removed lines. The fence is longer than any run of
/// backticks in what it holds, so that a line of the change cannot end it.
fn diff_fence(files: &[FileLines]) -> String {
    let mut body: Vec<String> = Vec::new();
    for file in files {
        body.push(one_line_of(&file.path));
        body.extend(file.lines.iter().map(|line| one_line_of(line)));
    }
    let longest = body.iter().flat_map(|line| line.split(|c| c != '`').map(str::len)).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}diff\n{}\n{fence}", body.join("\n"))
}

/// A line of the change as one line, cut to what the summary quotes.
fn one_line_of(line: &str) -> String {
    let single = line.replace(['\n', '\r'], " ");
    if single.chars().count() <= LINE_SHOWN_MAX {
        return single;
    }
    let mut cut: String = single.chars().take(LINE_SHOWN_MAX - 1).collect();
    cut.push('…');
    cut
}

/// The first line of the card: what the run did, made from the change by rule. A run that was not
/// accepted starts with that, in the words the warning has.
fn what_the_run_did(offer: &Offer) -> String {
    let change = offer.facts.as_ref().filter(|f| !f.files.is_empty()).map(change_words);
    let mut text = String::new();
    if let Some(why) = &offer.not_accepted {
        text.push_str(&format!("The run was not accepted ({}). ", one_line(why)));
    }
    match (change, offer.not_accepted.is_some()) {
        (Some((sentence, _)), true) => text.push_str(&format!("{sentence}.")),
        // A sentence with a colon in it gets the acceptance as a sentence of its own.
        (Some((sentence, true)), false) => text.push_str(&format!("{sentence}. It was accepted.")),
        (Some((sentence, false)), false) => text.push_str(&format!("{sentence} and was accepted.")),
        (None, _) => text.push_str("The run left a change."),
    }
    text
}

/// What the run did to its files, without the full stop, and whether the sentence has a colon.
fn change_words(facts: &Facts) -> (String, bool) {
    let (added, removed) = (facts.insertions(), facts.deletions());
    let counts = format!("{} added, {removed} removed", plural(added as usize, "line"));
    match facts.files.as_slice() {
        [one] if one.not_text => (format!("The run changed {} (not text)", one.path), false),
        [one] if added > 0 && removed == 0 => (format!("The run added {} to {}", plural(added as usize, "line"), one.path), false),
        [one] if removed > 0 && added == 0 => (format!("The run removed {} from {}", plural(removed as usize, "line"), one.path), false),
        [one] if added == 0 && removed == 0 => (format!("The run changed {}", one.path), false),
        [one] => (format!("The run changed {}: {counts}", one.path), true),
        [a, b] => (format!("The run changed {} and {}: {counts}", a.path, b.path), true),
        [a, b, c] => (format!("The run changed {}, {} and {}: {counts}", a.path, b.path, c.path), true),
        many => (format!("The run changed {}: {counts}", plural(many.len(), "file")), true),
    }
}

/// `text` as a sentence: a capital first letter and a full stop.
fn as_sentence(text: &str) -> String {
    let mut chars = text.trim().chars();
    let sentence = match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    };
    with_full_stop(&sentence)
}

/// `text` ending in a full stop (it is left as it is when it ends in one, or in `!` or `?`).
fn with_full_stop(text: &str) -> String {
    let text = text.trim_end();
    if text.ends_with(['.', '!', '?']) { text.to_string() } else { format!("{text}.") }
}

/// The line that tells the thread what the task waits for. The question itself is a card in the
/// thread and carries the words; this is the one line in the thread itself.
pub(crate) fn waiting_text(answerers: &[String]) -> Clean {
    cleaned!("Waiting for {} to say how this change is delivered.", names(answerers))
}

/// `path` written from `~` when it is under `home`. `home` is the person's home folder, `None` when
/// it is not known. A folder that only starts with the same letters is not under it, and an empty
/// home or the root is no home.
pub(crate) fn from_home(path: &Path, home: Option<&Path>) -> String {
    let Some(home) = home.filter(|h| h.parent().is_some()) else { return path.display().to_string() };
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// `@joan, @ana`, or `my owner` when there are no names.
fn names(usernames: &[String]) -> String {
    if usernames.is_empty() {
        "my owner".to_string()
    } else {
        usernames.iter().map(|n| format!("@{}", n.trim_start_matches('@'))).collect::<Vec<_>>().join(", ")
    }
}

/// Said when no way of delivering works, so no question is asked.
pub(crate) fn nothing_to_offer_text(offer: &Offer, run: &str) -> Clean {
    let mut text = match &offer.facts {
        Some(f) => format!("I could not offer to deliver the change on branch {}; none of the ways works now:", f.branch),
        None => "I could not offer to deliver the change; none of the ways works now:".to_string(),
    };
    for (choice, why) in &offer.left_out {
        text.push_str(&format!("\n- {}: {why}", choice.label()));
    }
    text.push_str(&format!("\n{}", by_hand_text(run)));
    words::clipped(&text, 3_000)
}

/// Said to someone who answered the question but may not.
pub(crate) fn answer_not_allowed_text(who: &str, answerers: &[String]) -> Clean {
    cleaned!("{who} answered, but only {} may answer, so I did not use that answer. I am asking again.", names(answerers))
}

/// Said when the answer is not one of the buttons.
pub(crate) fn answer_not_understood_text(answer: &str) -> Clean {
    cleaned!("I did not understand \"{}\", so I did nothing with it. I am asking again.", words::clipped(answer, 100))
}

/// Said when somebody picks `leave it`.
pub(crate) fn left_text(run: &str, branch: &str) -> Clean {
    cleaned!("Left the change on branch {branch}, as asked. Nothing was merged, pushed or written. {}", by_hand_text(run))
}

/// Said when the question was closed and nobody answered it.
pub(crate) fn closed_unanswered_text(run: &str, branch: &str) -> Clean {
    cleaned!("The delivery question was closed without an answer, so the change stays on branch {branch}. {}", by_hand_text(run))
}

/// Said when the delivery question has waited longer than the loop is set to wait.
pub(crate) fn expired_text(run: &str, branch: &str, hours: u64) -> Clean {
    let waited = if hours == 0 { "too long".to_string() } else if hours == 1 { "an hour".to_string() } else { format!("{hours} hours") };
    cleaned!("Nobody answered the delivery question in {waited}, so I took it back. The change stays on branch {branch}. {}", by_hand_text(run))
}

/// Said when a delivery was refused: nothing was changed.
pub(crate) fn refused_text(reason: &str, run: &str, branch: &str) -> Clean {
    cleaned!("I did not deliver it: {}. The change is still on branch {branch}. {}", one_line(reason), by_hand_text(run))
}

/// Said when a delivery went wrong part-way or could not run.
pub(crate) fn failed_text(reason: &str, run: &str, branch: &str) -> Clean {
    cleaned!(
        "Delivering failed: {}. The change is still on branch {branch}; look at the repository before trying again. {}",
        words::clipped(reason.trim(), 600),
        by_hand_text(run)
    )
}

/// Said when a delivery worked.
pub(crate) fn delivered_text(done: &Delivered) -> Clean {
    let target = done.target.as_deref().unwrap_or("the base branch");
    match done.mode.as_str() {
        "patch" => match &done.patch {
            Some(file) => cleaned!("Wrote the patch: {}", file.display()),
            None => cleaned!("Wrote the patch."),
        },
        "pull_request" => match &done.pull_request {
            Some(address) => cleaned!("Opened a pull request against {target}: {address}"),
            None => cleaned!("Opened a pull request against {target}."),
        },
        mode => {
            let what = if mode == "merge_commit" { "a merge commit" } else { "one commit" };
            match &done.commit {
                Some(commit) => cleaned!("Merged into {target} as {what} {}. Nothing is pushed. Branch {} is kept.", short(commit), done.branch),
                None => cleaned!("Merged into {target} as {what}. Nothing is pushed. Branch {} is kept.", done.branch),
            }
        }
    }
}

/// The first ten characters of a commit id.
fn short(commit: &str) -> &str {
    commit.get(..10).unwrap_or(commit)
}

/// The task's result: how the run ended (the first line of the run's closing message), then what became of the change (the
/// delivery line), then the rest of the closing message. Nanika's card for a finished task shows its first few rows only, and
/// the line a person wants from it is what became of the change. A summary of one line gets the delivery line as its second.
pub(crate) fn with_delivery(summary: &str, line: &str) -> Clean {
    let joined = match summary.split_once('\n') {
        Some((first, rest)) => format!("{first}\n{line}\n{rest}"),
        None => format!("{summary}\n{line}"),
    };
    words::clipped(&joined, crate::text::MESSAGE_MAX)
}

#[cfg(test)]
mod words_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> Offer {
        Offer {
            facts: Some(Facts { branch: "nk/run_1".into(), commits: 2, files: vec![file("a.txt", 40, 3)] }),
            not_accepted: None,
            available: vec![(Choice::Merge, "one commit on main, made from 2 commits in 5 files".into()), (Choice::Patch, "write a patch".into())],
            left_out: vec![(Choice::PullRequest, "this repository has no remote to push a pull request branch to".into())],
            notes: vec!["the target branch has moved since the run started".into()],
            target: Some("main".into()),
            lines: None,
        }
    }

    fn file(path: &str, insertions: u32, deletions: u32) -> FileStat {
        FileStat { path: path.into(), insertions, deletions, not_text: false }
    }

    fn delivered(mode: &str) -> Delivered {
        Delivered {
            run: "run_1".into(),
            mode: mode.into(),
            at_ms: 1,
            branch: "nk/run_1".into(),
            target: Some("main".into()),
            commit: Some("0123456789abcdef".into()),
            pull_request: Some("https://example.test/pull/7".into()),
            pushed_as: Some("nk/x".into()),
            remote: Some("origin".into()),
            patch: Some("/runs/run_1/x.patch".into()),
        }
    }

    #[test]
    fn answers_match_the_buttons_whatever_the_capitals_and_spaces() {
        let offered = [Choice::Merge, Choice::Leave];
        assert_eq!(Choice::from_answer("  Merge ", &offered), Some(Choice::Merge));
        assert_eq!(Choice::from_answer("LEAVE IT", &offered), Some(Choice::Leave));
        assert_eq!(Choice::from_answer("patch", &offered), None, "a choice that was not offered never matches");
        assert_eq!(Choice::from_answer("", &offered), None);
    }

    #[test]
    fn the_buttons_are_the_choices_that_work_and_then_leave_it() {
        assert_eq!(offer().buttons(), [Choice::Merge, Choice::Patch, Choice::Leave]);
        assert_eq!(Offer::default().buttons(), [Choice::Leave]);
    }

    #[test]
    fn the_offer_says_what_each_choice_does_what_is_left_out_and_who_may_answer() {
        let text = offer_text(&offer(), &["joan".into()]);
        assert_eq!(
            text,
            "The run changed a.txt: 40 lines added, 3 removed. It was accepted.\n\
The target branch has moved since the run started.\n\
merge: one commit on main, made from 2 commits in 5 files\n\
patch: write a patch\n\
leave it: nothing is merged; the work stays on its branch.\n\
No pull request: this repository has no remote to push a pull request branch to.\n\
Nothing is merged until @joan answers.\n\
Branch nk/run_1"
        );
        assert!(!text.contains("\npull request: push"), "a left-out choice is not also offered: {text}");
    }

    #[test]
    fn with_no_named_answerer_the_owner_is_named() {
        assert!(offer_text(&offer(), &[]).contains("Nothing is merged until my owner answers."));
    }
    #[test]
    fn when_nothing_works_the_message_gives_every_reason_and_the_by_hand_line() {
        let mut none = offer();
        none.available.clear();
        let text = nothing_to_offer_text(&none, "run_1");
        assert!(text.starts_with("I could not offer to deliver the change on branch nk/run_1"), "{text}");
        assert!(text.contains("- pull request: this repository has no remote"), "{text}");
        assert!(text.ends_with("nk deliver run_1 --merge (or --pr, or --patch). Add --dry-run to see what it would do first."), "{text}");
    }

    #[test]
    fn each_way_of_delivering_has_its_own_words() {
        assert_eq!(delivered_text(&delivered("squash")), "Merged into main as one commit 0123456789. Nothing is pushed. Branch nk/run_1 is kept.");
        assert!(delivered_text(&delivered("merge_commit")).starts_with("Merged into main as a merge commit 0123456789."));
        assert_eq!(delivered_text(&delivered("pull_request")), "Opened a pull request against main: https://example.test/pull/7");
        assert_eq!(delivered_text(&delivered("patch")), "Wrote the patch: /runs/run_1/x.patch");
    }

    #[test]
    fn what_nika_is_told_follows_the_way_it_was_delivered() {
        assert_eq!(
            record_of(&delivered("pull_request")),
            Record { how: DeliveryHow::PullRequest, target: Some("main".into()), address: Some(clean("https://example.test/pull/7")) }
        );
        assert_eq!(record_of(&delivered("patch")).how, DeliveryHow::Patch);
        assert_eq!(record_of(&delivered("squash")), Record { how: DeliveryHow::Merge, target: Some("main".into()), address: None });
        assert_eq!(record_of(&delivered("merge_commit")).how, DeliveryHow::Merge);
    }

    #[test]
    fn an_address_with_a_secret_in_its_query_is_masked_where_it_is_said_and_where_it_is_recorded() {
        let mut done = delivered("pull_request");
        done.pull_request = Some("https://forge.example/pr/7?token=abc&page=2".into());
        assert_eq!(delivered_text(&done), "Opened a pull request against main: https://forge.example/pr/7?token=[redacted]&page=2");
        assert_eq!(record_of(&done).address, Some(clean("https://forge.example/pr/7?token=[redacted]&page=2")));
    }

    #[test]
    fn a_refusal_and_a_failure_say_the_reason_keep_the_branch_and_give_the_by_hand_command() {
        let refused = refused_text("main already has this work\nsecond line", "run_1", "nk/run_1");
        assert_eq!(
            refused,
            "I did not deliver it: main already has this work. The change is still on branch nk/run_1. To deliver it yourself: nk deliver run_1 --merge (or --pr, or --patch). Add --dry-run to see what it would do first."
        );
        let failed = failed_text("git push failed: refused", "run_1", "nk/run_1");
        assert!(failed.starts_with("Delivering failed: git push failed: refused. The change is still on branch nk/run_1;"), "{failed}");
        assert!(failed.contains("nk deliver run_1 --merge"), "{failed}");
    }

    #[test]
    fn what_a_failed_program_said_is_cleaned_before_it_is_cut_or_quoted() {
        // The 600-character cut and the 240-character cut both fall inside the password.
        let said = format!("{} https://u:hunter2@host.example/x.git", "p".repeat(586));
        assert!(!failed_text(&said, "run_1", "nk/run_1").contains("hunte"));
        let said = format!("{} https://u:hunter2@host.example/x.git", "p".repeat(226));
        assert!(!refused_text(&said, "run_1", "nk/run_1").contains("hunte"));
        assert!(!one_line(&said).contains("hunte"));
        let answer = format!("{} https://u:hunter2@h/x", "a".repeat(88));
        assert!(!answer_not_understood_text(&answer).contains("hunte"));
    }

    #[test]
    fn the_task_result_is_the_run_message_then_the_delivery_line() {
        assert_eq!(with_delivery("Run accepted.", "Wrote the patch: x"), "Run accepted.\nWrote the patch: x");
    }

    #[test]
    fn the_delivery_line_is_the_second_line_of_the_result_and_the_rest_of_the_summary_follows_in_its_order() {
        let summary = "Run accepted. Took 24.2s, $0.10.\nRun: run_1\nBranch: nk/run_1\nSee the work: git -C /repo diff abc..nk/run_1";
        assert_eq!(
            with_delivery(summary, "Merged into main as one commit b370c139bb. Branch nk/run_1 is kept."),
            "Run accepted. Took 24.2s, $0.10.\nMerged into main as one commit b370c139bb. Branch nk/run_1 is kept.\nRun: run_1\nBranch: nk/run_1\nSee the work: git -C /repo diff abc..nk/run_1"
        );
        // A summary of one line gets the delivery line as its second.
        assert_eq!(with_delivery("Run accepted.", "Left the change on branch nk/run_1."), "Run accepted.\nLeft the change on branch nk/run_1.");
    }

    #[test]
    fn a_disallowed_answer_names_who_may_answer() {
        assert_eq!(
            answer_not_allowed_text("ana", &["joan".into()]),
            "ana answered, but only @joan may answer, so I did not use that answer. I am asking again."
        );
    }

    #[test]
    fn a_missing_gh_is_not_found_and_a_working_one_is() {
        assert!(!gh_found(Path::new("/definitely/not/here/gh")));
        assert!(gh_found(Path::new("true")));
    }
}
