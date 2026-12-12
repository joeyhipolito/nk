//! A review that follows a send-back judges the fix.
//!
//! The pure parts of it: reading and checking the verdict of such a review, placing its findings by the path they begin with, working
//! out what blocks, and writing the follow-up mission for the findings that block nothing. The loop that uses them is in `run/fix.rs`.

use crate::head;
use crate::prompt::{BLOCKER_CUT, cut};
use nk_core::{EarlierBlocker, Level, MissionSpec, PhaseId, PhaseKind, PhaseSpec, RunId};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// What a review of a fix said about one blocker that was sent back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EarlierAnswer {
    /// The blocker's number, from 1, in the order it was sent back.
    pub n: usize,
    /// Whether the fix fixed it.
    pub fixed: bool,
    /// Why it is not fixed; empty when it is.
    pub why: String,
}

/// The verdict of a review of a fix, read and checked: `earlier` has exactly one answer for each blocker that was sent back, in the
/// order of their numbers, and a blocker that is not fixed says why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaterVerdict {
    /// One answer for each blocker sent back, by number.
    pub earlier: Vec<EarlierAnswer>,
    /// What the fix broke: each begins with `path:line` of a file the fix changed.
    pub broken_by_fix: Vec<String>,
    /// Open findings in this run's work. They block nothing.
    pub open_in_this_work: Vec<String>,
    /// Open findings in code the run did not change. They block nothing.
    pub open_elsewhere: Vec<String>,
}

#[derive(Deserialize)]
struct RawEarlier {
    n: u64,
    fixed: bool,
    #[serde(default)]
    why: Option<String>,
}

#[derive(Deserialize)]
struct Raw {
    earlier: Vec<RawEarlier>,
    #[serde(default)]
    broken_by_fix: Vec<String>,
    #[serde(default)]
    open_in_this_work: Vec<String>,
    #[serde(default)]
    open_elsewhere: Vec<String>,
}

/// Checks the answers against the number of blockers that were sent back: one for each number from 1 to `count`, no other and none
/// twice, and a `why` for each that is not fixed.
fn checked(raw: Raw, count: usize) -> Result<LaterVerdict, String> {
    let mut answers: Vec<Option<EarlierAnswer>> = vec![None; count];
    for entry in raw.earlier {
        let n = usize::try_from(entry.n).ok().filter(|n| (1..=count).contains(n)).ok_or_else(|| {
            format!(
                "the verdict answers for blocker {}, but {count} blocker(s) were sent back: `earlier` has one entry for each number from 1 to {count}, and no other",
                entry.n
            )
        })?;
        let why = entry.why.map(|w| w.trim().to_string()).unwrap_or_default();
        if !entry.fixed && why.is_empty() {
            return Err(format!("blocker {n} is `\"fixed\": false` with no `why`: say why it is not fixed"));
        }
        let slot = answers.get_mut(n - 1).ok_or_else(|| format!("blocker {n} is not one of the {count} that were sent back"))?;
        if slot.is_some() {
            return Err(format!("the verdict answers for blocker {n} more than once"));
        }
        *slot = Some(EarlierAnswer { n, fixed: entry.fixed, why: if entry.fixed { String::new() } else { why } });
    }
    let mut earlier = Vec::with_capacity(count);
    for (at, answer) in answers.into_iter().enumerate() {
        earlier.push(answer.ok_or_else(|| format!("the verdict has no entry for blocker {}: `earlier` has one for each number from 1 to {count}", at + 1))?);
    }
    Ok(LaterVerdict {
        earlier,
        broken_by_fix: raw.broken_by_fix,
        open_in_this_work: raw.open_in_this_work,
        open_elsewhere: raw.open_elsewhere,
    })
}

const OLD_SHAPE: &str = "the verdict is of the old shape (`blockers` and `warnings`); a review of a fix ends with `earlier`, `broken_by_fix`, `open_in_this_work` and `open_elsewhere`";

const MIXED_SHAPE: &str = "the verdict has a `blockers` list as well as `earlier`; a review of a fix has no `blockers`: what the fix broke goes in `broken_by_fix`, and each earlier blocker is answered in `earlier`";

const MIXED_WARNINGS: &str = "the verdict has a `warnings` list as well as `earlier`; a review of a fix has no `warnings`: a warning that still stands is written down as an open finding, under `open_in_this_work` or `open_elsewhere`, beginning with `path:line`";

