//! Reads Nanika mission files into [`MissionSpec`] and writes them back.
//!
//! A mission is a Markdown file: optional `---` front matter, free text, and one line per
//! phase:
//!
//! ```text
//! PHASE: build | OBJECTIVE: Add the parser | PERSONA: senior-backend-engineer | DEPENDS: plan | CHECK: cargo test -p parser
//! ```
//!
//! The entry points are [`parse_mission`], [`load_mission`] and [`render_mission`]. Every
//! problem comes back as a [`Fault`] of kind `Invalid` whose message names the file and line.
//!
//! [`parse_mission_lenient`] and [`load_mission_lenient`] read a mission that is allowed to
//! have work phases with no `CHECK` (one written for the old orchestrator) and say which they
//! are. Every other rule is the same.
#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod shell;

use nk_core::{CheckSpec, Fault, MissionSpec, Outcome, PhaseId, PhaseKind, PhaseSpec, Runtime, Tier};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// How long a check may run when the mission line does not say. There is no per-check syntax.
const DEFAULT_CHECK_TIMEOUT_SECS: u64 = 600;

/// Keys a phase line understands, in upper case.
const PHASE_KEYS: [&str; 11] =
    ["PHASE", "OBJECTIVE", "PERSONA", "SKILLS", "DEPENDS", "CHECK", "TIER", "RUNTIME", "ATTEMPTS", "TIMEOUT", "KIND"];

/// Keys that older mission files carry. They are read and dropped, never an error.
const LEGACY_KEYS: [&str; 4] = ["EXPECTED", "PRIORITY", "ROLE", "NOTES"];

// ------------------------------------------------------------------ public API

/// Reads the mission file at `path`. See [`parse_mission`] for the rules.
pub fn load_mission(path: &Path) -> Outcome<MissionSpec> {
    let text = read_mission_file(path)?;
    parse_mission(&text, path)
}

/// Parses mission text. `source_path` is the file the text came from: a relative `repo` is
/// resolved against its folder, and it is named in every error message.
///
/// Phases come out ordered so every dependency precedes its dependents; where the file
/// order already satisfies that, it is kept.
///
/// Every check runs under the shell: its text, trimmed, becomes the argv
/// `["bash", "-o", "pipefail", "-c", text]`, so environment assignments, `$VARIABLES`, globs,
/// `&` and pipes all work as written and a pipe fails when any command in it fails. The text
/// is not parsed, so a syntax error in it shows up when the check runs. An empty check is an
/// error.
pub fn parse_mission(text: &str, source_path: &Path) -> Outcome<MissionSpec> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    parse_with_home(text, source_path, home.as_deref())
}

/// A work phase that has no `CHECK`, and the line it was written on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UncheckedPhase {
    pub id: PhaseId,
    /// The 1-based line of the `PHASE:` line in the file, as in every error message.
    pub line: usize,
}

/// A mission read by [`parse_mission_lenient`].
#[derive(Clone, Debug, PartialEq)]
pub struct LenientMission {
    /// The mission exactly as [`parse_mission`] would give it, except that work phases with no
    /// check are allowed. `allow_unchecked` stays as the front matter wrote it.
    pub spec: MissionSpec,
    /// Every work phase that has no `CHECK`, whether or not the mission allows that, in the
    /// order the phases are written in the file (not the dependency order of `spec.phases`).
    pub unchecked: Vec<UncheckedPhase>,
}

/// Reads the mission file at `path` leniently. See [`parse_mission_lenient`].
pub fn load_mission_lenient(path: &Path) -> Outcome<LenientMission> {
    let text = read_mission_file(path)?;
    parse_mission_lenient(&text, path)
}

/// Like [`parse_mission`], except that a work phase with no `CHECK` is not an error: the
/// mission comes back together with the list of those phases (ids and line numbers).
///
/// Everything else is the same rule with the same message: duplicate ids, unknown or circular
/// dependencies, a review with nothing to review, bad values, no phases at all. A mission with
/// such a fault is refused here too, and an error that comes after a phase with no check is
/// now reported (a strict read would have stopped at the missing check first).
///
/// This is for reading a mission that was written before checks existed, to find out what
/// needs adding; such a mission cannot be run until it has them.
pub fn parse_mission_lenient(text: &str, source_path: &Path) -> Outcome<LenientMission> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    parse_lenient_with_home(text, source_path, home.as_deref())
}

fn read_mission_file(path: &Path) -> Outcome<String> {
    std::fs::read_to_string(path).map_err(|e| Fault::io(format!("cannot read mission file {}: {e}", path.display())))
}

/// Writes a mission back in the file format, so that parsing the result (at any path)
/// gives the same spec again. This holds for any spec `parse_mission` produced; a
/// hand-built one needs an absolute `repo`, one-line text, and checks with the default
/// timeout and a name like `tests` or `check-1`.
///
/// Only checks the parser produced round-trip exactly: a `bash -o pipefail -c` check is
/// written as its script. An older `["sh", "-c", script]` check is written the same way and so
/// reads back as the `bash` form. Any other hand-built argv is written as its shell-quoted
/// words, which reads back as a bash check that runs the same command, not as the same argv.
pub fn render_mission(spec: &MissionSpec) -> String {
    let mut out = String::from("---\n");
    out.push_str(&format!("title: {}\n", front_value(&spec.title)));
    if let Some(repo) = &spec.repo {
        out.push_str(&format!("repo: {}\n", front_value(&repo.to_string_lossy())));
    }
    if let Some(base) = &spec.base {
        out.push_str(&format!("base: {}\n", front_value(base)));
    }
    if spec.allow_unchecked {
        out.push_str("allow_unchecked: true\n");
    }
    out.push_str("---\n\n");
    for phase in &spec.phases {
        out.push_str(&render_phase(phase));
        out.push('\n');
    }
    out
}

/// Text a model or a person wrote, made safe to put in the value of a phase line: every line break and run of
/// whitespace becomes one space and every `|` becomes `¦`, so that what is read back from the file has exactly the phases, the
/// checks and the keys the writer put there. A `|` followed by a key name would begin that key (a `CHECK:` is a shell command), and a
/// line break could begin a line that reads as a phase of its own.
pub fn phase_line_text(text: &str) -> String {
    one_line(text).replace('|', "\u{a6}")
}

// ------------------------------------------------------------------- rendering

