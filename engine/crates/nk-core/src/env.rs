//! What a child process (a worker or a check) inherits from the process that starts it. One rule,
//! written once: `nk-worker` and `nk-check` both call it.
//!
//! A child gets its parent's variables without the ones that carry a sign-in or reach an agent.
//! A name is dropped when it contains `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`,
//! `COOKIE`, `SESSION` or `PRIVATE`, ends in `_KEY` or `_AUTH`, is `SSH_AUTH_SOCK`,
//! `SSH_AGENT_PID` or `GPG_AGENT_INFO`, or starts with `NIKA_` (the app Nanika's variables), `CREW_` (their old names), `NK_`, `AWS_`, `GH_`, `GITHUB_`,
//! `OPENAI_`, `ANTHROPIC_`, `GOOGLE_`, `AZURE_` or `LINEAR_` (case does not matter).
//!
//! A variable is also dropped, whatever its name, when its value holds an address that carries a
//! secret: `scheme://user:password@host`, or an address with `password`, `passwd`, `pwd`, `token`,
//! `secret`, `key` or `auth` as the name of a query item (`https://host/x?token=…`). A scheme is
//! letters, digits, `+`, `.` and `-` after a first letter, as an address allows; text before `://`
//! that is not one is not an address. The name is listed by the doctor; the value never is.
//!
//! Kept in spite of the name rule, because they carry no sign-in: `SECURITYSESSIONID`,
//! `TERM_SESSION_ID`, `XDG_SESSION_TYPE`, `XDG_SESSION_CLASS`, `XDG_SESSION_ID` and
//! `XDG_SESSION_DESKTOP`. Let through, because the runtime itself needs them when the person signs
//! in with a key or a token and not a login: `ANTHROPIC_API_KEY` and `CLAUDE_CODE_OAUTH_TOKEN` for
//! a Claude worker, `OPENAI_API_KEY` and `CODEX_API_KEY` for a Codex worker; a check is no
//! runtime and gets none of them. A name the person lets through by exact name (`--pass-env`, the
//! `pass_env` setting, or the parent's own `NK_PASS_ENV` variable, names separated by `:`) is
//! passed too. The variables the engine sets itself are set after this filter and so are never
//! lost to it.
//!
//! The same rule tells the log's redactor which values to take out of what a tool printed
//! ([`sensitive_vars`], with the reason each value is sensitive) and which secret parts of a
//! printed address to mask whether or not a variable held it ([`passwords_in`],
//! [`secret_query_items_in`]). The cleaner that does the taking out, for everything that is
//! written to a run's log, uploaded to Nanika or said in a thread, lives beside it (see
//! [`Cleaner`], [`Door`] and the type of text that has been through it, [`Clean`]).

use crate::Runtime;
use std::ffi::OsString;

#[path = "env_clean.rs"]
mod clean;
#[path = "env_shapes.rs"]
mod shapes;
pub use clean::{Clean, Cleaner, Door, MASK, MIN_VALUE_LEN, clean, process, short_value_names};

/// The variable that lists names to let through, separated by `:`.
pub const PASS_VARIABLE: &str = "NK_PASS_ENV";

/// Words that make a name sensitive wherever they appear in it.
const CONTAINS: [&str; 8] = ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "COOKIE", "SESSION", "PRIVATE"];
/// Endings that make a name sensitive.
const ENDS_WITH: [&str; 2] = ["_KEY", "_AUTH"];
/// Names that are sensitive as a whole.
const EXACT: [&str; 3] = ["SSH_AUTH_SOCK", "SSH_AGENT_PID", "GPG_AGENT_INFO"];
/// Beginnings that make a name sensitive.
const STARTS_WITH: [&str; 11] =
    ["NIKA_", "CREW_", "NK_", "AWS_", "GH_", "GITHUB_", "OPENAI_", "ANTHROPIC_", "GOOGLE_", "AZURE_", "LINEAR_"];