/// Refuses a verdict that carries a list that its shape has no place for beside its `earlier` list, because what is in it would
/// otherwise be dropped without a word: a `blockers` that is not empty, or that is not a list at all (the two shapes mixed), and a
/// `warnings` that is not empty (a reviewer that answered in the words of the first review). A `null` or an empty list says nothing and
/// is let through.
fn refuse_mixed(value: &serde_json::Value) -> Result<(), String> {
    use serde_json::Value;
    match value.get("blockers") {
        None | Some(Value::Null) => {}
        Some(Value::Array(list)) if list.is_empty() => {}
        Some(_) => return Err(MIXED_SHAPE.to_string()),
    }
    match value.get("warnings") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Array(list)) if list.is_empty() => Ok(()),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(()),
        Some(_) => Err(MIXED_WARNINGS.to_string()),
    }
}

/// Reads the text of `.nk/review.json` for a review of a fix whose `count` blockers were sent back. `Err` says why it cannot be used.
pub fn parse_later_verdict(text: &str, count: usize) -> Result<LaterVerdict, String> {
    if text.trim().is_empty() {
        return Err("the verdict file is empty".to_string());
    }
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("the verdict is not valid JSON: {e}"))?;
    if !value.get("earlier").is_some_and(serde_json::Value::is_array) {
        return Err(if value.get("blockers").is_some_and(serde_json::Value::is_array) { OLD_SHAPE.to_string() } else { "the verdict has no `earlier` list".to_string() });
    }
    refuse_mixed(&value)?;
    let raw: Raw = serde_json::from_value(value).map_err(|e| format!("the verdict is malformed: {e}"))?;
    checked(raw, count)
}

/// Finds the verdict of a review of a fix in a final message: the LAST top-level JSON object in it that has an `earlier` list. Like
/// [`crate::find_verdict_in_text`] it may sit inside a code fence or after prose, and a malformed last one is never replaced by an
/// earlier draft. An object of the old shape (a `blockers` list and no `earlier`) is no verdict here, and says so.
pub fn find_later_verdict_in_text(text: &str, count: usize) -> Result<LaterVerdict, String> {
    let (mut last, mut old): (Option<serde_json::Value>, bool) = (None, false);
    let mut at = 0;
    while let Some(offset) = text[at..].find('{') {
        let start = at + offset;
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        match stream.next() {
            Some(Ok(value)) => {
                at = start + stream.byte_offset();
                if value.get("earlier").is_some_and(serde_json::Value::is_array) {
                    last = Some(value);
                } else if value.get("blockers").is_some_and(serde_json::Value::is_array) {
                    old = true;
                }
            }
            _ => at = start + 1,
        }
    }
    match last {
        None if old => Err(OLD_SHAPE.to_string()),
        None => Err("the final message has no JSON object with an \"earlier\" list".to_string()),
        Some(value) => {
            refuse_mixed(&value)?;
            let raw: Raw = serde_json::from_value(value).map_err(|e| format!("the verdict in the final message is malformed: {e}"))?;
            checked(raw, count)
        }
    }
}

// ---------------------------------------------------------------- placing

/// The three lists of a verdict that nk places by the path each finding begins with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Lists {
    pub broken: Vec<String>,
    pub in_work: Vec<String>,
    pub elsewhere: Vec<String>,
}

