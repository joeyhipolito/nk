//! Giving a mission written for the old orchestrator the checks it lacks.
//!
//! The old format says what must be true in the prose of each objective and nothing a machine
//! can run, so `nk-spec` rejects it ("work phase … has no CHECK"). [`adopt_mission`] runs a
//! read-only worker in the repo and asks it for the `CHECK` lines each work phase's objective
//! calls for, and for the right `KIND` of each phase. It may change nothing else: [`differences`]
//! compares the original with the adopted mission and every other change sends the reply back.
//!
//! The worker may answer in either of two shapes, found by looking at the reply:
//!
//! * **Additions** (what the prompt asks for): one line per phase to change, naming the phase and
//!   giving only `CHECK:` and `KIND:`. The crate merges these into the original text, so nothing
//!   else can move. This keeps the reply short, which matters because the worker's final message
//!   keeps only its last 8,000 characters and real missions are longer than that.
//! * **The whole file**: every phase line kept word for word, with checks added.

use crate::adopt_concerns::all_concerns;
use crate::prompt::{self, Rejection};
use crate::{Plan, Tries, absolute_repo, in_working_folder, reply, try_until_valid};
use nk_core::{CancelToken, EventSink, Fault, MissionSpec, Outcome, PhaseSpec, Runtime, Tier, Worker};
use std::path::{Path, PathBuf};

/// Most characters of an objective or command shown inside one difference.
const SHOWN: usize = 160;
/// Most lines listed for one kind of text difference.
const SHOWN_LINES: usize = 5;
/// Keys a phase line may carry, in upper case, including the old ones that are read and dropped.
const KEYS: [&str; 15] = [
    "PHASE", "OBJECTIVE", "PERSONA", "SKILLS", "DEPENDS", "CHECK", "TIER", "RUNTIME", "ATTEMPTS", "TIMEOUT", "KIND",
    "EXPECTED", "PRIORITY", "ROLE", "NOTES",
];

/// A mission to adopt and how to do it.
#[derive(Clone, Debug)]
pub struct AdoptRequest {
    /// The mission file's text, as it is on disk.
    pub text: String,
    /// Where the file is. A relative `repo` in its front matter resolves against its folder, and
    /// the path is named in parse errors.
    pub path: PathBuf,
    /// The repository to read, when the mission has one. When this is `None` the mission's own
    /// `repo` is used if that folder exists, otherwise the worker stands in an empty folder.
    pub repo: Option<PathBuf>,
    pub runtime: Runtime,
    /// Model name; empty lets the worker pick its default for the tier.
    pub model: String,
    pub tier: Tier,
    /// Most tries (first one included) before giving up. 0 counts as 1.
    pub max_tries: u32,
    /// Persona names that exist. Personas cannot change here, so this only raises a concern for
    /// a phase that names a persona that is not in the list. Empty means no such concern.
    pub personas: Vec<String>,
}

impl AdoptRequest {
    /// A request with the usual defaults: Claude, the `think` tier, three tries, no repo given.
    pub fn new(text: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            text: text.into(),
            path: path.into(),
            repo: None,
            runtime: Runtime::Claude,
            model: String::new(),
            tier: Tier::Think,
            max_tries: 3,
            personas: Vec::new(),
        }
    }
}