/// Names the word rule would drop that carry no sign-in (session plumbing), kept as written.
const NOT_SENSITIVE: [&str; 6] =
    ["SECURITYSESSIONID", "TERM_SESSION_ID", "XDG_SESSION_TYPE", "XDG_SESSION_CLASS", "XDG_SESSION_ID", "XDG_SESSION_DESKTOP"];
/// Query-item names that mark an address as carrying a secret.
const QUERY_WORDS: [&str; 7] = ["password", "passwd", "pwd", "token", "secret", "key", "auth"];

/// Whether the rules on the name alone would drop `name`, before the runtime's own keys and the
/// person's exceptions are considered.
pub fn name_matches_the_rules(name: &str) -> bool {
    if NOT_SENSITIVE.contains(&name) {
        return false;
    }
    let upper = name.to_ascii_uppercase();
    CONTAINS.iter().any(|word| upper.contains(word))
        || ENDS_WITH.iter().any(|end| upper.ends_with(end))
        || EXACT.contains(&upper.as_str())
        || STARTS_WITH.iter().any(|start| upper.starts_with(start))
}

/// One address found in a piece of text.
struct Address<'a> {
    /// The text between `://` and the end of the host part (`user:password@host`).
    authority: &'a str,
    /// The query items' text (between `?` and `#`), empty when there is none.
    query: &'a str,
}

/// Whether `c` ends an address: white space, a quote, an angle bracket or a backtick.
fn ends_address(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`')
}

/// The query items of what follows an address's host (`/path?a=1&b=2#fragment`): empty when there
/// is no `?`, or when the first `?` comes after a `#` (it is part of the fragment).
fn query_of(tail: &str) -> &str {
    match tail.split_once('?') {
        Some((before, query)) if !before.contains('#') => query.split('#').next().unwrap_or(""),
        _ => "",
    }
}

/// Every address in `text`, in order. The scheme is the run of letters, digits, `+`, `.` and `-`
/// just before `://`, and it must start with a letter; anything else is not an address.
fn addresses(text: &str) -> Vec<Address<'_>> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let before = &rest[..at];
        let run_len: usize = before.chars().rev().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')).map(char::len_utf8).sum();
        let scheme = &before[before.len() - run_len..];
        let after = &rest[at + 3..];
        if scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
            let token = &after[..after.find(ends_address).unwrap_or(after.len())];
            let authority_len = token.find(['/', '?', '#']).unwrap_or(token.len());
            found.push(Address { authority: &token[..authority_len], query: query_of(&token[authority_len..]) });
        }
        rest = after;
    }
    found
}

/// The password of an authority (`user:password@host`): non-empty only when there is a user part
/// with a `:` and something after it.
fn password_of(authority: &str) -> Option<&str> {
    let (userinfo, _host) = authority.rsplit_once('@')?;
    let (_user, password) = userinfo.split_once(':')?;
    (!password.is_empty()).then_some(password)
}

/// Whether a query item's name looks like it carries a secret: one of `password`, `passwd`, `pwd`,
/// `token`, `secret`, `key`, `auth` as a word of the name (`api_key`, `apiKey`, `x-auth`), or
/// `password`, `passwd`, `token` or `secret` anywhere in it (`access_token`, `clientsecret`).
fn query_name_is_secret(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if ["password", "passwd", "token", "secret"].iter().any(|word| lower.contains(word)) || lower.ends_with("apikey") {
        return true;
    }
    // Words of the name: split at anything that is not a letter or digit, and before an upper-case
    // letter that follows a lower-case one (`apiKey`).
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            words.push(std::mem::take(&mut current));
            previous_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && previous_lower {
            words.push(std::mem::take(&mut current));
        }
        previous_lower = c.is_ascii_lowercase();
        current.push(c.to_ascii_lowercase());
    }
    words.push(current);
    words.iter().any(|word| QUERY_WORDS.contains(&word.as_str()))
}