/// The paths a finding may begin with, the likeliest first: its first word, up to a `:` that is followed by a digit (`src/a.rs:12 ...`,
/// `` `src/a.rs:12-20` ``). A model writes a path with markdown around it (`**src/a.rs:5**`, `` `src/a.rs`:5 ``, `(src/a.rs:5)`), so
/// `*`, `_`, backticks, quotes and brackets are taken off both ends of the word before the colon is looked for, and off both ends of
/// what comes before it. A leading `./` and the workspace's own folder are taken off too. A file may really begin or end with `_`
/// (`__init__.py`), so the second path keeps the underscores. A path counts only when it holds a `/` or a `.`, so that `localhost:8080`
/// and `12:30` are no path. Empty when it begins with no `path:line`.
fn path_candidates(finding: &str, workdir: &Path) -> Vec<String> {
    let Some(word) = finding.split_whitespace().next() else { return Vec::new() };
    let folder = format!("{}/", workdir.display());
    let mut found: Vec<String> = Vec::new();
    for trim_underscores in [true, false] {
        let wrap = |c: char| matches!(c, '*' | '`' | '"' | '\'' | '(' | ')' | '[' | ']') || (trim_underscores && c == '_');
        let word = word.trim_matches(wrap);
        let Some(colon) = word.char_indices().find(|(at, c)| *c == ':' && word[at + 1..].starts_with(|d: char| d.is_ascii_digit())).map(|(at, _)| at) else {
            continue;
        };
        let mut path = word[..colon].trim_matches(wrap).to_string();
        path = path.strip_prefix(folder.as_str()).unwrap_or(&path).to_string();
        // The workspace by its other spelling (fix round 1, review N6): `/private/var/...` against `/var/...`, or a link into it.
        if path.starts_with('/')
            && let Some(inside) = relative_in_workspace(&path, workdir)
        {
            path = inside;
        }
        let path = path.strip_prefix("./").unwrap_or(&path);
        // A word that holds neither a `/` nor a `.` (`localhost:8080`, `12:30`) is a host, a time or a count: no file.
        if !path.is_empty() && (path.contains('/') || path.contains('.')) && !found.iter().any(|p| p == path) {
            found.push(path.to_string());
        }
    }
    found
}

/// `path` (an absolute path) as a path inside `workdir`, when it leads there by any spelling: the nearest part of it that exists is
/// resolved through links and the rest put back on, and the real folder of the workspace is taken off. `None` when it is not inside the
/// workspace, or the workspace cannot be resolved. The path need not exist (a file the run deleted).
fn relative_in_workspace(path: &str, workdir: &Path) -> Option<String> {
    let real_work = workdir.canonicalize().ok()?;
    let mut cursor = Path::new(path);
    let mut rest = PathBuf::new();
    loop {
        if let Ok(real) = cursor.canonicalize() {
            let inside = real.join(&rest);
            return inside.strip_prefix(&real_work).ok().map(|relative| relative.to_string_lossy().into_owned());
        }
        rest = Path::new(cursor.file_name()?).join(&rest);
        cursor = cursor.parent()?;
    }
}

/// The path a finding begins with (see [`path_candidates`]); `None` when it begins with no `path:line`.
#[cfg(test)]
fn path_of(finding: &str, workdir: &Path) -> Option<String> {
    path_candidates(finding, workdir).into_iter().next()
}

/// Where the file a finding begins with is, as far as git can tell.
enum Whereabouts {
    /// A file the fix changed.
    Fix(String),
    /// A file of the run's work that the fix did not change. The workspace holds it, or the run deleted it.
    Work(String),
    /// A file the run never changed, that the workspace holds.
    Elsewhere(String),
    /// A path that is none of those (not changed by the fix, and not a file of the workspace): nk cannot place it.
    Unplaceable(String),
}

/// A file that is in the workspace at `HEAD`.
fn at_head(workdir: &Path, path: &str) -> bool {
    head::git(workdir, &["cat-file", "-e", &format!("HEAD:{path}")]).is_some_and(|(ok, _)| ok)
}

/// The files that differ between commit `from` and the workspace's HEAD, or `None` when git cannot say (not a checkout, no such commit).
fn files_since(workdir: &Path, from: &str) -> Option<HashSet<String>> {
    if from.is_empty() || !workdir.join(".git").exists() {
        return None;
    }
    let (ok, out) = head::git(workdir, &["diff", "--name-only", "--no-renames", "-z", from, "HEAD"])?;
    ok.then(|| out.split('\0').filter(|name| !name.is_empty()).map(str::to_string).collect())
}

/// Whether an open finding is a note about the reviewer's own tools and not a finding about the code: it begins
/// with a `path:line` whose path is git's own folder (`.git`, `/.git`, `.git/index`) or an absolute path outside the workspace. A
/// review writes one when its sandbox stopped a command (`/.git:1 git diff could not run`); code of this run's workspace is named by a
/// path inside it, so such a path is no finding about the code, and a finding about nothing would be copied into `followup.md` and
/// into the pull request.
fn is_tool_note(finding: &str, workdir: &Path) -> bool {
    path_candidates(finding, workdir).first().is_some_and(|path| {
        let bare = path.trim_start_matches('/');
        path.starts_with('/') || bare == ".git" || bare.starts_with(".git/")
    })
}