fn render_phase(phase: &PhaseSpec) -> String {
    let mut parts = vec![format!("PHASE: {}", phase.id), format!("OBJECTIVE: {}", one_line(&phase.objective))];
    if let Some(persona) = &phase.persona {
        parts.push(format!("PERSONA: {persona}"));
    }
    if !phase.skills.is_empty() {
        parts.push(format!("SKILLS: {}", phase.skills.join(",")));
    }
    if !phase.depends.is_empty() {
        let ids: Vec<&str> = phase.depends.iter().map(PhaseId::as_str).collect();
        parts.push(format!("DEPENDS: {}", ids.join(",")));
    }
    for check in &phase.checks {
        parts.push(format!("CHECK: {}={}", check.name, shell::argv_to_command(&check.argv)));
    }
    if let Some(tier) = phase.tier {
        parts.push(format!("TIER: {}", tier_name(tier)));
    }
    if let Some(runtime) = phase.runtime {
        parts.push(format!("RUNTIME: {}", runtime_name(runtime)));
    }
    if let Some(attempts) = phase.max_attempts {
        parts.push(format!("ATTEMPTS: {attempts}"));
    }
    if let Some(timeout) = phase.timeout_secs {
        parts.push(format!("TIMEOUT: {timeout}"));
    }
    // Always explicit, so a reader never has to know the default rule.
    parts.push(format!("KIND: {}", kind_name(phase.kind)));
    parts.join(" | ")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Front matter values lose one pair of surrounding quotes when read, so a value that
/// itself starts and ends with the same quote gets an extra pair here.
fn front_value(value: &str) -> String {
    if strip_quotes(value) != value { format!("\"{value}\"") } else { value.to_string() }
}

fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Quick => "quick",
        Tier::Work => "work",
        Tier::Think => "think",
        Tier::Apex => "apex",
    }
}

fn runtime_name(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Claude => "claude",
        Runtime::Codex => "codex",
    }
}

fn kind_name(kind: PhaseKind) -> &'static str {
    match kind {
        PhaseKind::Work => "work",
        PhaseKind::Review => "review",
    }
}

// --------------------------------------------------------------------- parsing

/// Everything the front matter can say.
#[derive(Default)]
struct Front {
    title: Option<String>,
    repo: Option<PathBuf>,
    base: Option<String>,
    allow_unchecked: bool,
}

/// A phase plus where it was written, kept until dependencies are checked.
struct Parsed {
    line: usize,
    phase: PhaseSpec,
}

fn parse_with_home(text: &str, source: &Path, home: Option<&Path>) -> Outcome<MissionSpec> {
    parse_inner(text, source, home, false)
        .map(|mission| mission.spec)
        .map_err(|message| Fault::invalid(format!("{}: {message}", source.display())))
}

fn parse_lenient_with_home(text: &str, source: &Path, home: Option<&Path>) -> Outcome<LenientMission> {
    parse_inner(text, source, home, true).map_err(|message| Fault::invalid(format!("{}: {message}", source.display())))
}

/// Reads a mission. When `lenient` is set a work phase with no check is allowed; either way
/// the ones that have none are listed in the result.
fn parse_inner(text: &str, source: &Path, home: Option<&Path>, lenient: bool) -> Result<LenientMission, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().collect();

    let mut front = Front::default();
    let mut body_start = 0;
    if lines.first().is_some_and(|l| l.trim() == "---") {
        let close = lines
            .iter()
            .skip(1)
            .position(|l| l.trim() == "---")
            .map(|p| p + 1)
            .ok_or("line 1: the front matter opens with `---` but is never closed")?;
        front = parse_front(&lines[1..close], source, home)?;
        body_start = close + 1;
    }

    let mut heading: Option<String> = None;
    let mut in_fence = false;
    let mut parsed: Vec<Parsed> = Vec::new();
    let mut unchecked: Vec<UncheckedPhase> = Vec::new();
    let mut first_line_of: HashMap<PhaseId, usize> = HashMap::new();

    for (offset, raw) in lines[body_start..].iter().enumerate() {
        let line_no = body_start + offset + 1;
        let trimmed = raw.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if heading.is_none()
            && let Some(h) = trimmed.strip_prefix("# ")
        {
            heading = Some(clean_heading(h));
        }
        if !is_phase_line(trimmed) {
            continue;
        }
        let phase = parse_phase_line(trimmed, line_no, front.allow_unchecked || lenient)?;
        if let Some(first) = first_line_of.get(&phase.id) {
            return Err(format!("line {line_no}: duplicate phase id `{}` (first defined on line {first})", phase.id));
        }
        first_line_of.insert(phase.id.clone(), line_no);
        if phase.kind == PhaseKind::Work && phase.checks.is_empty() {
            unchecked.push(UncheckedPhase { id: phase.id.clone(), line: line_no });
        }
        parsed.push(Parsed { line: line_no, phase });
    }

    if parsed.is_empty() {
        return Err("the mission has no `PHASE:` lines".to_string());
    }
    check_dependencies(&parsed, &first_line_of)?;
    for p in &parsed {
        if p.phase.kind == PhaseKind::Review && p.phase.depends.is_empty() {
            return Err(format!(
                "line {}: review phase `{}` has no DEPENDS; a review needs work to read",
                p.line, p.phase.id
            ));
        }
    }

    let title = front
        .title
        .or(heading)
        .or_else(|| source.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "untitled mission".to_string());
    let spec = MissionSpec {
        title,
        repo: front.repo,
        base: front.base,
        allow_unchecked: front.allow_unchecked,
        phases: sort_by_dependencies(parsed)?,
    };
    Ok(LenientMission { spec, unchecked })
}

/// Reads `key: value` lines. Unknown keys (`domain`, `status`, …) and YAML list lines are
/// ignored, because real mission files carry plenty of them.
fn parse_front(lines: &[&str], source: &Path, home: Option<&Path>) -> Result<Front, String> {
    let mut front = Front::default();
    for (i, raw) in lines.iter().enumerate() {
        let line_no = i + 2;
        if raw.starts_with(char::is_whitespace) || raw.trim_start().starts_with(['-', '#']) {
            continue;
        }
        let Some((key, value)) = raw.split_once(':') else { continue };
        let value = strip_quotes(value.trim());
        match key.trim().to_ascii_lowercase().as_str() {
            "title" if !value.is_empty() => front.title = Some(value.to_string()),
            "base" if !value.is_empty() => front.base = Some(value.to_string()),
            "repo" | "target" if !value.is_empty() => {
                // `target: repo:<path>` is the long-standing form; a bare path means the same.
                let path = value.strip_prefix("repo:").map_or(value, str::trim);
                let resolved = resolve_repo(path, source, home).map_err(|e| format!("line {line_no}: {e}"))?;
                if front.repo.as_ref().is_some_and(|existing| *existing != resolved) {
                    return Err(format!("line {line_no}: the repository is given twice with different paths"));
                }
                front.repo = Some(resolved);
            }
            "allow_unchecked" => {
                front.allow_unchecked = match value.to_ascii_lowercase().as_str() {
                    "true" => true,
                    "false" | "" => false,
                    other => return Err(format!("line {line_no}: allow_unchecked must be true or false, not `{other}`")),
                };
            }
            _ => {}
        }
    }
    Ok(front)
}