/// Adopts the mission in `request` by running `worker` read-only.
///
/// The original must be a readable mission even though it has no checks; if it is not (a bad
/// dependency, a duplicate phase) the result is `Fault::invalid` before any worker runs. A reply
/// is accepted only when it parses as a mission and [`differences`] finds nothing but added checks
/// and changed kinds; otherwise it goes back with the list, up to `max_tries`, then
/// `Fault::invalid` carrying the last complaint and reply. Crashes, timeouts and cancels are as
/// in [`plan_mission`](crate::plan_mission). The returned [`Plan`] has the adopted text and the
/// concerns of [`concerns`](crate::concerns) and [`adoption_concerns`](crate::adoption_concerns),
/// plus one for each phase naming a persona that is not available.
pub fn adopt_mission(request: &AdoptRequest, worker: &dyn Worker, sink: &dyn EventSink, cancel: &CancelToken) -> Outcome<Plan> {
    let original = read_original(&request.text, &request.path)?;
    let given = absolute_repo(request.repo.as_deref())?;
    let repo = match given {
        Some(path) => Some(path),
        None => original.repo.as_deref().filter(|path| path.is_dir()).map(Path::to_path_buf),
    };

    let accept = |reply: &str| -> Result<(MissionSpec, String), String> {
        let block = reply::last_fenced_block(reply)?;
        let (adopted_text, merged) = match additions(&block)? {
            Some(adds) => (splice(&request.text, &adds)?, true),
            None => (format!("{}\n", block.trim()), false),
        };
        let adopted = nk_spec::parse_mission(&adopted_text, &request.path).map_err(|fault| {
            if merged {
                format!("{} (the line numbers are those of the mission after your lines were merged into it)", fault.message)
            } else {
                fault.message
            }
        })?;
        let found = differences(&original, &request.text, &adopted, &adopted_text);
        if !found.is_empty() {
            return Err(format!(
                "the adopted mission differs from the original in ways that are not allowed. Only added CHECK lines and a \
                 changed KIND may differ:\n- {}",
                found.join("\n- ")
            ));
        }
        Ok((adopted, adopted_text))
    };
    let concerns_for = |spec: &MissionSpec| {
        let mut found = all_concerns(spec);
        found.extend(missing_personas(spec, &request.personas));
        found
    };
    let tries = Tries {
        phase: "adopt",
        done: "adopted",
        runtime: request.runtime,
        model: &request.model,
        tier: request.tier,
        max_tries: request.max_tries,
        build_prompt: &|rejection| build_prompt(request, repo.as_deref(), rejection),
        accept: &accept,
        concerns: &concerns_for,
    };
    in_working_folder(repo.as_deref(), |workdir| try_until_valid(&tries, workdir, worker, sink, cancel))
}

// ------------------------------------------------------------ reading the original

/// Reads the original mission, which has no checks and so is refused by `nk-spec` as it is.
///
/// The least intrusive way found, with `nk-spec` unchanged: try the text as it is; when that
/// fails only because a work phase has no `CHECK`, read it again with `allow_unchecked: true`
/// added to its front matter, which is the one thing that rule allows. A text that fails for any
/// other reason is returned with the parser's own message, whose line numbers are exact.
pub(crate) fn read_original(text: &str, path: &Path) -> Outcome<MissionSpec> {
    let strict = match nk_spec::parse_mission(text, path) {
        Ok(spec) => return Ok(spec),
        Err(fault) => fault,
    };
    if !strict.message.contains("has no CHECK") {
        return Err(strict);
    }
    let (lenient, extra) = allow_unchecked(text);
    nk_spec::parse_mission(&lenient, path).map_err(|fault| {
        Fault::invalid(format!(
            "{} (the original mission is not valid; lines after the front matter are counted {extra} too high because \
             `allow_unchecked: true` was added to read it)",
            fault.message
        ))
    })
}

/// The text with `allow_unchecked: true` added to its front matter (a front matter is made when
/// there is none), and how many lines that added after the front matter. The added line goes just
/// before the closing `---`, so it wins over an `allow_unchecked: false` written earlier.
fn allow_unchecked(text: &str) -> (String, usize) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().is_some_and(|l| l.trim() == "---")
        && let Some(close) = lines.iter().skip(1).position(|l| l.trim() == "---").map(|p| p + 1)
    {
        let mut out: Vec<&str> = lines[..close].to_vec();
        out.push("allow_unchecked: true");
        out.extend_from_slice(&lines[close..]);
        return (format!("{}\n", out.join("\n")), 1);
    }
    (format!("---\nallow_unchecked: true\n---\n{text}"), 3)
}

fn missing_personas(spec: &MissionSpec, available: &[String]) -> Vec<String> {
    if available.is_empty() {
        return Vec::new();
    }
    spec.phases
        .iter()
        .filter_map(|phase| {
            let persona = phase.persona.as_deref()?;
            (!available.iter().any(|name| name == persona))
                .then(|| format!("phase `{}`: the persona `{persona}` is not one of the available personas", phase.id))
        })
        .collect()
}

// --------------------------------------------------------------- the comparison