/// Takes the open findings that are notes about the reviewer's tools out of `lists` (`broken` is never touched: a blocker that is
/// not understood must still block), with one Info note each, saying that the text stays in the review's own message in the log.
pub(crate) fn set_aside_tool_notes(workdir: &Path, lists: Lists) -> (Lists, Vec<(Level, String)>) {
    let mut notes = Vec::new();
    let mut keep = |list: Vec<String>| -> Vec<String> {
        list.into_iter()
            .filter(|finding| {
                let aside = is_tool_note(finding, workdir);
                if aside {
                    notes.push((Level::Info, format!("not recorded as an open finding: it is about the reviewer's own tools, not about the code. It stays in the review's message in this log. The text: {}", cut(finding.trim(), BLOCKER_CUT))));
                }
                !aside
            })
            .collect()
    };
    let (in_work, elsewhere) = (keep(lists.in_work), keep(lists.elsewhere));
    (Lists { broken: lists.broken, in_work, elsewhere }, notes)
}

/// Places the findings of a review of a fix by the path each begins with, whatever list the reviewer put it in. `fix_base` is the commit
/// the workspace was at before the fix began and `base` the commit the run started from: the files of the fix are the ones that differ
/// from the first, the files of the run's work the ones that differ from the second.
///
/// - A `broken_by_fix` on a file the fix changed stays. One on another file of the run's work, or with no path, is recorded in this
///   work; one on a file the run never changed is recorded elsewhere. Each move comes with a Warn note that says why.
/// - An open finding on a file of the run's work is in this work, on any other file elsewhere; a move comes with an Info note. One with
///   no path stays where the reviewer put it.
/// - A file the run changed counts as the run's work even when the run deleted it (a file that is no longer at `HEAD`); one the fix
///   deleted counts as changed by the fix.
/// - A path that is neither a file the fix or the run changed nor a file the workspace holds at `HEAD` (which is what a path misread
///   from a finding looks like) is unplaceable: nk treats it as it treats git that cannot say. A `broken_by_fix` keeps blocking, an open
///   finding stays where the reviewer put it, and a Warn note says so.
/// - When git cannot say which files changed, the findings with a path are left where the reviewer put them and one Warn note says so.
///   A `broken_by_fix` with no path needs no diff to be placed: it is recorded in this work as always, with its own note.
pub(crate) fn place(workdir: &Path, base: &str, fix_base: &str, lists: Lists) -> (Lists, Vec<(Level, String)>) {
    if lists.broken.is_empty() && lists.in_work.is_empty() && lists.elsewhere.is_empty() {
        return (lists, Vec::new());
    }
    let pathless = |shown: &str| {
        (Level::Warn, format!("a finding called broken by the fix does not block, and is recorded as open in this run's work: it begins with no `path:line`, so it cannot be tied to a file the fix changed. The finding: {shown}"))
    };
    let (Some(fix_files), Some(work_files)) = (files_since(workdir, fix_base), files_since(workdir, base)) else {
        let note = "could not tell which files the fix and the run's work changed, so the findings of the review of the fix are left where the reviewer put them".to_string();
        let mut notes = vec![(Level::Warn, note)];
        let mut placed = Lists { broken: Vec::new(), in_work: Vec::new(), elsewhere: lists.elsewhere };
        for finding in lists.broken {
            if path_candidates(&finding, workdir).is_empty() {
                notes.push(pathless(&cut(finding.trim(), BLOCKER_CUT)));
                placed.in_work.push(finding);
            } else {
                placed.broken.push(finding);
            }
        }
        placed.in_work.extend(lists.in_work);
        return (placed, notes);
    };
    let locate = |finding: &str| -> Option<Whereabouts> {
        let candidates = path_candidates(finding, workdir);
        if candidates.is_empty() {
            return None;
        }
        if let Some(path) = candidates.iter().find(|p| fix_files.contains(*p)) {
            return Some(Whereabouts::Fix(path.clone()));
        }
        // A file the run changed is the run's work, even when the run deleted it (it is then no longer at HEAD).
        if let Some(path) = candidates.iter().find(|p| work_files.contains(*p)) {
            return Some(Whereabouts::Work(path.clone()));
        }
        Some(match candidates.iter().find(|p| at_head(workdir, p)) {
            Some(path) => Whereabouts::Elsewhere(path.clone()),
            None => Whereabouts::Unplaceable(candidates.first().cloned().unwrap_or_default()),
        })
    };
    let unplaceable = |path: &str, shown: &str| {
        (Level::Warn, format!("`{path}` is not a file the fix changed or the run changed, and the workspace does not hold it at HEAD, so nk cannot place the finding by it and leaves it where the reviewer put it. The finding: {shown}"))
    };
    let mut placed = Lists::default();
    let mut notes = Vec::new();
    for finding in lists.broken {
        let shown = cut(finding.trim(), BLOCKER_CUT);
        match locate(&finding) {
            Some(Whereabouts::Fix(_)) => placed.broken.push(finding),
            Some(Whereabouts::Unplaceable(path)) => {
                notes.push(unplaceable(&path, &shown));
                placed.broken.push(finding);
            }
            Some(Whereabouts::Work(path)) => {
                notes.push((Level::Warn, format!("a finding called broken by the fix does not block, and is recorded as open in this run's work: `{path}` is not a file the fix changed. The finding: {shown}")));
                placed.in_work.push(finding);
            }
            Some(Whereabouts::Elsewhere(path)) => {
                notes.push((Level::Warn, format!("a finding called broken by the fix does not block, and is recorded as open in code this run did not change: `{path}` is not a file the run changed. The finding: {shown}")));
                placed.elsewhere.push(finding);
            }
            None => {
                notes.push(pathless(&shown));
                placed.in_work.push(finding);
            }
        }
    }
    let mut moved = |finding: String, listed_in_work: bool, notes: &mut Vec<(Level, String)>| {
        let in_work = match locate(&finding) {
            // An open finding is in this work when the file differs from the run's base; a file the fix put back as it was is not.
            Some(Whereabouts::Fix(path)) => work_files.contains(&path),
            Some(Whereabouts::Work(_)) => true,
            Some(Whereabouts::Elsewhere(_)) => false,
            Some(Whereabouts::Unplaceable(path)) => {
                notes.push(unplaceable(&path, &cut(finding.trim(), BLOCKER_CUT)));
                listed_in_work
            }
            None => listed_in_work,
        };
        if in_work != listed_in_work {
            let (from, to) = if listed_in_work { ("in this run's work", "in code this run did not change") } else { ("in code this run did not change", "in this run's work") };
            notes.push((Level::Info, format!("an open finding the reviewer listed {from} is recorded {to}, by the file it begins with. The finding: {}", cut(finding.trim(), BLOCKER_CUT))));
        }
        if in_work { placed.in_work.push(finding) } else { placed.elsewhere.push(finding) }
    };
    for finding in lists.in_work {
        moved(finding, true, &mut notes);
    }
    for finding in lists.elsewhere {
        moved(finding, false, &mut notes);
    }
    (placed, notes)
}