/// Expands a leading `~` and anchors a relative path at the mission file's folder.
fn resolve_repo(value: &str, source: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    let path = if value == "~" || value.starts_with("~/") {
        let home = home.ok_or("the repository path starts with `~` but HOME is not set")?;
        home.join(value.trim_start_matches('~').trim_start_matches('/'))
    } else if value.starts_with('~') {
        return Err(format!("`{value}`: only `~` and `~/...` are understood, not another user's home"));
    } else {
        PathBuf::from(value)
    };
    if path.is_absolute() {
        return Ok(path);
    }
    Ok(source.parent().map_or(path.clone(), |dir| dir.join(&path)))
}

fn strip_quotes(value: &str) -> &str {
    for quote in ['"', '\''] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return &value[1..value.len() - 1];
        }
    }
    value
}

/// A `# Mission: Do the thing` heading becomes the title `Do the thing`.
fn clean_heading(heading: &str) -> String {
    let heading = heading.trim();
    match heading.get(..8) {
        Some(prefix) if prefix.eq_ignore_ascii_case("mission:") => heading[8..].trim().to_string(),
        _ => heading.to_string(),
    }
}

/// True for a line that starts `PHASE:` in any letter case.
fn is_phase_line(trimmed: &str) -> bool {
    trimmed.get(..5).is_some_and(|k| k.eq_ignore_ascii_case("phase")) && trimmed[5..].trim_start().starts_with(':')
}

/// One piece of a phase line: an upper-case key and its trimmed value.
struct Field {
    key: String,
    value: String,
}

/// Cuts a phase line into fields at each ` | KEY:`. A `|` that is not followed by a known
/// key stays in the text, so a check like `cargo test | tail` survives.
fn split_fields(line: &str, line_no: usize) -> Result<Vec<Field>, String> {
    let mut bars = Vec::new();
    for (at, c) in line.char_indices() {
        if c != '|' {
            continue;
        }
        let Some(word) = key_word(&line[at + 1..]) else { continue };
        let upper = word.to_ascii_uppercase();
        if PHASE_KEYS.contains(&upper.as_str()) || LEGACY_KEYS.contains(&upper.as_str()) {
            bars.push(at);
        } else if word.len() >= 2 && word.chars().all(|c| c.is_ascii_uppercase()) {
            return Err(format!("line {line_no}: unknown key `{word}:` (known keys: {})", PHASE_KEYS.join(", ")));
        }
    }
    let starts = std::iter::once(0).chain(bars.iter().map(|b| b + 1));
    let ends = bars.iter().copied().chain(std::iter::once(line.len()));
    let mut fields = Vec::new();
    for (start, end) in starts.zip(ends) {
        let segment = &line[start..end];
        let (key, value) = segment.split_once(':').unwrap_or((segment, ""));
        fields.push(Field { key: key.trim().to_ascii_uppercase(), value: value.trim().to_string() });
    }
    Ok(fields)
}

/// The letters before a `:` at the start of `rest`, if that is what `rest` starts with.
fn key_word(rest: &str) -> Option<&str> {
    let rest = rest.trim_start();
    let end = rest.find(|c: char| !c.is_ascii_alphabetic())?;
    (end > 0 && rest[end..].trim_start().starts_with(':')).then(|| &rest[..end])
}

fn parse_phase_line(line: &str, line_no: usize, allow_unchecked: bool) -> Result<PhaseSpec, String> {
    let fields = split_fields(line, line_no)?;
    let at = |msg: String| format!("line {line_no}: {msg}");

    let name = fields.first().map(|f| f.value.as_str()).unwrap_or_default();
    let id = phase_id(name).map_err(&at)?;

    let mut seen: Vec<&str> = Vec::new();
    let mut objective = None;
    let mut persona = None;
    let mut skills = Vec::new();
    let mut depends: Vec<PhaseId> = Vec::new();
    let mut checks: Vec<CheckSpec> = Vec::new();
    let (mut tier, mut runtime, mut kind, mut max_attempts, mut timeout_secs) = (None, None, None, None, None);

    for field in fields.iter().skip(1) {
        let key = field.key.as_str();
        if LEGACY_KEYS.contains(&key) {
            continue;
        }
        if key != "CHECK" {
            if seen.contains(&key) {
                return Err(at(format!("`{key}` is given twice in phase `{id}`")));
            }
            seen.push(key);
        }
        let value = field.value.as_str();
        let bad = |what: &str, e: String| at(format!("bad {what} `{value}` in phase `{id}`: {e}"));
        match key {
            "OBJECTIVE" => objective = Some(value.to_string()),
            "PERSONA" => persona = Some(value.to_string()).filter(|p| !p.is_empty()),
            "SKILLS" => skills = comma_list(value),
            "DEPENDS" => {
                for dep in comma_list(value) {
                    let dep = phase_id(&dep).map_err(|e| bad("DEPENDS entry", e))?;
                    if dep == id {
                        return Err(at(format!("phase `{id}` depends on itself")));
                    }
                    if !depends.contains(&dep) {
                        depends.push(dep);
                    }
                }
            }
            "CHECK" => checks.push(parse_check(value, checks.len() + 1).map_err(|e| bad("CHECK", e))?),
            "TIER" => tier = Some(parse_tier(value).map_err(|e| bad("TIER", e))?),
            "RUNTIME" => runtime = Some(parse_runtime(value).map_err(|e| bad("RUNTIME", e))?),
            "KIND" => kind = Some(parse_kind(value).map_err(|e| bad("KIND", e))?),
            "ATTEMPTS" => max_attempts = Some(parse_attempts(value).map_err(|e| bad("ATTEMPTS", e))?),
            "TIMEOUT" => timeout_secs = Some(parse_timeout(value).map_err(|e| bad("TIMEOUT", e))?),
            _ => {}
        }
    }

    let objective = objective.filter(|o| !o.is_empty()).ok_or_else(|| at(format!("phase `{id}` has no OBJECTIVE")))?;
    for (i, check) in checks.iter().enumerate() {
        if checks[..i].iter().any(|earlier| earlier.name == check.name) {
            return Err(at(format!("phase `{id}` has two checks named `{}`", check.name)));
        }
    }
    let reviewer = persona.as_deref().is_some_and(|p| p.to_lowercase().contains("review"));
    let default_kind = if reviewer && !depends.is_empty() { PhaseKind::Review } else { PhaseKind::Work };
    let kind = kind.unwrap_or(default_kind);
    if kind == PhaseKind::Work && checks.is_empty() && !allow_unchecked {
        return Err(at(format!(
            "work phase `{id}` has no CHECK; add one, or set `allow_unchecked: true` in the front matter"
        )));
    }
    Ok(PhaseSpec { id, kind, objective, persona, skills, depends, runtime, tier, checks, max_attempts, timeout_secs })
}

