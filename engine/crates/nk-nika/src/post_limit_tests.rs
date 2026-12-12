//! A real Nanika server refuses a message over 20,000 characters. These tests prove an
//! over-long run title is cut before it is posted, so the run's thread root still lands.

use super::*;
use nk_core::MissionSpec;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

/// Records how many bytes the `send` text had, then prints a message id.
const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
if [ "$1" = send ]; then printf '%s' "$3" | wc -c | tr -d ' ' >> "$dir/lengths.log"; echo '{"id":"msg_root"}'; else echo '{}'; fi
"#;

fn started_with_title(title: &str) -> Event {
    let spec = MissionSpec { title: title.into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    Event {
        seq: 1,
        at_ms: 1_000,
        run: RunId::from("run_1"),
        phase: None,
        attempt: None,
        kind: EventKind::RunStarted { title: title.into(), repo: None, phases: vec!["build".into()], spec, effort_recorded: false },
    }
}

/// A link to a fake `nika` that records the length of every text it is asked to send.
fn link_to_recording_fake(dir: &TempDir) -> NikaLink {
    let script = dir.path().join("crew");
    std::fs::write(&script, SCRIPT).unwrap_or_else(|e| panic!("{e}"));
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
    NikaLink::new(NikaConfig::new(&script, "#runs")).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn an_overlong_title_is_cut_to_what_nika_accepts() {
    let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
    let link = link_to_recording_fake(&dir);
    link.on_event(&started_with_title(&"x".repeat(30_000)));
    link.flush();

    // POST_MAX characters in all: POST_MAX - 1 ASCII letters and the one-character `…`,
    // which is three bytes. The fake counts bytes.
    let lengths = std::fs::read_to_string(dir.path().join("lengths.log")).unwrap_or_default();
    let sent: usize = lengths.trim().parse().unwrap_or(usize::MAX);
    assert_eq!(sent, POST_MAX - 1 + "…".len(), "the root post must be cut to {POST_MAX} characters, sent {lengths:?} bytes");
    assert_eq!(link.last_error(), None);
}

#[test]
fn a_short_title_is_posted_whole() {
    let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
    let link = link_to_recording_fake(&dir);
    link.on_event(&started_with_title("Add parser"));
    link.flush();

    let lengths = std::fs::read_to_string(dir.path().join("lengths.log")).unwrap_or_default();
    let expected = message::run_started_text(&RunId::from("run_1"), "Add parser", &["build".into()]).len();
    assert_eq!(lengths.trim(), expected.to_string());
}