/// The findings of a verdict that are not on record yet, each once, in order: blanks, a text already on record in either list, and a
/// text that comes twice are left out. The first list is the findings in the work, the second those elsewhere.
pub(crate) fn new_findings(in_work: Vec<String>, elsewhere: Vec<String>, on_record: (&[String], &[String])) -> (Vec<String>, Vec<String>) {
    let mut seen: HashSet<String> = on_record.0.iter().chain(on_record.1).map(|f| f.trim().to_string()).collect();
    let mut fresh = |list: Vec<String>| -> Vec<String> {
        list.into_iter().filter(|f| !f.trim().is_empty() && seen.insert(f.trim().to_string())).collect()
    };
    let work = fresh(in_work);
    let other = fresh(elsewhere);
    (work, other)
}

/// The blocker a fix left standing, as it goes back to the worker: its own text (without an earlier round's "still not fixed"), then
/// `Still not fixed: <why>`.
pub(crate) fn still_blocking(text: &str, why: &str) -> String {
    const MARK: &str = " Still not fixed: ";
    let own = text.split_once(MARK).map_or(text, |(own, _)| own);
    format!("{}{MARK}{}", own.trim(), why.trim())
}

/// The record of a review of a fix: one entry for each blocker sent back, and the blockers of the round (each earlier blocker that is
/// not fixed, as it goes back, and each `broken_by_fix` that stayed).
pub(crate) fn record_of(sent_back: &[String], verdict: &LaterVerdict, broken: Vec<String>) -> (Vec<EarlierBlocker>, Vec<String>) {
    let mut blockers = Vec::new();
    let mut earlier = Vec::new();
    for (text, answer) in sent_back.iter().zip(&verdict.earlier) {
        earlier.push(EarlierBlocker { text: text.clone(), fixed: answer.fixed, why: answer.why.clone() });
        if !answer.fixed {
            blockers.push(still_blocking(text, &answer.why));
        }
    }
    blockers.extend(broken);
    (earlier, blockers)
}