/// A phase name lowercased with runs of spaces turned into `-`.
fn phase_id(name: &str) -> Result<PhaseId, String> {
    let id = name.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase();
    if id.is_empty() {
        return Err("the phase name is empty".to_string());
    }
    if !id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') {
        return Err(format!("`{name}` is not a valid phase name: use letters, digits, `-` and `_`"));
    }
    Ok(PhaseId(id))
}

fn comma_list(value: &str) -> Vec<String> {
    value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// `name=command` is a named check; anything else is `check-<position>`. A name starts with
/// a lower-case letter, so `CI=1 cargo test` is a command, not a check called `CI`.
fn parse_check(value: &str, position: usize) -> Result<CheckSpec, String> {
    let (name, command) = match value.split_once('=') {
        Some((name, rest)) if is_check_name(name) => (name.to_string(), rest),
        _ => (format!("check-{position}"), value),
    };
    let argv = shell::command_to_argv(command)?;
    Ok(CheckSpec { name, argv, timeout_secs: DEFAULT_CHECK_TIMEOUT_SECS })
}

fn is_check_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn parse_tier(value: &str) -> Result<Tier, String> {
    match value.to_ascii_lowercase().as_str() {
        "quick" => Ok(Tier::Quick),
        "work" => Ok(Tier::Work),
        "think" => Ok(Tier::Think),
        "apex" => Ok(Tier::Apex),
        _ => Err("expected quick, work, think or apex".to_string()),
    }
}

fn parse_runtime(value: &str) -> Result<Runtime, String> {
    match value.to_ascii_lowercase().as_str() {
        "claude" => Ok(Runtime::Claude),
        "codex" => Ok(Runtime::Codex),
        _ => Err("expected claude or codex".to_string()),
    }
}

fn parse_kind(value: &str) -> Result<PhaseKind, String> {
    match value.to_ascii_lowercase().as_str() {
        "work" => Ok(PhaseKind::Work),
        "review" => Ok(PhaseKind::Review),
        _ => Err("expected work or review".to_string()),
    }
}

fn parse_attempts(value: &str) -> Result<u32, String> {
    match value.parse::<u32>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err("expected a whole number of at least 1".to_string()),
    }
}

/// Whole seconds, or a number with a unit: `900`, `90s`, `45m`, `2h`.
fn parse_timeout(value: &str) -> Result<u64, String> {
    let (digits, unit) = match value.char_indices().last() {
        Some((at, 's')) => (&value[..at], 1),
        Some((at, 'm')) => (&value[..at], 60),
        Some((at, 'h')) => (&value[..at], 3600),
        _ => (value, 1),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .filter(|secs| *secs >= 1)
        .ok_or_else(|| "expected seconds, or a number ending in s, m or h, above zero".to_string())
}

// ------------------------------------------------------------------ dependencies

/// Every dependency must name a phase in the file.
fn check_dependencies(parsed: &[Parsed], known: &HashMap<PhaseId, usize>) -> Result<(), String> {
    for p in parsed {
        for dep in &p.phase.depends {
            if !known.contains_key(dep) {
                return Err(format!(
                    "line {}: phase `{}` depends on `{dep}`, which is not a phase in this mission",
                    p.line, p.phase.id
                ));
            }
        }
    }
    Ok(())
}

/// Puts dependencies first. It repeatedly takes the first phase, in file order, whose
/// dependencies are all placed already; if none is ready, what is left contains a cycle.
fn sort_by_dependencies(parsed: Vec<Parsed>) -> Result<Vec<PhaseSpec>, String> {
    let mut remaining = parsed;
    let mut placed: Vec<PhaseSpec> = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let ready =
            remaining.iter().position(|p| p.phase.depends.iter().all(|d| placed.iter().any(|done| done.id == *d)));
        match ready {
            Some(i) => placed.push(remaining.remove(i).phase),
            None => return Err(describe_cycle(&remaining)),
        }
    }
    Ok(placed)
}

