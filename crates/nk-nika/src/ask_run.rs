//! Whether this `nika` program lets a question name the run it is about (`nika ask ... --run <run id>`).
//!
//! A `nika` that does not know the flag could take it into the question's words, so the loop asks the
//! program once what `ask` takes: its help names `--run` on the `ask` entry when it does ("ask (--options
//! and/or --text, --run)"). A help that cannot be read counts as "does not take it".

use crate::NikaCli;
use crate::command::Arg;

/// Whether the `ask` entry of a `nika` help text names `--run`.
pub fn help_names_run_on_ask(help: &str) -> bool {
    help_names_on_ask(help, "--run")
}

/// Whether the `ask` entry of a `nika` help text names `--choices`: a `nika` that does, also takes `--summary` and `--about`
/// (they came together), and a question may say what each answer does.
pub fn help_names_choices_on_ask(help: &str) -> bool {
    help_names_on_ask(help, "--choices")
}

/// What the `ask` entry of a `nika` help text takes, of the flags a question may carry beyond its words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AskFlags {
    /// `--run`: a question may name the run it is about.
    pub run: bool,
    /// `--choices` (with `--summary` and `--about`): a question may say what each answer does.
    pub choices: bool,
}

/// Whether the `ask` entry of a `nika` help text names `flag`.
fn help_names_on_ask(help: &str, flag: &str) -> bool {
    help.lines().any(|line| {
        // A line is `Label: entry, entry (flag, flag), entry`; the commas inside the brackets belong to the entry.
        let list = line.split_once(": ").map_or(line, |(_, rest)| rest);
        entries(list).into_iter().any(|entry| {
            let Some((name, flags)) = entry.trim().split_once(" (") else { return false };
            name == "ask" && flags.trim_end().trim_end_matches(')').split(',').any(|named| named.trim() == flag)
        })
    })
}

/// The entries of a help line: split at the commas that are not inside brackets.
fn entries(list: &str) -> Vec<&str> {
    let (mut found, mut depth, mut from) = (Vec::new(), 0u32, 0usize);
    for (at, c) in list.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                found.push(&list[from..at]);
                from = at + 1;
            }
            _ => {}
        }
    }
    found.push(&list[from..]);
    found
}

impl NikaCli {
    /// Asks the program what `ask` takes (`nika help`), and whether that names `--run`. An answer that
    /// cannot be had or read is "no".
    pub fn ask_takes_run(&self) -> bool {
        self.ask_flags().run
    }

    /// Asks the program what `ask` takes (`nika help`, once) and reads both flags from the one answer. An answer that cannot be
    /// had or read says no to both.
    pub fn ask_flags(&self) -> AskFlags {
        match self.run(&[Arg::literal("help")], None) {
            Ok(help) => AskFlags { run: help_names_run_on_ask(&help), choices: help_names_choices_on_ask(&help) },
            Err(_) => AskFlags::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    const NEW: &str = "Agents: state, tasks, task, task create, ask (--options and/or --text, --run), screen put, run create (--run)\n";
    const OLD: &str = "Agents: state, tasks, task, task create, ask (--options and/or --text), screen put, run create, run append\n";

    #[test]
    fn the_flag_is_taken_only_when_the_ask_entry_names_it() {
        assert!(help_names_run_on_ask(NEW));
        assert!(!help_names_run_on_ask(OLD));
        // `--run` on another entry is not `ask`'s, and a word that only contains it is not the flag.
        assert!(!help_names_run_on_ask("Agents: ask (--options), run create (--run)\n"));
        assert!(!help_names_run_on_ask("Agents: ask (--options, --runner)\n"));
        assert!(!help_names_run_on_ask("Agents: task ask (--run)\n"), "`task ask` is not `ask`");
        assert!(!help_names_run_on_ask(""));
        assert!(!help_names_run_on_ask("not a help at all"));
    }

    fn program(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("crew");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    const CHOICES: &str = "Agents: state, tasks, task, task create, ask (--options and/or --text, --run, --choices, --summary, --about), screen put\n";

    #[test]
    fn the_choices_are_taken_only_when_the_ask_entry_names_them() {
        assert!(help_names_choices_on_ask(CHOICES));
        assert!(!help_names_choices_on_ask(NEW), "a nika that takes --run does not for that take --choices");
        assert!(!help_names_choices_on_ask(OLD));
        assert!(!help_names_choices_on_ask("Agents: ask (--options), run create (--choices)\n"), "`--choices` on another entry is not `ask`'s");
        assert!(!help_names_choices_on_ask("Agents: ask (--options, --choicesx)\n"), "a word that only contains the flag is not the flag");
        assert!(!help_names_choices_on_ask(""));
        assert!(help_names_run_on_ask(CHOICES), "the same help still names --run");
    }

    #[test]
    fn one_look_at_the_help_says_what_ask_takes_and_a_help_that_cannot_be_read_says_no_to_both() {
        let dir = tempfile::tempdir().unwrap();
        let both = NikaCli::new(program(dir.path(), &format!("[ \"$1\" = help ] && printf '%s' '{CHOICES}'")), None, None, Duration::from_secs(5));
        assert_eq!(both.ask_flags(), AskFlags { run: true, choices: true });
        let dir = tempfile::tempdir().unwrap();
        let only_run = NikaCli::new(program(dir.path(), &format!("[ \"$1\" = help ] && printf '%s' '{NEW}'")), None, None, Duration::from_secs(5));
        assert_eq!(only_run.ask_flags(), AskFlags { run: true, choices: false });
        let dir = tempfile::tempdir().unwrap();
        let broken = NikaCli::new(program(dir.path(), "echo 'crew: cannot reach the server' >&2; exit 1"), None, None, Duration::from_secs(5));
        assert_eq!(broken.ask_flags(), AskFlags::default());
        assert_eq!(AskFlags::default(), AskFlags { run: false, choices: false });
    }

    #[test]
    fn the_program_is_asked_once_for_its_help_and_one_that_cannot_be_read_says_no() {
        let dir = tempfile::tempdir().unwrap();
        let takes = NikaCli::new(program(dir.path(), &format!("[ \"$1\" = help ] && printf '%s' '{NEW}'")), None, None, Duration::from_secs(5));
        assert!(takes.ask_takes_run());
        let dir = tempfile::tempdir().unwrap();
        let old = NikaCli::new(program(dir.path(), &format!("[ \"$1\" = help ] && printf '%s' '{OLD}'")), None, None, Duration::from_secs(5));
        assert!(!old.ask_takes_run());
        let dir = tempfile::tempdir().unwrap();
        let broken = NikaCli::new(program(dir.path(), "echo 'crew: cannot reach the server' >&2; exit 1"), None, None, Duration::from_secs(5));
        assert!(!broken.ask_takes_run());
        assert!(!NikaCli::new("/nonexistent/crew", None, None, Duration::from_secs(5)).ask_takes_run());
    }
}
