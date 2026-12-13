//! The per-run guard settings of `nk run`, `nk resume`, `nk eval run`, `nk serve` and (for the
//! sandbox only) `nk doctor`: whether writing workers are confined, which extra folders they
//! may write, which protected paths a mission may read after all, which further paths are
//! hidden from every worker (`--hide`), which environment variables workers and checks may
//! inherit although the rules would drop them, whether the checks are run before the work
//! (`--baseline`), and whether a reviewer may run the project's tests (`--reviews`). They are
//! read together, from the same flags, variables and `nk serve` settings, so they live together.
//!
//! `nk-worker` does the confining and `nk-engine` the baseline and the review access; this
//! module only turns what the person said into their configuration, and says in one line
//! which sandbox mode a run is in.

use crate::cost::{CostFlags, CostSettings};
use crate::places::expand_tilde;
use nk_core::Fault;
use nk_engine::{Baseline, LaterReviews, ReviewAccess};
use nk_worker::{ClaudeWriteSandbox, CodexWriteSandbox, WorkerConfig};
use std::path::{Component, Path, PathBuf};

/// What was given on the command line or in the `nk serve` settings, before the environment
/// is consulted. Nothing given is `None` or empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SandboxFlags {
    /// `--sandbox on|off`.
    pub mode: Option<bool>,
    /// `--writable <folder>`, repeatable: extra folders a confined writer may write.
    pub writable: Vec<PathBuf>,
    /// `--readable <path>`, repeatable: paths taken off the list a confined writer cannot read.
    pub readable: Vec<PathBuf>,
    /// `--hide <path>`, repeatable: paths added to the list no worker can read. Additive: the
    /// flags', the settings file's `"hide"` and `NK_HIDE`'s paths are put together.
    pub hide: Vec<PathBuf>,
    /// `--pass-env <NAME>`, repeatable: environment variables workers and checks inherit
    /// although the rules would drop them. Additive: it never replaces another source's names.
    pub pass_env: Vec<String>,
    /// `--baseline off|record|require|proof`.
    pub baseline: Option<Baseline>,
    /// `--reviews read-only|run`.
    pub reviews: Option<ReviewAccess>,
    /// `--terse`, `--lean-code`, `--effort`, `--carry-chars` and `--resume-retry`. They ride with the guard
    /// flags because every command that takes those takes these, from the same places.
    pub cost: CostFlags,
    /// What the `nk serve` settings file says about those five. Unlike the guard settings, the variables are
    /// put over it, not under it: the order is flag, variable, settings file, default.
    pub cost_file: CostFlags,
    /// `--later-reviews fix|full`.
    pub later_reviews: Option<LaterReviews>,
    /// What the `nk serve` settings file's `"later_reviews"` says. Like the cost switches, the variable `NK_LATER_REVIEWS` is
    /// put over it: the order is flag, variable, settings file, default (`fix`).
    pub later_reviews_file: Option<LaterReviews>,
    /// `--review-rounds N` (0 to 5): how many times a review may send work back. `NK_REVIEW_ROUNDS` fills the gap.
    pub review_rounds: Option<u32>,
}

/// The settings in effect once the environment has been added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SandboxSettings {
    pub on: bool,
    pub writable: Vec<PathBuf>,
    pub readable: Vec<PathBuf>,
    /// Paths added to the hidden list, from the flags, the settings file and `NK_HIDE` (and, for
    /// `nk serve`, the loop's own settings, token and state files). Made whole by [`apply`].
    pub hide: Vec<PathBuf>,
    /// The environment variable names let through the filter, by exact name, for workers and
    /// for checks: the flags' (or the settings file's) names, then `NK_PASS_ENV`'s.
    pub pass_env: Vec<String>,
    /// Whether, and how strictly, a phase's checks are run before its first attempt.
    pub baseline: Baseline,
    /// What a reviewer may do: `MayRun` only ever together with the sandbox on.
    pub reviews: ReviewAccess,
    /// The cost switches, all at their defaults unless asked.
    pub cost: CostSettings,
    /// How a review after a send-back is run: `Fix` unless `--later-reviews`, `NK_LATER_REVIEWS` or the settings
    /// file says `full`. (The engine's own default is `Full`; the commands set this.)
    pub later_reviews: LaterReviews,
    /// How many send-backs a review may use: `None` leaves the engine's own default (2).
    pub review_rounds: Option<u32>,
}

impl Default for SandboxSettings {
    /// The default is the safe one: the sandbox on, nothing extra writable, readable, hidden or
    /// passed through, the baseline recorded (the engine's own default), and reviewers that may
    /// run commands because they are confined like a writer.
    fn default() -> Self {
        Self {
            on: true,
            writable: Vec::new(),
            readable: Vec::new(),
            hide: Vec::new(),
            pass_env: Vec::new(),
            baseline: Baseline::default(),
            reviews: ReviewAccess::MayRun,
            cost: CostSettings::default(),
            later_reviews: LaterReviews::Fix,
            review_rounds: None,
        }
    }
}

/// Reads `on` or `off` (in any case).
pub(crate) fn parse_mode(text: &str) -> Result<bool, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!("must be on or off, not `{other}`")),
    }
}

/// Reads `off`, `record`, `require` or `proof` (in any case).
pub(crate) fn parse_baseline(text: &str) -> Result<Baseline, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(Baseline::Off),
        "record" => Ok(Baseline::Record),
        "require" => Ok(Baseline::Require),
        "proof" => Ok(Baseline::Proof),
        other => Err(format!("must be off, record, require or proof, not `{other}`")),
    }
}

/// Reads `read-only` or `run` (in any case).
pub(crate) fn parse_reviews(text: &str) -> Result<ReviewAccess, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "read-only" => Ok(ReviewAccess::ReadOnly),
        "run" => Ok(ReviewAccess::MayRun),
        other => Err(format!("must be read-only or run, not `{other}`")),
    }
}