/// Whether `value` holds an address that carries a secret: `scheme://user:password@host`, or an
/// address with a secret-looking query name (`?password=…`, `?token=…`). Every address in the
/// value is looked at, so a list of them counts. A user with no password (`ssh://git@host`), an
/// empty password and a query word in the path or after `#` do not.
pub fn value_has_a_password(value: &str) -> bool {
    addresses(value).iter().any(|address| {
        password_of(address.authority).is_some()
            || address.query.split(['&', ';']).any(|item| query_name_is_secret(item.split_once('=').map_or(item, |(name, _)| name)))
    })
}

/// The password of every `scheme://user:password@host` in `text`, each once, in order. Used to
/// take a password out of what a tool printed even when it was never in an environment variable.
pub fn passwords_in(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for address in addresses(text) {
        if let Some(password) = password_of(address.authority)
            && !found.iter().any(|p| p == password)
        {
            found.push(password.to_string());
        }
    }
    found
}

/// The query items of every address in `text` whose name says it carries a secret (`token`,
/// `password`, `key`, `auth` and the rest of the list above) and whose value is not empty, as
/// `(name, value)`, each pair once, in order. Used to mask what a tool printed (`?token=…`) whether
/// or not an environment variable held the address.
pub fn secret_query_items_in(text: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for address in addresses(text) {
        for item in address.query.split(['&', ';']) {
            if let Some((name, value)) = item.split_once('=')
                && !value.is_empty()
                && query_name_is_secret(name)
                && !found.iter().any(|(n, v)| n == name && v == value)
            {
                found.push((name.to_string(), value.to_string()));
            }
        }
    }
    found
}

/// The key variables the runtime itself needs, when the person signs in with a key or a token.
/// A check (no runtime) needs none.
fn runtime_keys(runtime: Option<Runtime>) -> &'static [&'static str] {
    match runtime {
        Some(Runtime::Claude) => &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
        Some(Runtime::Codex) => &["OPENAI_API_KEY", "CODEX_API_KEY"],
        None => &[],
    }
}

/// What happens to one name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// Not sensitive: inherited.
    Kept,
    /// Sensitive, and not inherited.
    Dropped,
    /// Sensitive, and inherited anyway: the runtime needs it or the person asked.
    LetThrough,
}

/// Whether `name` with `value` is sensitive: by its name, or because its value is an address that
/// carries a secret.
fn sensitive(name: &str, value: &str) -> bool {
    name_matches_the_rules(name) || value_has_a_password(value)
}

/// What happens to the variable `name` holding `value` for a child of `runtime` (`None`: a check),
/// with `pass_env` names let through. The value is only looked at, never kept.
pub fn fate(name: &str, value: &str, runtime: Option<Runtime>, pass_env: &[String]) -> Fate {
    if !sensitive(name, value) {
        return Fate::Kept;
    }
    if runtime_keys(runtime).contains(&name) || pass_env.iter().any(|p| p == name) {
        return Fate::LetThrough;
    }
    Fate::Dropped
}

/// The names a `:`-separated list holds: blanks ignored.
pub fn split_names(text: &str) -> Vec<String> {
    text.split(':').map(str::trim).filter(|name| !name.is_empty()).map(str::to_string).collect()
}

/// `pass_env` and the names in the parent's own `NK_PASS_ENV`, together.
fn with_parents_pass_list(parent: &[(OsString, OsString)], pass_env: &[String]) -> Vec<String> {
    let mut pass: Vec<String> = pass_env.to_vec();
    for (name, value) in parent {
        if name == PASS_VARIABLE
            && let Some(text) = value.to_str()
        {
            pass.extend(split_names(text));
        }
    }
    pass
}

