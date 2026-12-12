//! Round 8 (the seventh outside review): words are a type, and what a failed program printed is
//! cleaned whole and only then cut. Tested against fake `nika` scripts.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::env::clean;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

/// A fake `nika` that records every call whole and fails in the ways the files in its folder say.
const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
record=""
for a in "$@"; do record="$record$(printf '%s\037' "$a")"; done
printf '%s\036' "$record" >> "$dir/calls.log"
if [ -f "$dir/cross-the-cap" ]; then
  # One long line whose password starts just before the 65536th byte of standard error.
  { head -c 65520 /dev/zero | tr '\0' x; printf ' https://u:hunter2@host.example/x.git was refused\n'; } >&2
  exit 1
fi
if [ -f "$dir/flood" ]; then
  # Far more standard error than is ever read, ending with the start of an address.
  { head -c 900000 /dev/zero | tr '\0' y; printf ' https://u:hunt'; } >&2
  exit 1
fi
case "$1" in
  send) echo '{"id":"msg_new"}' ;;
  *) echo '{}' ;;
esac
"#;

struct Fake {
    dir: TempDir,
}

impl Fake {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, SCRIPT).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn set(&self, flag: &str) {
        std::fs::write(self.dir.path().join(flag), "x").unwrap();
    }

    fn cli(&self) -> NikaCli {
        NikaCli::new(self.dir.path().join("crew"), None, None, Duration::from_secs(30))
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        raw.split('\x1e')
            .filter(|record| !record.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                args
            })
            .collect()
    }
}

fn send(text: &str) -> Vec<Arg> {
    vec![Arg::literal("send"), Arg::exact("c1"), Arg::words(&clean(text))]
}

#[test]
fn a_failed_programs_long_line_with_a_password_across_the_cap_leaves_no_piece_of_it() {
    let fake = Fake::new();
    fake.set("cross-the-cap");
    let fault = fake.cli().run(&send("hi"), None).unwrap_err();
    assert!(fault.message.starts_with("nika send exited with code 1: xxxx"), "{}", &fault.message[..60.min(fault.message.len())]);
    assert!(!fault.message.contains("hunte"), "no piece of the password is left where the old cut fell");
    assert!(fault.message.chars().count() < 66_000, "still bounded: {} characters", fault.message.chars().count());
    // The link remembers the same failure, cleaned the same way.
    let link = NikaLink::new(NikaConfig::new(fake.dir.path().join("crew"), "#runs").without_upload()).unwrap();
    link.say(&clean("anything"));
    link.flush();
    assert!(!link.last_error().unwrap_or_default().contains("hunte"));
}

#[test]
fn more_standard_error_than_is_read_is_cut_without_blocking_and_without_the_start_of_an_address() {
    let fake = Fake::new();
    fake.set("flood");
    let started = std::time::Instant::now();
    let fault = fake.cli().run(&send("hi"), None).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(20), "reading must not stall on a full pipe: {:?}", started.elapsed());
    assert!(!fault.message.contains("hunt") && !fault.message.contains("https://u:"), "the unfinished end is not shown");
    assert!(fault.message.chars().count() < 70_000, "{}", fault.message.chars().count());
}

#[test]
fn only_words_are_cleaned_and_an_exact_value_reaches_nika_as_it_is() {
    let fake = Fake::new();
    let cli = fake.cli();
    // A branch that looks like an address with a password is exact: it is not text and not altered.
    let args = vec![
        Arg::literal("run"),
        Arg::literal("place"),
        Arg::exact("run_1"),
        Arg::literal("--target"),
        Arg::exact("feature/https://u:p@h"),
        Arg::literal("--note"),
        Arg::words(&clean("see https://u:hunter2@h/x")),
    ];
    cli.run(&args, None).unwrap();
    let call = &fake.calls()[0];
    assert_eq!(call[4], "feature/https://u:p@h", "{call:?}");
    assert_eq!(call[6], "see https://u:[redacted]@h/x", "{call:?}");
}

#[test]
fn a_question_is_made_of_cleaned_words_whoever_asks() {
    let ask = HumanAsk {
        ask_id: "a1".into(),
        title: "deploy https://u:hunter2@h/x?".into(),
        detail: "token=1 at https://h/y?token=abcd".into(),
        options: vec!["go, https://u:hunter2@h/x".into(), "stop".into()],
    };
    let question = question_for(&ask, None, None);
    let args = question_args(&question);
    let all: Vec<&str> = args.iter().map(Arg::as_str).collect();
    assert!(!all.iter().any(|a| a.contains("hunter2") || a.contains("abcd")), "{all:?}");
    assert!(args[1].is_words(), "the title is words");
    assert_eq!(all[1], "deploy https://u:[redacted]@h/x?");
}