/// Reads `fix` or `full` (in any case): how a review after a send-back is run.
pub(crate) fn parse_later_reviews(text: &str) -> Result<LaterReviews, String> {
    LaterReviews::parse(text).ok_or_else(|| format!("must be fix or full, not `{}`", text.trim()))
}

/// Reads a number of send-backs, 0 to 5.
pub(crate) fn parse_review_rounds(text: &str) -> Result<u32, String> {
    match text.trim().parse::<u32>() {
        Ok(n) if n <= 5 => Ok(n),
        _ => Err(format!("must be a whole number from 0 to 5, not `{}`", text.trim())),
    }
}

/// A list from a variable: folders separated by `:` (the separator `NK_SKILLS_DIRS` uses),
/// empty parts ignored, a leading `~/` expanded.
fn split_list(text: &str, home: Option<&Path>) -> Vec<PathBuf> {
    text.split(':').filter(|part| !part.is_empty()).map(|part| expand_tilde(part, home)).collect()
}

/// The names `NK_PASS_ENV` lets a worker inherit although the rules would drop them: names
/// separated by `:`, blanks ignored, each once, in order.
pub(crate) fn pass_env_from(env: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for part in env("NK_PASS_ENV").unwrap_or_default().split(':') {
        let name = part.trim();
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// A name given with `--pass-env` or in the settings file's `"pass_env"`: trimmed, and it must
/// be non-empty and hold no whitespace, no `=` and no `:` (a name is not `NAME=value`, and `:`
/// separates the names of `NK_PASS_ENV`). `Err` says what is wrong, without naming where the
/// name came from, so the caller can add that. **What was given is never echoed back, not even
/// the part before an `=`**: it may be `NAME=value`, an address with a password in it, or a
/// pasted secret, and a value (or what looks like a name and is not) can be a secret.
pub(crate) fn parse_pass_env_name(text: &str) -> Result<String, String> {
    let name = text.trim();
    if name.is_empty() {
        return Err("needs a variable name, not an empty one".to_string());
    }
    if name.chars().any(char::is_whitespace) {
        return Err("has a space in it; give one variable's name".to_string());
    }
    if name.contains('=') {
        return Err("has an `=` in it; give only the variable's name, never its value".to_string());
    }
    if name.contains(':') {
        return Err("has a `:` in it; give one name at a time".to_string());
    }
    Ok(name.to_string())
}

/// A path given with `--hide` or in the settings file's `"hide"`: trimmed, and not empty. `Err`
/// says what is wrong without naming where it came from and **without repeating what was given**.
pub(crate) fn parse_hide_path(text: &str) -> Result<PathBuf, String> {
    let path = text.trim();
    if path.is_empty() {
        return Err("needs a path, not an empty one".to_string());
    }
    if path.contains('\0') {
        return Err("has a character in it that no path can hold".to_string());
    }
    Ok(PathBuf::from(path))
}

/// `first`'s names, then those of `then` that are not there yet, each once, in order.
fn union_names(first: &[String], then: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in first.iter().chain(then) {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// `first`'s paths, then those of `then` that are not there yet, each once, in order.
fn union_paths(first: &[PathBuf], then: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for path in first.iter().chain(then) {
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    paths
}

impl SandboxFlags {
    /// Settles every setting: what was given here wins, then the variables `NK_SANDBOX`,
    /// `NK_WRITABLE_DIRS`, `NK_READABLE`, `NK_BASELINE` and `NK_REVIEWS`, then the default
    /// (sandbox on, nothing extra, baseline recorded, reviewers that may run commands when
    /// the sandbox is on and read-only when it is off). A flag replaces its variable as a
    /// whole; the two are never merged. The exceptions are the names let through the
    /// environment filter and the paths hidden from workers: letting a name through or hiding
    /// one more path is never a replacement, so the names (paths) given here come first and
    /// `NK_PASS_ENV`'s names (`NK_HIDE`'s paths) are added after them. A word that is not one of
    /// the choices is a `Fault::invalid` naming where it came from, and so is asking for
    /// reviewers that may run commands with the sandbox off: a reviewer that may run things must
    /// be confined.
    pub(crate) fn resolve(&self, env: &dyn Fn(&str) -> Option<String>) -> Result<SandboxSettings, Fault> {
        let var = |name: &str| env(name).filter(|v| !v.is_empty());
        let home = var("HOME").map(PathBuf::from);
        let on = match (self.mode, var("NK_SANDBOX")) {
            (Some(on), _) => on,
            (None, Some(text)) => parse_mode(&text).map_err(|why| Fault::invalid(format!("NK_SANDBOX: {why}")))?,
            (None, None) => true,
        };
        let baseline = match (self.baseline, var("NK_BASELINE")) {
            (Some(baseline), _) => baseline,
            (None, Some(text)) => parse_baseline(&text).map_err(|why| Fault::invalid(format!("NK_BASELINE: {why}")))?,
            (None, None) => Baseline::default(),
        };
        let asked_for_reviews = match (self.reviews, var("NK_REVIEWS")) {
            (Some(reviews), _) => Some(reviews),
            (None, Some(text)) => Some(parse_reviews(&text).map_err(|why| Fault::invalid(format!("NK_REVIEWS: {why}")))?),
            (None, None) => None,
        };
        let reviews = match asked_for_reviews {
            Some(ReviewAccess::MayRun) if !on => {
                return Err(Fault::invalid(
                    "reviews that may run commands need the sandbox on, because a reviewer that may run things must be confined; turn the sandbox on, or ask for read-only reviews",
                ));
            }
            Some(reviews) => reviews,
            None if on => ReviewAccess::MayRun,
            None => ReviewAccess::ReadOnly,
        };
        let list = |given: &[PathBuf], name: &str| -> Vec<PathBuf> {
            if !given.is_empty() {
                return given.to_vec();
            }
            var(name).map(|text| split_list(&text, home.as_deref())).unwrap_or_default()
        };
        let hide_from_env = var("NK_HIDE").map(|text| split_list(&text, home.as_deref())).unwrap_or_default();
        Ok(SandboxSettings {
            on,
            writable: list(&self.writable, "NK_WRITABLE_DIRS"),
            readable: list(&self.readable, "NK_READABLE"),
            hide: union_paths(&self.hide, &hide_from_env),
            pass_env: union_names(&self.pass_env, &pass_env_from(env)),
            baseline,
            reviews,
            cost: self.cost.resolve(&self.cost_file, env)?,
            later_reviews: self.later_reviews_settled(env)?,
            review_rounds: self.review_rounds_settled(env)?,
        })
    }

    /// How a review after a send-back is run: `--later-reviews`, else `NK_LATER_REVIEWS` (a blank one is not given; a bad
    /// one is a `Fault::invalid` naming it, unless the flag already decided), else the settings file's `"later_reviews"`, else `fix`.
    pub(crate) fn later_reviews_settled(&self, env: &dyn Fn(&str) -> Option<String>) -> Result<LaterReviews, Fault> {
        if let Some(later) = self.later_reviews {
            return Ok(later);
        }
        match env("NK_LATER_REVIEWS").filter(|v| !v.is_empty()) {
            Some(text) => parse_later_reviews(&text).map_err(|why| Fault::invalid(format!("NK_LATER_REVIEWS: {why}"))),
            None => Ok(self.later_reviews_file.unwrap_or(LaterReviews::Fix)),
        }
    }

    /// How many send-backs a review may use: `--review-rounds`, else `NK_REVIEW_ROUNDS` (a blank one is not given; a bad one is
    /// a `Fault::invalid` naming it, unless the flag already decided), else none (the engine's default).
    pub(crate) fn review_rounds_settled(&self, env: &dyn Fn(&str) -> Option<String>) -> Result<Option<u32>, Fault> {
        if self.review_rounds.is_some() {
            return Ok(self.review_rounds);
        }
        match env("NK_REVIEW_ROUNDS").filter(|v| !v.trim().is_empty()) {
            Some(text) => parse_review_rounds(&text).map(Some).map_err(|why| Fault::invalid(format!("NK_REVIEW_ROUNDS: {why}"))),
            None => Ok(None),
        }
    }

    /// These flags with the gaps filled from `lower` (the `nk serve` settings file under the
    /// command line): each setting is taken from `self` when `self` gave it. The names let
    /// through the environment filter and the paths hidden are the exceptions: they are the
    /// union of both, `self`'s first, because letting a name through or hiding one more path is
    /// never a replacement.
    pub(crate) fn over(&self, lower: &SandboxFlags) -> SandboxFlags {
        SandboxFlags {
            mode: self.mode.or(lower.mode),
            writable: if self.writable.is_empty() { lower.writable.clone() } else { self.writable.clone() },
            readable: if self.readable.is_empty() { lower.readable.clone() } else { self.readable.clone() },
            hide: union_paths(&self.hide, &lower.hide),
            pass_env: union_names(&self.pass_env, &lower.pass_env),
            baseline: self.baseline.or(lower.baseline),
            reviews: self.reviews.or(lower.reviews),
            cost: self.cost.over(&lower.cost),
            cost_file: self.cost_file.over(&lower.cost_file),
            later_reviews: self.later_reviews.or(lower.later_reviews),
            later_reviews_file: self.later_reviews_file.or(lower.later_reviews_file),
            review_rounds: self.review_rounds.or(lower.review_rounds),
        }
    }
}

/// `path` made absolute and tidy so two spellings of one place compare equal: `~` expanded,
/// a relative path joined to `cwd`, `.` parts and a trailing `/` dropped. The disk is not
/// consulted.
pub(crate) fn normalize(path: &Path, home: Option<&Path>, cwd: Option<&Path>) -> PathBuf {
    let expanded = expand_tilde(&path.to_string_lossy(), home);
    let absolute = match cwd {
        Some(cwd) if expanded.is_relative() => cwd.join(expanded),
        _ => expanded,
    };
    absolute.components().filter(|c| !matches!(c, Component::CurDir)).collect()
}

/// Puts the sandbox settings into the worker's configuration and returns warnings for the
/// caller to print. On: Claude and Codex writers are confined (the default) and the hidden list
/// is made again from the home folder at the start of every attempt, so a file that appears while
/// a long-running `nk serve` works is hidden too; off: neither is confined. The writable folders
/// replace the list in `config`. Each `readable` path is taken off the list of unreadable paths
/// and remembered as made readable, so the fresh list never puts it back; one that was not on the
/// list is a warning, because it changed nothing (a typo, or a path the worker never hid because
/// it does not exist). Each `hide` path is added to the list (whole: a relative one is joined to
/// `cwd`), and a path that was asked to be both readable and hidden stays hidden, with a warning.
/// The names in `settings.pass_env` (the flags', the settings file's and `NK_PASS_ENV`'s, already
/// put together by `resolve`) are let through the environment filter.
pub(crate) fn apply(settings: &SandboxSettings, config: &mut WorkerConfig, home: Option<&Path>, cwd: Option<&Path>) -> Vec<String> {
    let (claude, codex) = if settings.on {
        (ClaudeWriteSandbox::Confined, CodexWriteSandbox::Profile)
    } else {
        (ClaudeWriteSandbox::Off, CodexWriteSandbox::Off)
    };
    config.claude_write_sandbox = claude;
    config.codex_write_sandbox = codex;
    config.pass_env = settings.pass_env.clone();
    let mut writable: Vec<PathBuf> = Vec::new();
    for dir in &settings.writable {
        let dir = normalize(dir, home, cwd);
        if !writable.contains(&dir) {
            writable.push(dir);
        }
    }
    config.writable_dirs = writable;
    let mut warnings = Vec::new();
    if settings.on {
        config.hidden_home = home.map(Path::to_path_buf);
        // The build tools' caches a confined writer's shell may write are nk's own, never the person's.
        config.nk_caches_dir = home.map(|h| h.join(".alluka/engine/caches"));
        for wanted in &settings.readable {
            let wanted_path = normalize(wanted, home, cwd);
            let before = config.unreadable_paths.len();
            config.unreadable_paths.retain(|p| normalize(p, home, cwd) != wanted_path);
            if config.unreadable_paths.len() == before {
                warnings.push(format!(
                    "{} is not on the list of paths a writer cannot read (or it does not exist), so making it readable changed nothing",
                    wanted_path.display()
                ));
            }
            if !config.readable_paths.contains(&wanted_path) {
                config.readable_paths.push(wanted_path);
            }
        }
        for hidden in &settings.hide {
            let hidden = normalize(hidden, home, cwd);
            if let Some(at) = config.readable_paths.iter().position(|p| *p == hidden) {
                config.readable_paths.remove(at);
                warnings.push(format!("{} was asked to be both readable and hidden; it stays hidden", hidden.display()));
            }
            if !config.unreadable_paths.contains(&hidden) {
                config.unreadable_paths.push(hidden);
            }
        }
    }
    warnings
}

/// The one line `nk run` prints about the sandbox, from the configuration that will be used.
/// When the sandbox is off the line says OFF in capitals and what that means.
pub(crate) fn sandbox_line(config: &WorkerConfig) -> String {
    let confined = config.claude_write_sandbox == ClaudeWriteSandbox::Confined && config.codex_write_sandbox == CodexWriteSandbox::Profile;
    let off = config.claude_write_sandbox == ClaudeWriteSandbox::Off && config.codex_write_sandbox == CodexWriteSandbox::Off;
    if off {
        return "sandbox: OFF (writing workers can change and read anything you can)".to_string();
    }
    let extra = match config.writable_dirs.len() {
        0 => String::new(),
        1 => " and 1 extra folder".to_string(),
        n => format!(" and {n} extra folders"),
    };
    let hidden = match config.unreadable_paths.len() {
        0 => "no credential paths hidden".to_string(),
        1 => "1 credential path hidden".to_string(),
        n => format!("{n} credential paths hidden"),
    };
    let what = if confined { "on" } else { "partly on" };
    format!("sandbox: {what} (writing workers are confined to their workspace and the temp folders{extra}; {hidden})")
}

/// What the sandbox line adds about reviewers: nothing with the sandbox off (the line already
/// says OFF, and reviewers can only read then), else which of the two a reviewer is.
pub(crate) fn reviews_suffix(settings: &SandboxSettings) -> String {
    if !settings.on {
        return String::new();
    }
    match settings.reviews {
        ReviewAccess::MayRun => "; reviews: run (a reviewer may run the project's tests, confined like a writer)".to_string(),
        ReviewAccess::ReadOnly => "; reviews: read-only".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let owned: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name: &str| owned.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    fn paths(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    fn settings(on: bool, writable: &[&str], readable: &[&str]) -> SandboxSettings {
        let reviews = if on { ReviewAccess::MayRun } else { ReviewAccess::ReadOnly };
        SandboxSettings { on, writable: paths(writable), readable: paths(readable), hide: Vec::new(), pass_env: Vec::new(), baseline: Baseline::default(), reviews, cost: CostSettings::default(), later_reviews: LaterReviews::Fix, review_rounds: None }
    }

    #[test]
    fn the_default_is_on_with_nothing_extra_and_the_baseline_recorded() {
        let resolved = SandboxFlags::default().resolve(&env_of(&[])).unwrap();
        assert_eq!(resolved, settings(true, &[], &[]));
        assert_eq!(SandboxSettings::default(), resolved);
        assert_eq!(resolved.baseline, Baseline::Record);
    }

    #[test]
    fn modes_are_on_or_off_in_any_case() {
        assert_eq!(parse_mode("on"), Ok(true));
        assert_eq!(parse_mode(" OFF "), Ok(false));
        assert!(parse_mode("maybe").unwrap_err().contains("must be on or off, not `maybe`"));
        assert!(parse_mode("").is_err());
        assert!(parse_mode("true").is_err(), "only on and off, so a typo is not read as a choice");
    }

    #[test]
    fn baselines_are_off_record_or_require_in_any_case() {
        assert_eq!(parse_baseline("off"), Ok(Baseline::Off));
        assert_eq!(parse_baseline(" Record "), Ok(Baseline::Record));
        assert_eq!(parse_baseline("REQUIRE"), Ok(Baseline::Require));
        assert!(parse_baseline("strict").unwrap_err().contains("must be off, record, require or proof, not `strict`"));
        assert!(parse_baseline("on").is_err());
        assert!(parse_baseline("").is_err());
    }

    #[test]
    fn baseline_proof_is_accepted() {
        // The flag and the serve setting both read their text through `parse_baseline`.
        let flag = SandboxFlags { baseline: Some(parse_baseline("proof").unwrap()), ..SandboxFlags::default() };
        assert_eq!(flag.resolve(&env_of(&[])).unwrap().baseline, Baseline::Proof);
        let env = env_of(&[("NK_BASELINE", "proof")]);
        assert_eq!(SandboxFlags::default().resolve(&env).unwrap().baseline, Baseline::Proof);
        let setting = SandboxFlags { baseline: Some(parse_baseline(" Proof ").unwrap()), ..SandboxFlags::default() };
        let settled = SandboxFlags::default().over(&setting).resolve(&env_of(&[("NK_BASELINE", "off")])).unwrap();
        assert_eq!(settled.baseline, Baseline::Proof, "the file beat the variable");
        let refused = parse_baseline("strict").unwrap_err();
        assert!(refused.contains("must be off, record, require or proof, not `strict`"), "{refused}");
        let bad = env_of(&[("NK_BASELINE", "strict")]);
        assert!(SandboxFlags::default().resolve(&bad).is_err());
    }

    #[test]
    fn reviews_are_read_only_or_run_in_any_case() {
        assert_eq!(parse_reviews("read-only"), Ok(ReviewAccess::ReadOnly));
        assert_eq!(parse_reviews(" RUN "), Ok(ReviewAccess::MayRun));
        assert!(parse_reviews("readonly").unwrap_err().contains("must be read-only or run, not `readonly`"));
        assert!(parse_reviews("on").is_err());
        assert!(parse_reviews("").is_err());
    }

    #[test]
    fn the_variables_are_read_and_empty_ones_are_ignored() {
        let env = env_of(&[("HOME", "/h"), ("NK_SANDBOX", "off"), ("NK_WRITABLE_DIRS", "/a:~/b::/c"), ("NK_READABLE", "~/.config/gh"), ("NK_BASELINE", "require")]);
        let resolved = SandboxFlags::default().resolve(&env).unwrap();
        assert!(!resolved.on);
        assert_eq!(resolved.writable, paths(&["/a", "/h/b", "/c"]));
        assert_eq!(resolved.readable, paths(&["/h/.config/gh"]));
        assert_eq!(resolved.baseline, Baseline::Require);
        let empty = env_of(&[("NK_SANDBOX", ""), ("NK_WRITABLE_DIRS", ""), ("NK_READABLE", ""), ("NK_HIDE", ""), ("NK_BASELINE", ""), ("NK_REVIEWS", ""), ("NK_PASS_ENV", "")]);
        assert_eq!(SandboxFlags::default().resolve(&empty).unwrap(), SandboxSettings::default());
    }

    #[test]
    fn a_flag_beats_its_variable_and_lists_are_replaced_not_merged() {
        let env = env_of(&[("NK_SANDBOX", "off"), ("NK_WRITABLE_DIRS", "/from-env"), ("NK_READABLE", "/env-readable"), ("NK_BASELINE", "require")]);
        let flags = SandboxFlags { mode: Some(true), writable: paths(&["/from-flag"]), baseline: Some(Baseline::Off), ..SandboxFlags::default() };
        let resolved = flags.resolve(&env).unwrap();
        assert!(resolved.on, "--sandbox on beats NK_SANDBOX=off");
        assert_eq!(resolved.writable, paths(&["/from-flag"]), "the flag replaces the variable's list");
        assert_eq!(resolved.readable, paths(&["/env-readable"]), "no flag for it, so the variable is used");
        assert_eq!(resolved.baseline, Baseline::Off, "--baseline off beats NK_BASELINE=require");
    }

    #[test]
    fn a_bad_variable_is_an_invalid_fault_naming_it() {
        let fault = SandboxFlags::default().resolve(&env_of(&[("NK_SANDBOX", "sometimes")])).unwrap_err();
        assert_eq!(fault.kind, nk_core::FaultKind::Invalid);
        assert!(fault.message.starts_with("NK_SANDBOX: must be on or off"), "{fault}");
        let fault = SandboxFlags::default().resolve(&env_of(&[("NK_BASELINE", "strict")])).unwrap_err();
        assert_eq!(fault.kind, nk_core::FaultKind::Invalid);
        assert!(fault.message.starts_with("NK_BASELINE: must be off, record, require or proof"), "{fault}");
        let fault = SandboxFlags::default().resolve(&env_of(&[("NK_REVIEWS", "sometimes")])).unwrap_err();
        assert_eq!(fault.kind, nk_core::FaultKind::Invalid);
        assert!(fault.message.starts_with("NK_REVIEWS: must be read-only or run"), "{fault}");
        let fine = SandboxFlags { mode: Some(false), baseline: Some(Baseline::Off), reviews: Some(ReviewAccess::ReadOnly), ..SandboxFlags::default() };
        assert!(
            fine.resolve(&env_of(&[("NK_SANDBOX", "sometimes"), ("NK_BASELINE", "strict"), ("NK_REVIEWS", "sometimes")])).is_ok(),
            "a flag means the variable is never read"
        );
    }

    #[test]
    fn the_settings_file_sits_under_the_flags_and_over_the_variables() {
        let file = SandboxFlags {
            mode: Some(false),
            writable: paths(&["/file"]),
            readable: paths(&["/file-r"]),
            baseline: Some(Baseline::Require),
            reviews: Some(ReviewAccess::ReadOnly),
            ..SandboxFlags::default()
        };
        let flags = SandboxFlags { writable: paths(&["/flag"]), ..SandboxFlags::default() };
        let merged = flags.over(&file);
        assert_eq!(
            merged,
            SandboxFlags {
                mode: Some(false),
                writable: paths(&["/flag"]),
                readable: paths(&["/file-r"]),
                baseline: Some(Baseline::Require),
                reviews: Some(ReviewAccess::ReadOnly),
                ..SandboxFlags::default()
            }
        );
        let settled = merged.resolve(&env_of(&[("NK_SANDBOX", "on"), ("NK_READABLE", "/env-r"), ("NK_BASELINE", "off"), ("NK_REVIEWS", "run")])).unwrap();
        assert!(!settled.on && settled.readable == paths(&["/file-r"]) && settled.baseline == Baseline::Require, "{settled:?}");
        assert_eq!(settled.reviews, ReviewAccess::ReadOnly, "the file beat NK_REVIEWS=run");
        let flag_wins = SandboxFlags { baseline: Some(Baseline::Off), reviews: Some(ReviewAccess::MayRun), ..SandboxFlags::default() }.over(&file);
        assert_eq!((flag_wins.baseline, flag_wins.reviews), (Some(Baseline::Off), Some(ReviewAccess::MayRun)));
    }

    #[test]
    fn reviews_default_to_run_with_the_sandbox_on_and_read_only_with_it_off() {
        let on = SandboxFlags::default().resolve(&env_of(&[])).unwrap();
        assert_eq!((on.on, on.reviews), (true, ReviewAccess::MayRun));
        let off = SandboxFlags { mode: Some(false), ..SandboxFlags::default() }.resolve(&env_of(&[])).unwrap();
        assert_eq!((off.on, off.reviews), (false, ReviewAccess::ReadOnly), "turning the sandbox off is not an error: reviewers just stay read-only");
        let off_by_env = SandboxFlags::default().resolve(&env_of(&[("NK_SANDBOX", "off")])).unwrap();
        assert_eq!(off_by_env.reviews, ReviewAccess::ReadOnly);
    }

    #[test]
    fn reviews_can_be_asked_for_by_flag_or_variable_and_the_flag_wins() {
        let by_env = SandboxFlags::default().resolve(&env_of(&[("NK_REVIEWS", "read-only")])).unwrap();
        assert_eq!((by_env.on, by_env.reviews), (true, ReviewAccess::ReadOnly), "read-only is always allowed, with the sandbox on too");
        let run_by_env = SandboxFlags::default().resolve(&env_of(&[("NK_REVIEWS", "RUN")])).unwrap();
        assert_eq!(run_by_env.reviews, ReviewAccess::MayRun);
        let flag = SandboxFlags { reviews: Some(ReviewAccess::MayRun), ..SandboxFlags::default() };
        assert_eq!(flag.resolve(&env_of(&[("NK_REVIEWS", "read-only")])).unwrap().reviews, ReviewAccess::MayRun, "--reviews run beats NK_REVIEWS=read-only");
    }

    #[test]
    fn reviews_that_may_run_with_the_sandbox_off_are_refused_in_plain_words() {
        let off = SandboxFlags { mode: Some(false), reviews: Some(ReviewAccess::MayRun), ..SandboxFlags::default() };
        let fault = off.resolve(&env_of(&[])).unwrap_err();
        assert_eq!(fault.kind, nk_core::FaultKind::Invalid);
        assert!(fault.message.contains("need the sandbox on") && fault.message.contains("must be confined"), "{fault}");
        assert!(fault.message.contains("read-only"), "it says what to do instead: {fault}");
        let by_env = SandboxFlags { mode: Some(false), ..SandboxFlags::default() };
        assert!(by_env.resolve(&env_of(&[("NK_REVIEWS", "run")])).is_err(), "the variable is refused the same way");
        let sandbox_by_env = SandboxFlags { reviews: Some(ReviewAccess::MayRun), ..SandboxFlags::default() };
        assert!(sandbox_by_env.resolve(&env_of(&[("NK_SANDBOX", "off")])).is_err(), "so is the sandbox turned off by its variable");
        let fine = SandboxFlags { mode: Some(false), reviews: Some(ReviewAccess::ReadOnly), ..SandboxFlags::default() };
        assert_eq!(fine.resolve(&env_of(&[])).unwrap().reviews, ReviewAccess::ReadOnly);
    }

    #[test]
    fn the_sandbox_line_says_which_kind_of_reviewer_runs_unless_the_sandbox_is_off() {
        let mut run = settings(true, &[], &[]);
        assert_eq!(reviews_suffix(&run), "; reviews: run (a reviewer may run the project's tests, confined like a writer)");
        run.reviews = ReviewAccess::ReadOnly;
        assert_eq!(reviews_suffix(&run), "; reviews: read-only");
        assert_eq!(reviews_suffix(&settings(false, &[], &[])), "", "the OFF line already says it, and reviewers can only read then");
    }

    #[test]
    fn normalize_makes_two_spellings_of_one_place_equal() {
        let (home, cwd) = (Some(Path::new("/h")), Some(Path::new("/w")));
        assert_eq!(normalize(Path::new("~/x/"), home, cwd), PathBuf::from("/h/x"));
        assert_eq!(normalize(Path::new("rel/./dir"), home, cwd), PathBuf::from("/w/rel/dir"));
        assert_eq!(normalize(Path::new("/abs/./y"), home, cwd), PathBuf::from("/abs/y"));
        assert_eq!(normalize(Path::new("rel"), home, None), PathBuf::from("rel"), "without a folder to join it to, it is left");
    }

    fn config_with_secrets() -> WorkerConfig {
        WorkerConfig { unreadable_paths: paths(&["/h/.ssh", "/h/.config/gh", "/h/.npmrc"]), ..WorkerConfig::default() }
    }

    #[test]
    fn on_confines_both_runtimes_and_off_confines_neither() {
        let mut config = config_with_secrets();
        apply(&settings(false, &[], &[]), &mut config, None, None);
        assert_eq!((config.claude_write_sandbox, config.codex_write_sandbox), (ClaudeWriteSandbox::Off, CodexWriteSandbox::Off));
        apply(&SandboxSettings::default(), &mut config, None, None);
        assert_eq!((config.claude_write_sandbox, config.codex_write_sandbox), (ClaudeWriteSandbox::Confined, CodexWriteSandbox::Profile));
    }

    #[test]
    fn writable_folders_are_made_absolute_without_repeats() {
        let mut config = config_with_secrets();
        let warnings = apply(&settings(true, &["~/build", "/h/build/", "cache", "/x"], &[]), &mut config, Some(Path::new("/h")), Some(Path::new("/w")));
        assert!(warnings.is_empty());
        assert_eq!(config.writable_dirs, paths(&["/h/build", "/w/cache", "/x"]));
    }

    #[test]
    fn a_readable_path_comes_off_the_list_and_nothing_else_does() {
        let mut config = config_with_secrets();
        let warnings = apply(&settings(true, &[], &["~/.config/gh"]), &mut config, Some(Path::new("/h")), None);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(config.unreadable_paths, paths(&["/h/.ssh", "/h/.npmrc"]));
    }

    #[test]
    fn a_readable_path_that_was_not_on_the_list_is_a_warning_that_names_it() {
        let mut config = config_with_secrets();
        let warnings = apply(&settings(true, &[], &["/h/.config/gh/hosts.yml", "/h/.ssh"]), &mut config, Some(Path::new("/h")), None);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("/h/.config/gh/hosts.yml is not on the list"), "{warnings:?}");
        assert_eq!(config.unreadable_paths, paths(&["/h/.config/gh", "/h/.npmrc"]), "the other one did come off");
    }

    #[test]
    fn with_the_sandbox_off_readable_is_ignored_without_a_word() {
        let mut config = config_with_secrets();
        assert!(apply(&settings(false, &[], &["/nowhere"]), &mut config, None, None).is_empty());
        assert_eq!(config.unreadable_paths.len(), 3);
    }

    #[test]
    fn with_the_sandbox_on_the_home_folder_is_listed_again_for_every_attempt_and_a_readable_path_stays_readable() {
        let mut config = config_with_secrets();
        apply(&settings(true, &[], &["~/.config/gh"]), &mut config, Some(Path::new("/h")), None);
        assert_eq!(config.hidden_home, Some(PathBuf::from("/h")));
        assert_eq!(config.readable_paths, paths(&["/h/.config/gh"]), "remembered, so the fresh list never puts it back");
        let mut off = config_with_secrets();
        apply(&settings(false, &[], &["~/.config/gh"]), &mut off, Some(Path::new("/h")), None);
        assert_eq!((off.hidden_home, off.readable_paths.len()), (None, 0), "nothing is listed while the sandbox is off");
    }

    #[test]
    fn nk_pass_env_names_are_split_on_colons_without_blanks_or_repeats() {
        assert!(pass_env_from(&env_of(&[])).is_empty());
        assert!(pass_env_from(&env_of(&[("NK_PASS_ENV", "")])).is_empty());
        assert_eq!(pass_env_from(&env_of(&[("NK_PASS_ENV", "GH_TOKEN: AWS_PROFILE ::GH_TOKEN")])), ["GH_TOKEN", "AWS_PROFILE"]);
    }

    #[test]
    fn a_pass_env_name_is_trimmed_and_must_be_one_plain_name() {
        assert_eq!(parse_pass_env_name(" GH_TOKEN "), Ok("GH_TOKEN".to_string()));
        assert!(parse_pass_env_name("").unwrap_err().contains("needs a variable name"));
        assert!(parse_pass_env_name("   ").is_err());
        assert!(parse_pass_env_name("GH TOKEN").unwrap_err().contains("space"));
        assert!(parse_pass_env_name("GH_TOKEN=abc123").unwrap_err().contains("never its value"));
        assert!(!parse_pass_env_name("GH_TOKEN=abc123").unwrap_err().contains("abc123"), "a value is never echoed");
        assert!(!parse_pass_env_name("GH_TOKEN abc123").unwrap_err().contains("abc123"), "nor is a name with a value after a space");
        assert!(parse_pass_env_name("A:B").unwrap_err().contains("one name at a time"));
    }

    #[test]
    fn a_refused_pass_env_name_never_repeats_any_part_of_what_was_given() {
        for given in ["https://user:pw@host=x", "TOKEN_NAME=sk-live-1234", "postgres://u:hunter2@h/d", "NAME: with-space", "a:b"] {
            let why = parse_pass_env_name(given).unwrap_err();
            for piece in ["https", "user", "pw@host", "TOKEN_NAME", "sk-live", "hunter2", "with-space", "postgres"] {
                assert!(!why.contains(piece), "`{given}` was repeated through `{piece}`: {why}");
            }
        }
    }

    #[test]
    fn a_hide_path_is_trimmed_not_empty_and_never_repeated_when_refused() {
        assert_eq!(parse_hide_path(" ~/.secrets/x "), Ok(PathBuf::from("~/.secrets/x")));
        assert!(parse_hide_path("").unwrap_err().contains("needs a path"));
        assert!(parse_hide_path("   ").is_err());
        let why = parse_hide_path("/with/nul\0inside").unwrap_err();
        assert!(!why.contains("/with/nul") && !why.contains("inside"), "{why}");
    }

    #[test]
    fn hidden_paths_are_added_never_replaced_flags_first_then_nk_hide_without_repeats() {
        let env = env_of(&[("HOME", "/h"), ("NK_HIDE", "~/b:/c::/a")]);
        let flags = SandboxFlags { hide: paths(&["/a", "/z"]), ..SandboxFlags::default() };
        assert_eq!(flags.resolve(&env).unwrap().hide, paths(&["/a", "/z", "/h/b", "/c"]), "the flags' paths, then the variable's, each once");
        assert_eq!(SandboxFlags::default().resolve(&env).unwrap().hide, paths(&["/h/b", "/c", "/a"]), "the variable alone still counts");
        assert!(SandboxFlags::default().resolve(&env_of(&[])).unwrap().hide.is_empty());
        let file = SandboxFlags { hide: paths(&["/file", "/a"]), ..SandboxFlags::default() };
        assert_eq!(flags.over(&file).hide, paths(&["/a", "/z", "/file"]), "the settings file's paths are added to the flags', not put in their place");
        assert_eq!(flags.over(&file).resolve(&env).unwrap().hide, paths(&["/a", "/z", "/file", "/h/b", "/c"]));
    }

    #[test]
    fn a_hidden_path_is_added_to_the_list_whole_and_wins_over_the_same_path_made_readable() {
        let mut config = config_with_secrets();
        let mut with = settings(true, &[], &["/w/serve.json"]);
        with.hide = paths(&["~/.alluka/engine/serve.json", "rel/token", "/w/serve.json", "/h/.ssh"]);
        let warnings = apply(&with, &mut config, Some(Path::new("/h")), Some(Path::new("/w")));
        assert!(config.unreadable_paths.contains(&PathBuf::from("/h/.alluka/engine/serve.json")), "{:?}", config.unreadable_paths);
        assert!(config.unreadable_paths.contains(&PathBuf::from("/w/rel/token")), "a relative path is made whole against the folder nk was started in: {:?}", config.unreadable_paths);
        assert_eq!(config.unreadable_paths.iter().filter(|p| p.as_path() == Path::new("/h/.ssh")).count(), 1, "no repeats");
        assert!(config.unreadable_paths.contains(&PathBuf::from("/w/serve.json")) && !config.readable_paths.contains(&PathBuf::from("/w/serve.json")));
        assert!(warnings.iter().any(|w| w.contains("both readable and hidden")), "{warnings:?}");
        // With the sandbox off nothing is hidden, and nothing is said about it.
        let mut off = config_with_secrets();
        let mut off_settings = settings(false, &[], &[]);
        off_settings.hide = paths(&["/x"]);
        assert!(apply(&off_settings, &mut off, None, None).is_empty());
        assert!(!off.unreadable_paths.contains(&PathBuf::from("/x")));
    }

    #[test]
    fn pass_env_names_are_added_never_replaced_flags_first_then_nk_pass_env_without_repeats() {
        let env = env_of(&[("NK_PASS_ENV", "AWS_PROFILE:GH_TOKEN")]);
        let flags = SandboxFlags { pass_env: names(&["GH_TOKEN", "NPM_TOKEN"]), ..SandboxFlags::default() };
        let resolved = flags.resolve(&env).unwrap();
        assert_eq!(resolved.pass_env, names(&["GH_TOKEN", "NPM_TOKEN", "AWS_PROFILE"]), "the flags' names, then the variable's, each once");
        assert_eq!(SandboxFlags::default().resolve(&env).unwrap().pass_env, names(&["AWS_PROFILE", "GH_TOKEN"]), "the variable alone still counts");
        assert!(SandboxFlags::default().resolve(&env_of(&[])).unwrap().pass_env.is_empty());
    }

    #[test]
    fn the_settings_file_and_the_command_line_pass_names_are_a_union_not_a_replacement() {
        let file = SandboxFlags { pass_env: names(&["FROM_FILE", "SHARED"]), ..SandboxFlags::default() };
        let flags = SandboxFlags { pass_env: names(&["SHARED", "FROM_FLAG"]), ..SandboxFlags::default() };
        assert_eq!(flags.over(&file).pass_env, names(&["SHARED", "FROM_FLAG", "FROM_FILE"]), "the flags' names first, then the file's, no repeats");
        assert_eq!(SandboxFlags::default().over(&file).pass_env, names(&["FROM_FILE", "SHARED"]));
        assert_eq!(flags.over(&SandboxFlags::default()).pass_env, names(&["SHARED", "FROM_FLAG"]));
        let settled = flags.over(&file).resolve(&env_of(&[("NK_PASS_ENV", "FROM_ENV:FROM_FILE")])).unwrap();
        assert_eq!(settled.pass_env, names(&["SHARED", "FROM_FLAG", "FROM_FILE", "FROM_ENV"]));
    }

    /// A confined writer's tool caches are nk's own under the home folder, and with the sandbox off there are none.
    #[test]
    fn apply_gives_a_confined_writer_nks_own_caches_under_the_home_folder() {
        let mut config = config_with_secrets();
        apply(&settings(true, &[], &[]), &mut config, Some(Path::new("/h")), None);
        assert_eq!(config.nk_caches_dir, Some(PathBuf::from("/h/.alluka/engine/caches")));
        assert!(config.discover_tool_caches, "the tool caches stay on: they are nk's now");
        let mut config = config_with_secrets();
        apply(&settings(true, &[], &[]), &mut config, None, None);
        assert_eq!(config.nk_caches_dir, None, "no home folder, no caches to give");
        let mut config = config_with_secrets();
        apply(&settings(false, &[], &[]), &mut config, Some(Path::new("/h")), None);
        assert_eq!(config.nk_caches_dir, None, "an unconfined worker uses the person's own caches, as it can touch anything");
    }

    #[test]
    fn apply_gives_the_worker_exactly_the_settled_names_and_does_not_read_the_variable_itself() {
        let mut config = config_with_secrets();
        config.pass_env = names(&["STALE"]);
        let mut with = settings(true, &[], &[]);
        with.pass_env = names(&["GH_TOKEN", "AWS_PROFILE"]);
        apply(&with, &mut config, None, None);
        assert_eq!(config.pass_env, names(&["GH_TOKEN", "AWS_PROFILE"]));
        apply(&settings(false, &[], &[]), &mut config, None, None);
        assert!(config.pass_env.is_empty(), "no settled names, none passed, whatever the process's own NK_PASS_ENV says");
    }

    #[test]
    fn the_line_says_on_with_counts_and_off_in_capitals() {
        let mut config = config_with_secrets();
        apply(&settings(true, &["/a", "/b"], &[]), &mut config, None, None);
        assert_eq!(
            sandbox_line(&config),
            "sandbox: on (writing workers are confined to their workspace and the temp folders and 2 extra folders; 3 credential paths hidden)"
        );
        config.writable_dirs = paths(&["/a"]);
        config.unreadable_paths = paths(&["/h/.ssh"]);
        assert!(sandbox_line(&config).contains("and 1 extra folder;") && sandbox_line(&config).contains("1 credential path hidden"));
        config.writable_dirs.clear();
        config.unreadable_paths.clear();
        assert_eq!(
            sandbox_line(&config),
            "sandbox: on (writing workers are confined to their workspace and the temp folders; no credential paths hidden)"
        );
        apply(&settings(false, &[], &[]), &mut config, None, None);
        assert_eq!(sandbox_line(&config), "sandbox: OFF (writing workers can change and read anything you can)");
    }

    #[test]
    fn a_half_confined_config_is_not_called_on() {
        let config = WorkerConfig { codex_write_sandbox: CodexWriteSandbox::Off, ..WorkerConfig::default() };
        assert!(sandbox_line(&config).starts_with("sandbox: partly on"), "{}", sandbox_line(&config));
    }
}