/// Lists every difference between an original mission and its adopted form, other than checks
/// that were added and a changed `KIND`. Empty means the adoption is allowed. Pure.
///
/// `original` and `adopted` are the parsed missions and `original_text` and `adopted_text` the
/// files they came from; the text is needed because the free text and the front matter are not
/// in a `MissionSpec`. A difference is any of:
///
/// * a phase missing from the adopted mission, or one added to it;
/// * a phase's objective (word for word), persona, skills, dependencies, tier, runtime,
///   attempts or timeout changed;
/// * a check the original had that is no longer there (checks are matched by their command, not
///   their name, because a name is only the check's position);
/// * the front matter changed, in any line, or any line outside the phase lines changed.
///
/// Blank lines and trailing spaces do not count. A phase's place in the file does not count.
pub fn differences(original: &MissionSpec, original_text: &str, adopted: &MissionSpec, adopted_text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for before in &original.phases {
        match adopted.phases.iter().find(|p| p.id == before.id) {
            None => out.push(format!("phase `{}` is missing; keep every phase", before.id)),
            Some(after) => phase_differences(before, after, &mut out),
        }
    }
    for after in &adopted.phases {
        if !original.phases.iter().any(|p| p.id == after.id) {
            out.push(format!("phase `{}` was added; add no phases", after.id));
        }
    }
    let (front_before, body_before) = split_text(original_text);
    let (front_after, body_after) = split_text(adopted_text);
    line_differences("the front matter", &front_before, &front_after, &mut out);
    line_differences("the text outside the phase lines", &body_before, &body_after, &mut out);
    out
}

fn phase_differences(before: &PhaseSpec, after: &PhaseSpec, out: &mut Vec<String>) {
    let id = &before.id;
    if before.objective != after.objective {
        out.push(format!(
            "phase `{id}`: the objective was changed; keep it word for word. Original: \"{}\" Yours: \"{}\"",
            shorten(&before.objective),
            shorten(&after.objective)
        ));
    }
    if before.persona != after.persona {
        out.push(format!("phase `{id}`: the persona changed from {} to {}", shown(&before.persona), shown(&after.persona)));
    }
    if before.skills != after.skills {
        out.push(format!("phase `{id}`: the skills changed from [{}] to [{}]", before.skills.join(", "), after.skills.join(", ")));
    }
    if before.depends != after.depends {
        let list = |p: &PhaseSpec| p.depends.iter().map(|d| d.as_str()).collect::<Vec<_>>().join(", ");
        out.push(format!("phase `{id}`: the dependencies changed from [{}] to [{}]", list(before), list(after)));
    }
    if before.tier != after.tier {
        out.push(format!("phase `{id}`: the tier changed from {} to {}", shown_tier(before), shown_tier(after)));
    }
    if before.runtime != after.runtime {
        out.push(format!("phase `{id}`: the runtime changed from {:?} to {:?}", before.runtime, after.runtime));
    }
    if before.max_attempts != after.max_attempts {
        out.push(format!("phase `{id}`: ATTEMPTS changed from {:?} to {:?}", before.max_attempts, after.max_attempts));
    }
    if before.timeout_secs != after.timeout_secs {
        out.push(format!("phase `{id}`: TIMEOUT changed from {:?} to {:?}", before.timeout_secs, after.timeout_secs));
    }
    for check in &before.checks {
        if !after.checks.iter().any(|c| c.argv == check.argv) {
            out.push(format!(
                "phase `{id}`: the check `{}` that the original had is missing or changed; keep existing checks",
                shorten(&check.argv.last().cloned().unwrap_or_default())
            ));
        }
    }
}

fn shown(value: &Option<String>) -> String {
    value.as_deref().map_or("none".to_string(), |v| format!("`{v}`"))
}

fn shown_tier(phase: &PhaseSpec) -> String {
    phase.tier.map_or("none".to_string(), |t| format!("{t:?}").to_lowercase())
}

/// `text` on one line, cut to [`SHOWN`] characters.
fn shorten(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= SHOWN {
        return one_line;
    }
    let cut: String = one_line.chars().take(SHOWN).collect();
    format!("{cut}…")
}

