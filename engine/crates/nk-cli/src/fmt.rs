//! Small text helpers shared by every printed line.

use nk_core::Event;
use nk_engine::CostFloor;

/// A duration the way people read it: `850ms`, `1.2s`, `2m05s`, `1h02m`.
/// Tenths of a second are cut, never rounded up, so `59.9s` never shows as `60.0s`.
pub(crate) fn duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}.{}s", ms / 1_000, (ms % 1_000) / 100)
    } else if ms < 3_600_000 {
        let secs = ms / 1_000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        let mins = ms / 60_000;
        format!("{}h{:02}m", mins / 60, mins % 60)
    }
}

/// A cost in dollars, or `cost unknown` when some attempt reported none.
pub(crate) fn cost(usd: Option<f64>) -> String {
    match usd {
        Some(value) => format!("${value:.4}"),
        None => "cost unknown".to_string(),
    }
}

/// A cost that may be only a floor: the exact cost when `total` is known, else what the attempts
/// that did report add up to, with how many reported nothing (`at least $1.2000 (2 attempts with
/// no cost reported)`). `cost unknown` when no attempt reported a cost, so there is no floor.
pub(crate) fn cost_or_floor(total: Option<f64>, floor: Option<&CostFloor>) -> String {
    match (total, floor) {
        (Some(_), _) | (None, None) => cost(total),
        (None, Some(floor)) if floor.is_floor() => floor.describe(),
        (None, Some(_)) => cost(None),
    }
}

/// [`cost_or_floor`] for a run whose events are at hand.
pub(crate) fn run_cost(total: Option<f64>, events: &[Event]) -> String {
    cost_or_floor(total, Some(&CostFloor::from_events(events, None)))
}

/// The first line that has any text on it, trimmed. Empty when there is none.
pub(crate) fn first_line(text: &str) -> &str {
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

/// The last line that has any text on it, trimmed. Empty when there is none.
pub(crate) fn last_line(text: &str) -> &str {
    text.lines().map(str::trim).rev().find(|l| !l.is_empty()).unwrap_or("")
}

/// Cuts `text` to at most `max` characters, ending in `…` when something was cut.
pub(crate) fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// `1 file`, `3 files`.
pub(crate) fn count(n: usize, noun: &str) -> String {
    if n == 1 { format!("1 {noun}") } else { format!("{n} {noun}s") }
}

/// The first eight characters of a commit id.
pub(crate) fn short_commit(commit: &str) -> String {
    commit.chars().take(8).collect()
}

/// A check's command as a person should read it. When the argv is a shell running one
/// script (`bash -o pipefail -c SCRIPT`, which is what `nk-spec` makes of every text check,
/// or the older `sh -c SCRIPT`) the script alone is shown, as the person wrote it; a script
/// of several lines shows its first line and `…`. Any other argv is shown as shell text
/// that runs exactly that argv (`nk_engine::shell_quote_argv`).
pub(crate) fn command_text(argv: &[String]) -> String {
    let script = match argv {
        [shell, o, pipefail, c, script] if shell == "bash" && o == "-o" && pipefail == "pipefail" && c == "-c" => Some(script),
        [shell, c, script] if shell == "sh" && c == "-c" => Some(script),
        _ => None,
    };
    match script {
        Some(script) => {
            let script = script.trim();
            if script.lines().count() > 1 { format!("{} …", first_line(script)) } else { script.to_string() }
        }
        None => nk_engine::shell_quote_argv(argv),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn durations_use_the_unit_people_expect() {
        assert_eq!(duration(0), "0ms");
        assert_eq!(duration(999), "999ms");
        assert_eq!(duration(1_200), "1.2s");
        assert_eq!(duration(59_999), "59.9s");
        assert_eq!(duration(60_000), "1m00s");
        assert_eq!(duration(125_000), "2m05s");
        assert_eq!(duration(3_720_000), "1h02m");
    }

    #[test]
    fn a_missing_cost_is_never_shown_as_zero() {
        assert_eq!(cost(Some(0.5)), "$0.5000");
        assert_eq!(cost(None), "cost unknown");
    }

    #[test]
    fn a_cost_with_some_attempts_unreported_is_a_floor_not_unknown() {
        let floor = CostFloor { known_usd: 1.25, priced_attempts: 3, unknown_attempts: 2 };
        assert_eq!(cost_or_floor(None, Some(&floor)), "at least $1.2500 (2 attempts with no cost reported)");
        assert_eq!(cost_or_floor(None, Some(&CostFloor { known_usd: 0.0, priced_attempts: 1, unknown_attempts: 1 })), "at least $0.0000 (1 attempt with no cost reported)", "a priced attempt can cost nothing");
        assert_eq!(cost_or_floor(None, Some(&CostFloor { known_usd: 0.0, priced_attempts: 0, unknown_attempts: 2 })), "cost unknown", "nothing was priced, so there is no floor");
        assert_eq!(cost_or_floor(Some(3.0), Some(&floor)), "$3.0000", "a known total wins");
        assert_eq!(cost_or_floor(None, None), "cost unknown");
        assert_eq!(cost_or_floor(None, Some(&CostFloor::default())), "cost unknown", "nothing known, nothing to floor");
    }

    #[test]
    fn clip_cuts_on_a_character_boundary_and_marks_the_cut() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("héllo wörld", 6), "héllo…");
    }

    #[test]
    fn first_and_last_line_skip_blank_lines() {
        assert_eq!(first_line("\n  \n a \n b\n"), "a");
        assert_eq!(last_line("a\n b \n\n"), "b");
        assert_eq!(first_line(""), "");
    }

    #[test]
    fn counts_pluralise() {
        assert_eq!(count(1, "file"), "1 file");
        assert_eq!(count(0, "file"), "0 files");
    }

    #[test]
    fn the_bash_pipefail_form_shows_the_script_alone() {
        assert_eq!(command_text(&argv(&["bash", "-o", "pipefail", "-c", "cargo test -p parser"])), "cargo test -p parser");
        assert_eq!(command_text(&argv(&["bash", "-o", "pipefail", "-c", "cargo test | tail -n 5"])), "cargo test | tail -n 5");
        assert_eq!(command_text(&argv(&["bash", "-o", "pipefail", "-c", "  test \"$(x)\" = y \n"])), "test \"$(x)\" = y");
    }

    #[test]
    fn the_old_sh_form_shows_the_script_alone_too() {
        assert_eq!(command_text(&argv(&["sh", "-c", "cargo test && cargo clippy"])), "cargo test && cargo clippy");
    }

    #[test]
    fn a_script_of_several_lines_shows_its_first_line() {
        assert_eq!(command_text(&argv(&["bash", "-o", "pipefail", "-c", "set -e\ncargo build\ncargo test"])), "set -e …");
    }

    #[test]
    fn any_other_argv_is_shown_quoted_so_it_reads_back_exactly() {
        assert_eq!(command_text(&argv(&["cargo", "test", "-p", "x"])), "cargo test -p x");
        assert_eq!(command_text(&argv(&["grep", "a b", "it's"])), "grep 'a b' 'it'\\''s'");
        // Near misses are not mistaken for a shell script.
        assert_eq!(command_text(&argv(&["bash", "-c", "x y"])), "bash -c 'x y'");
        assert_eq!(command_text(&argv(&["bash", "-o", "pipefail", "-c"])), "bash -o pipefail -c");
        assert_eq!(command_text(&argv(&["sh", "-c", "a", "b"])), "sh -c a b");
    }
}