// ---------------------------------------------------------------- the follow-up mission

/// What the follow-up mission of a run is made from.
pub(crate) struct FollowUp<'a> {
    /// The run's own mission.
    pub spec: &'a MissionSpec,
    /// The run: its work is on the branch `nk/<run>`.
    pub run: &'a RunId,
    /// The open findings in the run's work, in order.
    pub in_work: &'a [String],
    /// The open findings in code the run did not change, in order.
    pub elsewhere: &'a [String],
    /// The review phases that recorded the findings in the work.
    pub reviews: &'a [PhaseId],
}

/// The text of the follow-up mission, or `None` when the run has no work phase to take the settings from. One work phase, `fix`, takes the
/// findings in the work as its objective and the persona, skills, tier and time limit of the last work phase the reviews depended on and
/// the checks of all of them; the run's review phases after it follow, depending on `fix`. Below the phases, as prose, come the findings
/// in code the run did not change. A finding is made safe for a phase line first (see [`nk_spec::phase_line_text`]) and cut at the
/// length a blocker is cut at, so that the file read back has exactly the phases, checks and keys written here.
pub(crate) fn followup_mission(f: &FollowUp<'_>) -> Option<String> {
    let spec = f.spec;
    let depended_on = |work: &PhaseSpec| {
        f.reviews.iter().any(|review| spec.phases.iter().any(|p| &p.id == review && p.depends.contains(&work.id)))
    };
    let mut targets: Vec<&PhaseSpec> = spec.phases.iter().filter(|p| p.kind == PhaseKind::Work && depended_on(p)).collect();
    if targets.is_empty() {
        targets = spec.phases.iter().filter(|p| p.kind == PhaseKind::Work).collect();
    }
    let last = targets.last()?;
    let mut checks: Vec<nk_core::CheckSpec> = Vec::new();
    for check in targets.iter().flat_map(|t| t.checks.iter()) {
        let mut candidate = check.clone();
        let mut n = 1;
        while checks.iter().any(|c| c.name == candidate.name) {
            n += 1;
            candidate.name = format!("{}-{n}", check.name);
        }
        checks.push(candidate);
    }
    let reviews: Vec<&PhaseSpec> =
        spec.phases.iter().filter(|p| p.kind == PhaseKind::Review && p.depends.iter().any(|d| targets.iter().any(|t| &t.id == d))).collect();
    let mut id = "fix".to_string();
    let mut n = 1;
    while reviews.iter().any(|r| r.id.as_str() == id) {
        n += 1;
        id = format!("fix-{n}");
    }
    let mut objective = format!("Fix these findings that a review left open on the work of run {}, and nothing else:", f.run);
    for (at, finding) in f.in_work.iter().enumerate() {
        objective.push_str(&format!(" {}. {}", at + 1, cut(&nk_spec::phase_line_text(finding), BLOCKER_CUT)));
    }
    let fix = PhaseSpec {
        id: PhaseId(id.clone()),
        kind: PhaseKind::Work,
        objective,
        persona: last.persona.clone(),
        skills: last.skills.clone(),
        depends: Vec::new(),
        runtime: None,
        tier: last.tier,
        checks,
        max_attempts: None,
        timeout_secs: last.timeout_secs,
    };
    let kept: Vec<&PhaseId> = reviews.iter().map(|r| &r.id).collect();
    let mut phases = vec![fix];
    for review in &reviews {
        let mut depends = vec![PhaseId(id.clone())];
        depends.extend(review.depends.iter().filter(|d| kept.contains(d)).cloned());
        phases.push(PhaseSpec { depends, ..(*review).clone() });
    }
    let title = format!("{}: the open findings of {}", nk_spec::phase_line_text(&spec.title), f.run);
    let follow = MissionSpec { title, repo: spec.repo.clone(), base: Some(format!("nk/{}", f.run)), allow_unchecked: spec.allow_unchecked, phases };
    let mut text = nk_spec::render_mission(&follow);
    if !f.elsewhere.is_empty() {
        text.push_str("\nFound in code this run did not change (not part of this mission; a person decides):\n\n");
        for finding in f.elsewhere {
            text.push_str(&format!("- {}\n", cut(&nk_spec::phase_line_text(finding), BLOCKER_CUT)));
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_what_a_finding_begins_with_up_to_the_line() {
        let dir = Path::new("/w/ws");
        assert_eq!(path_of("src/a.rs:12 the loop is wrong", dir).as_deref(), Some("src/a.rs"));
        assert_eq!(path_of("`src/a.rs:12-20` the loop", dir).as_deref(), Some("src/a.rs"));
        assert_eq!(path_of("./src/a.rs:3: x", dir).as_deref(), Some("src/a.rs"));
        assert_eq!(path_of("/w/ws/src/a.rs:3 x", dir).as_deref(), Some("src/a.rs"));
        assert_eq!(path_of("the loop in src/a.rs:3", dir), None, "it must begin with the path");
        assert_eq!(path_of("src/a.rs has a problem", dir), None);
        assert_eq!(path_of("", dir), None);
    }

    #[test]
    fn a_path_with_markdown_or_quotes_around_it_is_read_as_the_path() {
        let dir = Path::new("/w/ws");
        for finding in [
            "**src/a.rs:5** now panics on an empty input",
            "`src/a.rs`:5 now panics",
            "__src/a.rs:5__ now panics",
            "(src/a.rs:5) now panics",
            "[src/a.rs:5] now panics",
            "\"src/a.rs\":5 now panics",
            "'src/a.rs:5', now panics",
            "**`src/a.rs`:5**: now panics",
        ] {
            assert_eq!(path_of(finding, dir).as_deref(), Some("src/a.rs"), "{finding}");
        }
        // A file that really begins or ends with an underscore is still a candidate.
        assert_eq!(path_candidates("__init__.py:3 x", dir), ["init__.py", "__init__.py"]);
        assert_eq!(path_candidates("src/a.rs:3 x", dir), ["src/a.rs"]);
    }

    #[test]
    fn a_verdict_with_blockers_beside_earlier_is_unusable_and_the_sentence_names_broken_by_fix() {
        let mixed = r#"{"earlier":[{"n":1,"fixed":true}],"blockers":["src/a.rs:5 the fix broke the parser"],"broken_by_fix":[],"open_in_this_work":[],"open_elsewhere":[]}"#;
        let why = parse_later_verdict(mixed, 1).unwrap_err();
        assert!(why.contains("`broken_by_fix`") && why.contains("`blockers`"), "{why}");
        let why = find_later_verdict_in_text(&format!("Done.\n```json\n{mixed}\n```"), 1).unwrap_err();
        assert!(why.contains("`broken_by_fix`"), "{why}");
        // An empty `blockers` list says nothing and is let through.
        let empty = r#"{"earlier":[{"n":1,"fixed":true}],"blockers":[],"broken_by_fix":[]}"#;
        assert!(parse_later_verdict(empty, 1).is_ok());
        assert!(find_later_verdict_in_text(empty, 1).is_ok());
    }

    #[test]
    fn a_verdict_with_a_warnings_list_or_a_blockers_that_is_no_list_beside_earlier_is_unusable() {
        let base = |extra: &str| format!(r#"{{"earlier":[{{"n":1,"fixed":true}}],"broken_by_fix":[],"open_in_this_work":[],"open_elsewhere":[]{extra}}}"#);
        let why = parse_later_verdict(&base(r#","warnings":["src/b.rs:3 still stands"]"#), 1).unwrap_err();
        assert!(why.contains("`warnings`") && why.contains("`open_in_this_work`") && why.contains("`open_elsewhere`"), "{why}");
        let why = find_later_verdict_in_text(&format!("Done.\n{}", base(r#","warnings":"src/b.rs:3 still stands""#)), 1).unwrap_err();
        assert!(why.contains("`open_in_this_work`"), "{why}");
        let why = parse_later_verdict(&base(r#","blockers":"src/a.rs:5 the fix broke it""#), 1).unwrap_err();
        assert!(why.contains("`broken_by_fix`"), "{why}");
        // Nothing is dropped by these, so they are let through: empty lists, nulls, a blank string.
        for fine in [r#","warnings":[]"#, r#","warnings":null"#, r#","warnings":" ""#, r#","blockers":null"#, r#","blockers":[],"warnings":[]"#] {
            assert!(parse_later_verdict(&base(fine), 1).is_ok(), "{fine}");
            assert!(find_later_verdict_in_text(&base(fine), 1).is_ok(), "{fine}");
        }
    }

    #[test]
    fn a_finding_about_git_or_a_path_outside_the_workspace_is_a_note_about_tools_and_one_about_a_file_of_the_work_is_not() {
        let work = Path::new("/w/ws");
        for note in ["/.git:1 git diff could not run", ".git:1 no git", ".git/index:3 unreadable", "/etc/hosts:1 could not read", "**/.git:1** x", "/w/ws/.git:1 y"] {
            assert!(is_tool_note(note, work), "{note}");
        }
        for finding in ["src/a.rs:3 unwrap", "./src/a.rs:3 unwrap", "/w/ws/src/a.rs:3 unwrap", ".github/workflows/ci.yml:4 pinned", ".gitignore:2 x", "no path here", "localhost:8080 is up"] {
            assert!(!is_tool_note(finding, work), "{finding}");
        }
        let lists = Lists { broken: vec!["/.git:1 kept, a blocker is never set aside".into()], in_work: vec!["/.git:1 a".into(), "src/a.rs:3 b".into()], elsewhere: vec![".git/HEAD:1 c".into()] };
        let (kept, notes) = set_aside_tool_notes(work, lists);
        assert_eq!(kept.broken, ["/.git:1 kept, a blocker is never set aside"]);
        assert_eq!((kept.in_work, kept.elsewhere), (vec!["src/a.rs:3 b".to_string()], Vec::<String>::new()));
        assert_eq!(notes.len(), 2);
    }

    /// Fix round 1, review N6: a finding that names a file of the workspace by the workspace's other spelling (`/private/var/...` for
    /// `/var/...` on this Mac, or a link into it) is about the code and stays in `followup.md`; an absolute path elsewhere is still a note.
    #[test]
    fn a_finding_that_spells_the_workspace_another_way_is_still_a_finding_about_the_code() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("ws");
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::write(work.join("src/a.rs"), "x").unwrap();
        let real = work.canonicalize().unwrap();
        let by_link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &by_link).unwrap();
        // Spelled as the workspace was given, as it really is, through a link, and for a file that is gone.
        for spelling in [&work, &real, &by_link] {
            for file in ["src/a.rs", "src/deleted.rs"] {
                let finding = format!("{}/{file}:3 unwrap", spelling.display());
                assert!(!is_tool_note(&finding, &work), "{finding}");
                assert_eq!(path_of(&finding, &work).as_deref(), Some(file), "{finding}");
            }
        }
        // A workspace given by its real path and a finding that spells it the other way.
        let finding = format!("{}/src/a.rs:3 unwrap", work.display());
        assert!(!is_tool_note(&finding, &real), "{finding}");
        // What is outside the workspace is still a note about tools.
        for note in ["/etc/hosts:1 could not read", &format!("{}/../elsewhere.rs:1 x", real.display())] {
            assert!(is_tool_note(note, &work), "{note}");
        }
    }

    #[test]
    fn a_word_with_a_colon_and_digits_is_a_path_only_when_it_holds_a_slash_or_a_dot() {
        let dir = Path::new("/w/ws");
        assert!(path_candidates("localhost:8080 now refuses the connection", dir).is_empty());
        assert!(path_candidates("12:30 timestamps are wrong", dir).is_empty());
        assert!(path_candidates("`port:80` is closed", dir).is_empty());
        assert_eq!(path_of("lib/cli:3 x", dir).as_deref(), Some("lib/cli"), "a slash makes it a path");
        assert_eq!(path_of("build.rs:3 x", dir).as_deref(), Some("build.rs"), "a dot makes it a path");
        assert_eq!(path_candidates("__init__.py:3 x", dir), ["init__.py", "__init__.py"]);
    }

    #[test]
    fn a_blocker_that_was_not_fixed_before_says_why_once_not_twice() {
        assert_eq!(still_blocking("missing tests", "no test was added"), "missing tests Still not fixed: no test was added");
        assert_eq!(still_blocking("missing tests Still not fixed: first why", "second why"), "missing tests Still not fixed: second why");
    }
}
