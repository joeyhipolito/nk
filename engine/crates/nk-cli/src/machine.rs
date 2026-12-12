//! This computer's name, for a run's place: `scutil --get ComputerName` on macOS (the name the
//! person gave it, such as "Joan's MacBook"), else the host name. Never fails: a name that cannot
//! be read is left out.

use nk_core::Named;
use std::process::{Command, Stdio};

/// What a program printed, trimmed, when it ran and printed something.
fn printed(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// The computer's name as the system gives it.
fn read_name() -> Option<String> {
    let friendly = if cfg!(target_os = "macos") { printed("scutil", &["--get", "ComputerName"]) } else { None };
    friendly.or_else(|| printed("hostname", &[])).or_else(|| std::env::var("HOSTNAME").ok().map(|h| h.trim().to_string()).filter(|h| !h.is_empty()))
}

/// This computer, with no id, as `reader` names it. `None` when `reader` gives nothing.
pub(crate) fn named_by(reader: &dyn Fn() -> Option<String>) -> Option<Named> {
    reader().map(|name| name.trim().to_string()).filter(|name| !name.is_empty()).map(|name| Named { id: None, name })
}

/// This computer, as the system names it, with no id.
pub(crate) fn this_computer() -> Option<Named> {
    named_by(&read_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_was_read_is_kept_without_an_id() {
        assert_eq!(named_by(&|| Some("  Joan's MacBook\n".into())), Some(Named { id: None, name: "Joan's MacBook".into() }));
    }

    #[test]
    fn a_name_that_cannot_be_read_or_is_empty_is_left_out() {
        assert_eq!(named_by(&|| None), None);
        assert_eq!(named_by(&|| Some("   ".into())), None);
    }

    #[test]
    fn the_real_name_is_never_empty_when_there_is_one() {
        if let Some(named) = this_computer() {
            assert!(!named.name.is_empty() && named.id.is_none());
        }
    }
}