/// Says how two lists of lines differ: what is gone, what is new, or that the order changed.
fn line_differences(what: &str, before: &[String], after: &[String], out: &mut Vec<String>) {
    if before == after {
        return;
    }
    let mut left: Vec<&String> = after.iter().collect();
    let mut gone: Vec<&String> = Vec::new();
    for line in before {
        match left.iter().position(|l| *l == line) {
            Some(at) => {
                left.remove(at);
            }
            None => gone.push(line),
        }
    }
    if gone.is_empty() && left.is_empty() {
        out.push(format!("{what} was reordered; keep it as it is"));
        return;
    }
    for (label, lines) in [("removed", &gone), ("added", &left)] {
        if lines.is_empty() {
            continue;
        }
        let listed: Vec<String> = lines.iter().take(SHOWN_LINES).map(|l| format!("\"{}\"", shorten(l))).collect();
        let more = lines.len().saturating_sub(SHOWN_LINES);
        let tail = if more > 0 { format!(" and {more} more") } else { String::new() };
        out.push(format!("{what} changed; {label}: {}{tail}", listed.join("; ")));
    }
}

// ------------------------------------------------------------- scanning the text

/// What the parser sees of a mission file, line by line.
struct Scan<'a> {
    lines: Vec<&'a str>,
    /// How many lines the front matter takes, its two `---` lines included; 0 if there is none.
    front_len: usize,
    /// Indexes of the phase lines (not those inside a code fence).
    phases: Vec<usize>,
}

/// Finds the front matter and the phase lines the way `nk-spec` does.
fn scan(text: &str) -> Scan<'_> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().collect();
    let mut front_len = 0;
    if lines.first().is_some_and(|l| l.trim() == "---")
        && let Some(close) = lines.iter().skip(1).position(|l| l.trim() == "---").map(|p| p + 1)
    {
        front_len = close + 1;
    }
    let mut phases = Vec::new();
    let mut in_fence = false;
    for (at, line) in lines.iter().enumerate().skip(front_len) {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence && is_phase_line(trimmed) {
            phases.push(at);
        }
    }
    Scan { lines, front_len, phases }
}

/// The front matter's lines and every other line that is not a phase line, without blank lines
/// and trailing spaces.
fn split_text(text: &str) -> (Vec<String>, Vec<String>) {
    let scan = scan(text);
    let clean = |line: &&str| -> Option<String> {
        let line = line.trim_end();
        (!line.is_empty()).then(|| line.to_string())
    };
    let front = scan.lines[..scan.front_len].iter().filter_map(clean).collect();
    let body = scan
        .lines
        .iter()
        .enumerate()
        .skip(scan.front_len)
        .filter(|(at, _)| !scan.phases.contains(at))
        .filter_map(|(_, line)| clean(line))
        .collect();
    (front, body)
}

/// True for a line that starts `PHASE:` in any letter case.
fn is_phase_line(trimmed: &str) -> bool {
    trimmed.get(..5).is_some_and(|k| k.eq_ignore_ascii_case("phase")) && trimmed[5..].trim_start().starts_with(':')
}

/// One piece of a phase line: its key in upper case and its text, which starts at the `|` that
/// begins it (except the first piece).
struct Piece {
    key: String,
    text: String,
}

/// Cuts a phase line at each ` | KEY:` for a known key. A `|` followed by anything else stays in
/// the text, so a check such as `cargo test | tail` survives.
fn pieces(line: &str) -> Vec<Piece> {
    let mut starts = vec![0];
    for (at, c) in line.char_indices() {
        if c != '|' {
            continue;
        }
        let rest = line[at + 1..].trim_start();
        let Some(end) = rest.find(|c: char| !c.is_ascii_alphabetic()) else { continue };
        if end > 0 && rest[end..].trim_start().starts_with(':') && KEYS.contains(&rest[..end].to_ascii_uppercase().as_str()) {
            starts.push(at);
        }
    }
    let ends: Vec<usize> = starts.iter().skip(1).copied().chain(std::iter::once(line.len())).collect();
    starts
        .iter()
        .zip(ends)
        .map(|(&start, end)| {
            let text = &line[start..end];
            let body = text.strip_prefix('|').unwrap_or(text);
            let key = body.split_once(':').map_or(body, |(k, _)| k).trim().to_ascii_uppercase();
            Piece { key, text: text.to_string() }
        })
        .collect()
}

/// The value after `KEY:` in a piece.
fn value_of(piece: &Piece) -> &str {
    let body = piece.text.strip_prefix('|').unwrap_or(&piece.text);
    body.split_once(':').map_or("", |(_, v)| v).trim()
}

/// A phase name the way `nk-spec` turns it into an id.
fn phase_id(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase()
}

// --------------------------------------------------------- the additions reply