/// Every phase left over has an unplaced dependency, so walking those dependencies must
/// come back to a phase already seen: that loop is the cycle.
fn describe_cycle(stuck: &[Parsed]) -> String {
    let find = |id: &PhaseId| stuck.iter().find(|p| p.phase.id == *id);
    let mut path: Vec<&Parsed> = Vec::new();
    let mut current = stuck.first();
    while let Some(p) = current {
        if let Some(start) = path.iter().position(|q| q.phase.id == p.phase.id) {
            let names: Vec<&str> = path[start..].iter().map(|q| q.phase.id.as_str()).collect();
            return format!(
                "line {}: dependency cycle: {} -> {}",
                path[start].line,
                names.join(" -> "),
                names.first().copied().unwrap_or_default()
            );
        }
        path.push(p);
        current = p.phase.depends.iter().find_map(find);
    }
    "dependency cycle among the remaining phases".to_string()
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod lenient_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "/missions/m.md";

    fn parse(text: &str) -> MissionSpec {
        parse_mission(text, Path::new(AT)).unwrap_or_else(|e| panic!("{e}\n{text}"))
    }

    fn fail(text: &str) -> String {
        match parse_mission(text, Path::new(AT)) {
            Ok(spec) => panic!("expected an error, got {spec:?}"),
            Err(fault) => {
                assert_eq!(fault.kind, nk_core::FaultKind::Invalid);
                fault.message
            }
        }
    }

    fn ids(spec: &MissionSpec) -> Vec<&str> {
        spec.phases.iter().map(|p| p.id.as_str()).collect()
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    /// The argv every check text becomes.
    fn bash(script: &str) -> Vec<String> {
        strings(&["bash", "-o", "pipefail", "-c", script])
    }

    // ---- the format

    #[test]
    fn a_full_phase_line_fills_every_field() {
        let spec = parse(
            "PHASE: plan | OBJECTIVE: Plan it | CHECK: true\n\
             PHASE: build | OBJECTIVE: Add the parser | PERSONA: senior-backend-engineer | SKILLS: a,b | DEPENDS: plan | \
             CHECK: cargo test -p parser | CHECK: tests=cargo test --all | TIER: work | RUNTIME: codex | ATTEMPTS: 3 | \
             TIMEOUT: 900 | KIND: review\n",
        );
        let build = &spec.phases[1];
        assert_eq!(build.id, PhaseId::from("build"));
        assert_eq!(build.kind, PhaseKind::Review);
        assert_eq!(build.objective, "Add the parser");
        assert_eq!(build.persona.as_deref(), Some("senior-backend-engineer"));
        assert_eq!(build.skills, strings(&["a", "b"]));
        assert_eq!(build.depends, vec![PhaseId::from("plan")]);
        assert_eq!(build.tier, Some(Tier::Work));
        assert_eq!(build.runtime, Some(Runtime::Codex));
        assert_eq!(build.max_attempts, Some(3));
        assert_eq!(build.timeout_secs, Some(900));
        assert_eq!(build.checks.len(), 2);
    }

    #[test]
    fn keys_are_case_insensitive_and_any_order() {
        let spec = parse("phase: Go | check: true | Objective: Do it | tier: QUICK | runtime: Claude\n");
        let phase = &spec.phases[0];
        assert_eq!(phase.objective, "Do it");
        assert_eq!(phase.tier, Some(Tier::Quick));
        assert_eq!(phase.runtime, Some(Runtime::Claude));
    }

    #[test]
    fn phase_ids_are_lowercased_with_spaces_turned_to_dashes() {
        let spec = parse("PHASE: Build The  Parser | OBJECTIVE: x | CHECK: true\n");
        assert_eq!(ids(&spec), ["build-the-parser"]);
    }

    #[test]
    fn dependency_names_are_normalised_like_ids() {
        let spec = parse("PHASE: A B | OBJECTIVE: x | CHECK: true\nPHASE: c | OBJECTIVE: y | CHECK: true | DEPENDS: A B\n");
        assert_eq!(spec.phases[1].depends, vec![PhaseId::from("a-b")]);
    }

    #[test]
    fn checks_are_named_by_position_unless_written_name_equals_command() {
        let spec = parse("PHASE: a | OBJECTIVE: x | CHECK: one | CHECK: tests=two | CHECK: three\n");
        let names: Vec<&str> = spec.phases[0].checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["check-1", "tests", "check-3"]);
        assert!(spec.phases[0].checks.iter().all(|c| c.timeout_secs == 600));
    }

    #[test]
    fn an_environment_assignment_is_a_command_not_a_check_name() {
        let spec = parse("PHASE: a | OBJECTIVE: x | CHECK: CI=1 cargo test\n");
        assert_eq!(spec.phases[0].checks[0].name, "check-1");
        assert_eq!(spec.phases[0].checks[0].argv, bash("CI=1 cargo test"));
    }

    #[test]
    fn a_name_is_only_taken_when_it_is_a_lower_case_word_before_the_first_equals() {
        let spec = parse("PHASE: a | OBJECTIVE: x | CHECK: unit=CI=1 npm test\n");
        let check = &spec.phases[0].checks[0];
        assert_eq!(check.name, "unit");
        assert_eq!(check.argv, bash("CI=1 npm test"));
    }

    #[test]
    fn a_pipe_inside_a_check_is_not_a_field_separator() {
        let spec = parse("PHASE: a | OBJECTIVE: x | CHECK: cargo test | grep ok | TIER: quick\n");
        let check = &spec.phases[0].checks[0];
        assert_eq!(check.argv, bash("cargo test | grep ok"));
        assert_eq!(spec.phases[0].tier, Some(Tier::Quick));
    }

    #[test]
    fn a_piped_check_runs_under_bash_with_pipefail_so_a_failing_first_command_fails_it() {
        // Pins the exact argv: `cargo test | tail -5` must not pass when `cargo test` fails.
        let spec = parse("PHASE: a | OBJECTIVE: x | CHECK: tests=cargo test | tail -5\n");
        let check = &spec.phases[0].checks[0];
        assert_eq!(check.name, "tests");
        assert_eq!(check.argv, strings(&["bash", "-o", "pipefail", "-c", "cargo test | tail -5"]));
    }

    #[test]
    fn every_check_runs_under_bash_with_pipefail_even_a_plain_one() {
        let spec = parse("PHASE: a | OBJECTIVE: x | CHECK: cargo test -p parser\n");
        assert_eq!(spec.phases[0].checks[0].argv, strings(&["bash", "-o", "pipefail", "-c", "cargo test -p parser"]));
    }

    #[test]
    fn commands_people_naturally_write_get_a_shell() {
        // Without a shell: the assignment would be argv[0], `$HOME` and `*.js` would not
        // expand, and `&` would be an argument.
        for command in ["CI=1 npm test", "test -d $HOME/x", "ls dist/*.js", "server --port 80 &"] {
            let spec = parse(&format!("PHASE: a | OBJECTIVE: x | CHECK: {command}\n"));
            assert_eq!(spec.phases[0].checks[0].argv, bash(command), "{command}");
        }
    }

    #[test]
    fn quotes_and_backslashes_in_a_check_reach_the_shell_untouched() {
        let command = "grep -q 'two words' \"say \\\"hi\\\"\" a\\ b";
        let spec = parse(&format!("PHASE: a | OBJECTIVE: x | CHECK: {command}\n"));
        assert_eq!(spec.phases[0].checks[0].argv, bash(command));
    }

    #[test]
    fn shell_operators_stay_in_the_script() {
        for command in ["a && b", "a; b", "a > out", "a < in", "echo $(date)", "echo `date`"] {
            let spec = parse(&format!("PHASE: a | OBJECTIVE: x | CHECK: {command}\n"));
            assert_eq!(spec.phases[0].checks[0].argv, bash(command), "{command}");
        }
    }

    #[test]
    fn timeouts_accept_seconds_and_units() {
        let spec = parse(
            "PHASE: a | OBJECTIVE: x | CHECK: true | TIMEOUT: 90\n\
             PHASE: b | OBJECTIVE: x | CHECK: true | TIMEOUT: 45m\n\
             PHASE: c | OBJECTIVE: x | CHECK: true | TIMEOUT: 2h\n\
             PHASE: d | OBJECTIVE: x | CHECK: true | TIMEOUT: 30s\n",
        );
        let got: Vec<_> = spec.phases.iter().map(|p| p.timeout_secs).collect();
        assert_eq!(got, [Some(90), Some(2700), Some(7200), Some(30)]);
    }

    #[test]
    fn legacy_keys_from_older_missions_are_read_and_dropped() {
        let spec = parse("PHASE: a | OBJECTIVE: x | PRIORITY: 3 | EXPECTED: a file | CHECK: true | ROLE: lead\n");
        assert_eq!(spec.phases[0].objective, "x");
        assert_eq!(spec.phases[0].checks.len(), 1);
    }

    #[test]
    fn phase_lines_inside_code_fences_are_examples_not_phases() {
        let spec = parse(
            "Use this format:\n```\nPHASE: example | OBJECTIVE: not real\n```\n\
             PHASE: real | OBJECTIVE: x | CHECK: true\n",
        );
        assert_eq!(ids(&spec), ["real"]);
    }

    // ---- kind

    #[test]
    fn a_review_persona_with_dependencies_defaults_to_a_review_phase() {
        let spec = parse(
            "PHASE: a | OBJECTIVE: x | CHECK: true\n\
             PHASE: r | OBJECTIVE: look | PERSONA: staff-code-reviewer | DEPENDS: a\n",
        );
        assert_eq!(spec.phases[1].kind, PhaseKind::Review);
        assert_eq!(spec.phases[0].kind, PhaseKind::Work);
    }

    #[test]
    fn a_review_persona_without_dependencies_defaults_to_work() {
        let spec = parse("PHASE: a | OBJECTIVE: x | PERSONA: code-reviewer | CHECK: true\n");
        assert_eq!(spec.phases[0].kind, PhaseKind::Work);
    }

    #[test]
    fn an_explicit_kind_beats_the_persona_rule() {
        let spec = parse(
            "PHASE: a | OBJECTIVE: x | CHECK: true\n\
             PHASE: b | OBJECTIVE: y | PERSONA: code-reviewer | DEPENDS: a | KIND: work | CHECK: true\n",
        );
        assert_eq!(spec.phases[1].kind, PhaseKind::Work);
    }

    // ---- front matter and title

    #[test]
    fn front_matter_sets_title_repo_base_and_allow_unchecked() {
        let spec = parse(
            "---\ntitle: \"Parser work\"\nrepo: ../code\nbase: release/1\nallow_unchecked: true\ndomain: dev\ntags:\n  - x\n---\n\
             Some free text.\nPHASE: a | OBJECTIVE: x\n",
        );
        assert_eq!(spec.title, "Parser work");
        assert_eq!(spec.repo, Some(PathBuf::from("/missions/../code")));
        assert_eq!(spec.base.as_deref(), Some("release/1"));
        assert!(spec.allow_unchecked);
    }

    #[test]
    fn target_repo_form_and_bare_target_both_name_the_repository() {
        let long = parse("---\ntarget: repo:/abs/code\n---\nPHASE: a | OBJECTIVE: x | CHECK: true\n");
        let bare = parse("---\ntarget: /abs/code\n---\nPHASE: a | OBJECTIVE: x | CHECK: true\n");
        assert_eq!(long.repo, Some(PathBuf::from("/abs/code")));
        assert_eq!(bare.repo, long.repo);
    }

    #[test]
    fn a_repo_given_twice_with_different_paths_is_an_error() {
        let message = fail("---\nrepo: /a\ntarget: repo:/b\n---\nPHASE: a | OBJECTIVE: x | CHECK: true\n");
        assert!(message.contains("line 3") && message.contains("twice"), "{message}");
    }

    #[test]
    fn tilde_expands_to_home_and_relative_paths_to_the_mission_folder() {
        let home = Some(Path::new("/home/example"));
        let source = Path::new("/missions/m.md");
        assert_eq!(resolve_repo("~/code/x", source, home), Ok(PathBuf::from("/home/example/code/x")));
        assert_eq!(resolve_repo("~", source, home), Ok(PathBuf::from("/home/example")));
        assert_eq!(resolve_repo("code/x", source, home), Ok(PathBuf::from("/missions/code/x")));
        assert_eq!(resolve_repo("/abs", source, home), Ok(PathBuf::from("/abs")));
        assert!(resolve_repo("~/x", source, None).is_err());
        assert!(resolve_repo("~other/x", source, home).is_err());
    }

    #[test]
    fn the_title_falls_back_to_the_heading_then_the_file_name() {
        let heading = parse("# Mission: Fix the thing\nPHASE: a | OBJECTIVE: x | CHECK: true\n");
        assert_eq!(heading.title, "Fix the thing");
        let plain = parse("PHASE: a | OBJECTIVE: x | CHECK: true\n");
        assert_eq!(plain.title, "m");
    }

    #[test]
    fn an_unclosed_front_matter_is_an_error() {
        let message = fail("---\ntitle: x\nPHASE: a | OBJECTIVE: x | CHECK: true\n");
        assert!(message.contains("line 1") && message.contains("never closed"), "{message}");
    }

    #[test]
    fn load_mission_reads_a_file_and_resolves_repo_against_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job.md");
        std::fs::write(&path, "---\nrepo: work\n---\nPHASE: a | OBJECTIVE: x | CHECK: true\n").unwrap();
        let spec = load_mission(&path).unwrap();
        assert_eq!(spec.repo, Some(dir.path().join("work")));
        assert_eq!(spec.title, "job");
    }

    #[test]
    fn load_mission_reports_a_missing_file_as_io() {
        let dir = tempfile::tempdir().unwrap();
        let fault = load_mission(&dir.path().join("nope.md")).unwrap_err();
        assert_eq!(fault.kind, nk_core::FaultKind::Io);
    }

    // ---- ordering

    #[test]
    fn phases_are_sorted_so_dependencies_come_first_keeping_file_order_otherwise() {
        let spec = parse(
            "PHASE: c | OBJECTIVE: x | CHECK: true | DEPENDS: a\n\
             PHASE: d | OBJECTIVE: x | CHECK: true\n\
             PHASE: a | OBJECTIVE: x | CHECK: true\n\
             PHASE: b | OBJECTIVE: x | CHECK: true | DEPENDS: c,d\n",
        );
        assert_eq!(ids(&spec), ["d", "a", "c", "b"]);
    }

    #[test]
    fn a_file_already_in_order_is_left_alone() {
        let spec = parse(
            "PHASE: a | OBJECTIVE: x | CHECK: true\nPHASE: b | OBJECTIVE: x | CHECK: true | DEPENDS: a\n\
             PHASE: c | OBJECTIVE: x | CHECK: true\n",
        );
        assert_eq!(ids(&spec), ["a", "b", "c"]);
    }

    // ---- validation

    #[test]
    fn duplicate_ids_name_both_lines() {
        let message = fail("PHASE: a | OBJECTIVE: x | CHECK: true\n\nPHASE: A | OBJECTIVE: y | CHECK: true\n");
        assert!(message.contains("line 3") && message.contains("duplicate") && message.contains("line 1"), "{message}");
    }

    #[test]
    fn an_unknown_dependency_is_an_error_naming_the_line() {
        let message =
            fail("PHASE: a | OBJECTIVE: x | CHECK: true\nPHASE: b | OBJECTIVE: x | CHECK: true | DEPENDS: a, ghost\n");
        assert!(message.contains("line 2") && message.contains("`ghost`"), "{message}");
    }

    #[test]
    fn a_phase_depending_on_itself_is_an_error() {
        let message = fail("PHASE: a | OBJECTIVE: x | CHECK: true | DEPENDS: a\n");
        assert!(message.contains("line 1") && message.contains("itself"), "{message}");
    }

    #[test]
    fn a_dependency_cycle_is_an_error_that_names_the_loop() {
        let message = fail(
            "PHASE: start | OBJECTIVE: x | CHECK: true\n\
             PHASE: a | OBJECTIVE: x | CHECK: true | DEPENDS: c\n\
             PHASE: b | OBJECTIVE: x | CHECK: true | DEPENDS: a\n\
             PHASE: c | OBJECTIVE: x | CHECK: true | DEPENDS: b,start\n",
        );
        assert!(message.contains("line 2") && message.contains("cycle: a -> c -> b -> a"), "{message}");
    }

    #[test]
    fn a_mission_with_no_phases_is_an_error() {
        assert!(fail("# Just notes\nNothing to run.\n").contains("no `PHASE:` lines"));
    }

    #[test]
    fn a_work_phase_without_a_check_is_an_error_unless_the_mission_allows_it() {
        let message = fail("PHASE: a | OBJECTIVE: x\n");
        assert!(message.contains("line 1") && message.contains("no CHECK"), "{message}");
        let spec = parse("---\nallow_unchecked: true\n---\nPHASE: a | OBJECTIVE: x\n");
        assert!(spec.phases[0].checks.is_empty());
    }

    #[test]
    fn a_review_phase_without_dependencies_is_an_error() {
        let message = fail("PHASE: a | OBJECTIVE: x | KIND: review\n");
        assert!(message.contains("line 1") && message.contains("no DEPENDS"), "{message}");
    }

    #[test]
    fn bad_values_are_errors_that_name_the_line_and_the_value() {
        let cases = [
            ("TIER: huge", "TIER"),
            ("RUNTIME: gemini", "RUNTIME"),
            ("KIND: plan", "KIND"),
            ("ATTEMPTS: 0", "ATTEMPTS"),
            ("ATTEMPTS: many", "ATTEMPTS"),
            ("TIMEOUT: 0", "TIMEOUT"),
            ("TIMEOUT: soon", "TIMEOUT"),
            ("TIMEOUT: -5", "TIMEOUT"),
            ("CHECK: ", "CHECK"),
            ("CHECK: tests=", "CHECK"),
        ];
        for (field, name) in cases {
            let message = fail(&format!("# t\nPHASE: a | OBJECTIVE: x | CHECK: true | {field}\n"));
            assert!(message.contains("line 2") && message.contains(name), "{field}: {message}");
        }
    }

    #[test]
    fn a_repeated_key_a_missing_objective_and_an_unknown_key_are_errors() {
        assert!(fail("PHASE: a | OBJECTIVE: x | OBJECTIVE: y | CHECK: true\n").contains("twice"));
        assert!(fail("PHASE: a | CHECK: true\n").contains("no OBJECTIVE"));
        assert!(fail("PHASE: a | OBJECTIVE: x | CHECK: true | FLAVOUR: spicy\n").contains("unknown key `FLAVOUR:`"));
        assert!(fail("PHASE: bad/name | OBJECTIVE: x | CHECK: true\n").contains("not a valid phase name"));
        assert!(fail("PHASE: a | OBJECTIVE: x | CHECK: true | CHECK: check-1=true\n").contains("two checks named"));
    }

    // ---- round trip and realistic missions

    fn round_trips(spec: &MissionSpec) {
        let text = render_mission(spec);
        let back = parse_mission(&text, Path::new("/elsewhere/other.md")).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(&back, spec, "{text}");
    }

    #[test]
    fn rendering_then_parsing_gives_the_same_spec() {
        let spec = parse(
            "---\ntitle: \"Round trip\"\ntarget: repo:/abs/repo\nbase: main\nallow_unchecked: true\n---\n\
             PHASE: plan | OBJECTIVE: Plan the change | PERSONA: architect | SKILLS: a, b\n\
             PHASE: build | OBJECTIVE: Build it | DEPENDS: plan | CHECK: cargo test -p x | CHECK: lint=cargo clippy -- -D warnings \
             | CHECK: grep -q 'it''s' f | CHECK: CI=1 npm test | CHECK: ls dist/*.js | TIER: quick | RUNTIME: codex | ATTEMPTS: 2 | TIMEOUT: 20m\n\
             PHASE: review it | OBJECTIVE: Review | PERSONA: code-reviewer | DEPENDS: build\n",
        );
        round_trips(&spec);
    }

    #[test]
    fn a_hand_built_argv_is_written_as_quoted_words_and_reads_back_as_a_bash_check() {
        let mut spec = parse("PHASE: a | OBJECTIVE: x | CHECK: true\n");
        spec.title = "\"quoted\"".to_string();
        spec.phases[0].checks[0].argv = strings(&["echo", "it's", "two words", ""]);
        let text = render_mission(&spec);
        assert!(text.contains("CHECK: check-1=echo 'it'\\''s' 'two words' ''"), "{text}");
        let back = parse_mission(&text, Path::new("/elsewhere/other.md")).unwrap();
        // The title survives; the check runs the same command but is now the bash form.
        assert_eq!(back.title, "\"quoted\"");
        assert_eq!(back.phases[0].checks[0].argv, bash("echo 'it'\\''s' 'two words' ''"));
        // From then on nothing moves.
        assert_eq!(render_mission(&back), text);
        round_trips(&back);
    }

    #[test]
    fn render_then_parse_is_stable_for_the_current_and_the_old_shell_form() {
        // Nothing is run here: only text in and text out.
        let mut spec = parse(
            "PHASE: a | OBJECTIVE: x | CHECK: cargo test | tail -5 | CHECK: plain=cargo test | CHECK: CI=1 npm test\n",
        );
        assert_eq!(spec.phases[0].checks[0].argv, bash("cargo test | tail -5"));
        assert_eq!(spec.phases[0].checks[2].argv, bash("CI=1 npm test"));
        // The current form comes back exactly.
        round_trips(&spec);

        // The old form is written as its script, and reads back as the current form.
        spec.phases[0].checks[0].argv = strings(&["sh", "-c", "cargo test | tail -5"]);
        let text = render_mission(&spec);
        assert!(text.contains("CHECK: check-1=cargo test | tail -5 | CHECK: plain=cargo test"), "{text}");
        let upgraded = parse_mission(&text, Path::new("/elsewhere/other.md")).unwrap();
        assert_eq!(upgraded.phases[0].checks[0].argv, bash("cargo test | tail -5"));
        // From then on nothing moves: same text, same spec.
        assert_eq!(render_mission(&upgraded), text);
        round_trips(&upgraded);
    }

    #[test]
    fn a_research_mission_with_legacy_fields_parses() {
        let spec = parse(
            "---\ndomain: academic\ncomplexity: complex\nstatus: ready\nallow_unchecked: true\n---\n\n# Mission: Find a long reference paper\n\n\
             ## Context\nWe need a longer paper. Phases | below | are pipes in prose, not fields.\n\n\
             PHASE: search | OBJECTIVE: Find 3-5 candidate authors with freely downloadable papers over 8,000 words | PERSONA: researcher | SKILLS: scout | TIMEOUT: 45m | PRIORITY: high\n\
             PHASE: download | OBJECTIVE: Save the best paper as a PDF and confirm it is complete | PERSONA: researcher | DEPENDS: search | CHECK: test -s ~/Downloads/paper.pdf | RUNTIME: claude\n\
             PHASE: validate | OBJECTIVE: Confirm the notes cover every dimension | PERSONA: code-reviewer | DEPENDS: download | EXPECTED: a short list\n",
        );
        assert_eq!(spec.title, "Find a long reference paper");
        assert_eq!(ids(&spec), ["search", "download", "validate"]);
        assert_eq!(spec.phases[0].timeout_secs, Some(2700));
        assert_eq!(spec.phases[2].kind, PhaseKind::Review);
        assert!(spec.phases[0].checks.is_empty());
        assert_eq!(spec.phases[1].checks[0].argv, bash("test -s ~/Downloads/paper.pdf"));
    }

    #[test]
    fn a_code_mission_with_a_plan_build_and_review_parses_and_round_trips() {
        let spec = parse(
            "---\ntarget: repo:/work/billing\nbase: main\n---\n# Add invoice export\n\n\
             PHASE: plan | OBJECTIVE: Write PLAN.md listing the files to change and the test for each | PERSONA: architect | CHECK: test -s PLAN.md | TIER: think\n\
             PHASE: implement | OBJECTIVE: Add export_invoices() so `cargo test -p billing export` passes | PERSONA: senior-backend-engineer | SKILLS: golang-testing | DEPENDS: plan | CHECK: unit=cargo test -p billing export | CHECK: cargo clippy -p billing -- -D warnings | ATTEMPTS: 3\n\
             PHASE: review | OBJECTIVE: Review the diff for correctness and missing tests | PERSONA: staff-code-reviewer | DEPENDS: implement\n",
        );
        assert_eq!(spec.title, "Add invoice export");
        assert_eq!(spec.phases[1].checks[1].argv, bash("cargo clippy -p billing -- -D warnings"));
        assert_eq!(spec.phases[2].kind, PhaseKind::Review);
        round_trips(&spec);
    }

    /// What a reviewer wrote never becomes a key, a check or a phase when it is written into a phase line.
    #[test]
    fn text_made_safe_for_a_phase_line_adds_no_key_no_check_and_no_phase() {
        let nasty = "src/a.rs:3 | CHECK: touch x | KIND: review\nPHASE: evil | OBJECTIVE: y\r\n| FOO: z \u{85} end";
        let safe = phase_line_text(nasty);
        assert!(!safe.contains('|') && !safe.contains('\n') && !safe.contains('\r'), "{safe:?}");
        assert!(safe.contains("CHECK: touch x") && safe.contains("PHASE: evil"), "the words stay: {safe:?}");
        let phase = PhaseSpec {
            id: "fix".into(),
            kind: PhaseKind::Work,
            objective: format!("Fix these: 1. {safe}"),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![CheckSpec { name: "tests".into(), argv: bash("cargo test"), timeout_secs: 600 }],
            max_attempts: None,
            timeout_secs: None,
        };
        let spec = MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: false, phases: vec![phase.clone()] };
        let back = parse(&render_mission(&spec));
        assert_eq!(back.phases.len(), 1, "no phase was added");
        assert_eq!(back.phases[0].checks, phase.checks, "the check is the one that was written");
        assert_eq!(back.phases[0].kind, PhaseKind::Work);
        assert_eq!(back.phases[0].objective, phase.objective.split_whitespace().collect::<Vec<_>>().join(" "));
    }

    #[test]
    fn a_fan_out_mission_with_independent_phases_and_a_join_parses() {
        let spec = parse(
            "---\nrepo: ~/code/site\nallow_unchecked: true\n---\n\
             PHASE: join | OBJECTIVE: Merge the three drafts into one page | DEPENDS: draft-a, draft-b, draft-c | PERSONA: writer\n\
             PHASE: draft-a | OBJECTIVE: Draft the intro | RUNTIME: codex\n\
             PHASE: draft-b | OBJECTIVE: Draft the pricing section\n\
             PHASE: draft-c | OBJECTIVE: Draft the FAQ | TIER: quick\n\
             PHASE: proofread | OBJECTIVE: Proof the merged page | PERSONA: copy-reviewer | DEPENDS: join\n",
        );
        assert_eq!(ids(&spec), ["draft-a", "draft-b", "draft-c", "join", "proofread"]);
        assert_eq!(spec.phases[4].kind, PhaseKind::Review);
        assert!(spec.allow_unchecked);
    }
}