/// The variables a child inherits: every one of `parent` that is not dropped. The names in
/// `pass_env` and in the parent's own `NK_PASS_ENV` are let through. A name that is not text
/// cannot be matched against the rules and is not passed on.
pub fn inherited(parent: impl IntoIterator<Item = (OsString, OsString)>, runtime: Option<Runtime>, pass_env: &[String]) -> Vec<(OsString, OsString)> {
    let parent: Vec<(OsString, OsString)> = parent.into_iter().collect();
    let pass = with_parents_pass_list(&parent, pass_env);
    parent
        .into_iter()
        .filter(|(name, value)| match name.to_str() {
            Some(text) => fate(text, &value.to_string_lossy(), runtime, &pass) != Fate::Dropped,
            None => false,
        })
        .collect()
}

/// Which names the rules drop from an environment, and which sensitive names are let through, for
/// the doctor. Names only; a value is never read into the result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvReport {
    /// Names a child does not inherit, sorted.
    pub dropped: Vec<String>,
    /// Of those, the names dropped only because their value carries a secret address (their names
    /// do not look sensitive), sorted.
    pub dropped_for_value: Vec<String>,
    /// Sensitive names a child inherits anyway (the runtime's own key, or a name passed through),
    /// sorted.
    pub let_through: Vec<String>,
}

/// The report for a set of variables (name and value). Only the names go into the result.
pub fn report_for(vars: impl IntoIterator<Item = (String, String)>, runtime: Option<Runtime>, pass_env: &[String]) -> EnvReport {
    let mut report = EnvReport::default();
    for (name, value) in vars {
        match fate(&name, &value, runtime, pass_env) {
            Fate::Kept => {}
            Fate::Dropped => {
                if !name_matches_the_rules(&name) {
                    report.dropped_for_value.push(name.clone());
                }
                report.dropped.push(name);
            }
            Fate::LetThrough => report.let_through.push(name),
        }
    }
    for list in [&mut report.dropped, &mut report.dropped_for_value, &mut report.let_through] {
        list.sort();
        list.dedup();
    }
    report
}

/// The values of the variables the rule treats as sensitive (dropped, or let through because the
/// runtime or the person asked), longest first, each once, empty ones left out. The log's redactor
/// uses them to take a value out of anything a tool prints, so a value the child never got cannot
/// come back through the log. The parent's own `NK_PASS_ENV` counts, as it does for the child.
pub fn sensitive_values(vars: impl IntoIterator<Item = (OsString, OsString)>, runtime: Option<Runtime>, pass_env: &[String]) -> Vec<String> {
    let mut values: Vec<String> = sensitive_vars(vars, runtime, pass_env).into_iter().map(|found| found.value).collect();
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    values.dedup();
    values
}

/// Why the rule treats a variable's value as sensitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Its name is one the rules name (or the runtime's own key): the value is a secret of its own.
    Name,
    /// Only its value says so: it holds an address that carries a secret, and the variable is
    /// ordinary otherwise.
    Address,
}

/// The value of a variable the rule treats as sensitive, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SensitiveVar {
    /// The value, never empty.
    pub value: String,
    /// What makes it sensitive.
    pub why: Why,
}

/// The variables the rule treats as sensitive (dropped, or let through because the runtime or the
/// person asked), with the reason for each, in the order given, empty values left out. A variable
/// whose name the rules name is [`Why::Name`] even when its value also holds an address.
pub fn sensitive_vars(vars: impl IntoIterator<Item = (OsString, OsString)>, runtime: Option<Runtime>, pass_env: &[String]) -> Vec<SensitiveVar> {
    let vars: Vec<(OsString, OsString)> = vars.into_iter().collect();
    let pass = with_parents_pass_list(&vars, pass_env);
    let mut found: Vec<SensitiveVar> = Vec::new();
    for (name, value) in &vars {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else { continue };
        if value.is_empty() || fate(name, value, runtime, &pass) == Fate::Kept {
            continue;
        }
        let why = if name_matches_the_rules(name) || runtime_keys(runtime).contains(&name) { Why::Name } else { Why::Address };
        found.push(SensitiveVar { value: value.to_string(), why });
    }
    found
}

#[cfg(test)]
#[path = "env_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "env_round6_tests.rs"]
mod round6_tests;