/// What the worker asks to add to one phase.
pub(crate) struct Addition {
    id: String,
    checks: Vec<String>,
    kind: Option<String>,
}

/// Reads a reply block as additions. `Ok(None)` means it is not that shape (it has no phase
/// lines, or a phase line carries an `OBJECTIVE`) and is to be read as a whole mission file.
pub(crate) fn additions(block: &str) -> Result<Option<Vec<Addition>>, String> {
    let scan = scan(block);
    if scan.phases.is_empty() {
        return Ok(None);
    }
    let mut out: Vec<Addition> = Vec::new();
    for &at in &scan.phases {
        let parts = pieces(scan.lines[at].trim());
        if parts.iter().any(|p| p.key == "OBJECTIVE") {
            return Ok(None);
        }
        let id = phase_id(parts.first().map(value_of).unwrap_or_default());
        let mut addition = Addition { id: id.clone(), checks: Vec::new(), kind: None };
        for part in parts.iter().skip(1) {
            match part.key.as_str() {
                "CHECK" => addition.checks.push(value_of(part).to_string()),
                "KIND" => addition.kind = Some(value_of(part).to_string()),
                other => {
                    return Err(format!(
                        "phase `{id}`: an additions line may carry only CHECK and KIND, not {other}. Everything else is kept \
                         from the original; to change nothing but add checks, answer with `PHASE: <id> | CHECK: <command>` lines"
                    ));
                }
            }
        }
        out.push(addition);
    }
    Ok(Some(out))
}

/// Puts the additions into the original text: each named phase's line gets the new `CHECK`s at
/// the end, and a new `KIND` replaces the one it had. Every other line is copied as it is.
pub(crate) fn splice(original: &str, additions: &[Addition]) -> Result<String, String> {
    let scan = scan(original);
    let ids: Vec<String> = scan
        .phases
        .iter()
        .map(|&at| phase_id(pieces(scan.lines[at].trim()).first().map(value_of).unwrap_or_default()))
        .collect();
    for addition in additions {
        if !ids.contains(&addition.id) {
            return Err(format!(
                "`{}` is not a phase of this mission; the phases are: {}",
                addition.id,
                ids.join(", ")
            ));
        }
    }
    let mut lines: Vec<String> = scan.lines.iter().map(|l| l.to_string()).collect();
    for (&at, id) in scan.phases.iter().zip(&ids) {
        let mut parts = pieces(scan.lines[at].trim());
        let mut changed = false;
        for addition in additions.iter().filter(|a| &a.id == id) {
            if addition.kind.is_some() {
                parts.retain(|p| p.key != "KIND");
            }
            changed = true;
            for check in &addition.checks {
                parts.push(Piece { key: "CHECK".to_string(), text: format!(" | CHECK: {check}") });
            }
            if let Some(kind) = &addition.kind {
                parts.push(Piece { key: "KIND".to_string(), text: format!(" | KIND: {kind}") });
            }
        }
        if changed {
            lines[at] = parts.iter().map(|p| p.text.as_str()).collect::<String>();
        }
    }
    Ok(format!("{}\n", lines.join("\n")))
}

// ----------------------------------------------------------------- the prompt

const ADOPT_RULES: &str = "\
## What to do

The mission above was written for an older system. Its phases say what must be true in the prose of each objective, and none has a machine-checkable `CHECK`. Give each WORK phase the `CHECK:` lines its objective calls for, and set the right `KIND` for each phase. Change nothing else: the phase ids, objectives (word for word), personas, skills, dependencies, tiers, runtimes, limits, the front matter and the text around the phase lines must all stay as they are. Do not add, remove or reorder phases.

Rules for the checks:

1. Each check is a real command, run from the repo root, that FAILS before the work and PASSES after it. It needs no person, no secret, no network and no deploy. Where the objective is about code, use the repo's own test, lint and build commands (look in the README, Makefile, justfile, package.json, Cargo.toml, CI files and scripts) and prefer narrow ones (one package, one test file) that prove the same thing. A check that already passes today, or that cannot fail (`true`, `echo`, `exit 0`), proves nothing.
2. A phase whose result is a written document gets checks that the file exists AND has the parts the objective lists (`test -s NOTES.md && grep -q '## Recommendation' NOTES.md`).
3. Never make up a check for something the objective does not state. When all that can be checked is that a file exists, use that check; the person reading the result is told which phases are in that position.
4. Success conditions in an objective (often after the words \"Success =\") are what the checks are for: cover each one a command can check. The ones no command can check (a person's judgement, the outside world) get no check; do not invent one.
5. When an objective names a command and says it must exit 0 or pass (\"`./scripts/verify.sh` exits 0\", \"`make gate` passes\", \"is green\"; often after \"Check\", \"Success =\", \"Done =\" or \"Proof\"), that command is a check, written word for word, IN ADDITION to any narrower checks you add. Narrower checks (one test suite, the linter) do not stand in for the command the objective names: it is the person's own definition of done. A command the objective only mentions (\"run `cargo fmt` first\", \"do not use `npm install`\") is not a check.
6. An old-style review phase (it depends on a work phase and its objective is to judge that work, reading the diff or the files) becomes `KIND: review` and needs no checks. A phase that is really work (it writes a document or a file that others use, even when its persona says reviewer) stays work, with checks on what it writes.
7. A worker on the new system is confined to its workspace: it cannot push, open pull requests, deploy, send messages or change the tracker, and the engine makes the commits. Do not write checks for those things.
8. A worker on the new system cannot commit, make or switch branches, stash or tag either: it is told not to and its sandbox denies it. The engine makes one commit per attempt, and a person's `nk deliver --merge` makes the commit that is kept. Do not write checks about commits or the state of git (the number of commits, a commit message, `git status` being clean, a branch name, a tag, a stash): they would fail or prove nothing. If an objective asks for those things, leave that part without a check; the person is told.
9. Do not do the work yourself. You cannot edit the repo; read it.
";

const ADOPT_OUTPUT_RULES: &str = "\
## How to answer

You may explain your thinking briefly, but END your final message with ONE fenced block holding only the additions, one line per phase that needs a check or a different kind:

```markdown
PHASE: build | CHECK: cargo test -p parser | CHECK: lint=cargo clippy -p parser -- -D warnings
PHASE: review | KIND: review
```

A line names the phase by its id and carries only `CHECK:` and `KIND:`. The engine merges these lines into the original, so nothing else can change; do not repeat the objective or any other key. A phase that needs no change has no line. Nothing after the closing fence.

(Answering with the whole mission file also works, if every phase line and every other line is kept exactly as it was, with only the checks added and `KIND` set. The whole file is long, and your final message keeps only its last 8,000 characters, so prefer the additions.)
";

/// The full prompt. Pure. `repo` is the absolute repo path when there is one; `rejection` is why
/// the previous try was not accepted, when this is a retry.
pub(crate) fn build_prompt(request: &AdoptRequest, repo: Option<&Path>, rejection: Option<&Rejection>) -> String {
    let mut out = String::new();
    out.push_str("You are adopting a mission written for an older orchestrator onto the Nanika engine, which hands each phase to an agent and accepts it only when its checks pass.\n\n");
    out.push_str(&format!("## The mission as it is ({})\n\n----- mission file -----\n", request.path.display()));
    out.push_str(request.text.trim_end());
    out.push_str("\n----- end of mission file -----\n\n## Where the work happens\n\n");
    match repo {
        Some(path) => out.push_str(&format!(
            "The repository is at `{}`, and you are running inside it (read-only). Checks run from its root.\n\n",
            path.display()
        )),
        None => out.push_str("There is no repository for this mission. Checks run from the mission's own workspace folder, which starts empty.\n\n"),
    }
    if !request.personas.is_empty() {
        out.push_str(&format!(
            "Personas that exist (for your information; personas stay as they are): {}.\n\n",
            request.personas.join(", ")
        ));
    }
    out.push_str(prompt::FORMAT_GUIDE);
    out.push('\n');
    out.push_str(ADOPT_RULES);
    out.push('\n');
    out.push_str(ADOPT_OUTPUT_RULES);
    if let Some(rejection) = rejection {
        out.push_str("\n## Your previous reply was not accepted\n\n");
        out.push_str(&format!("The problem: {}\n\n", rejection.error.trim()));
        out.push_str("Your previous reply was (between the markers):\n\n----- previous reply -----\n");
        out.push_str(prompt::tail(&rejection.reply, prompt::REPLY_KEPT_CHARS));
        out.push_str("\n----- end of previous reply -----\n\nFix that problem and answer again, ending with the corrected block.\n");
    }
    out
}
