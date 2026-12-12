//! Round 2 of `nk-stop`, item 8: `nk doctor` asks the Nanika the loop would use. With `--config` the
//! "stop from Nanika" row is asked with the serve settings' own `nika` program, server and token, as
//! `nk serve check` does; without it, the row says it was asked with the person's own Nanika settings.

use crate::doctor::{DoctorArgs, Row, Status, gather};
use crate::places::Places;
use crate::sandbox::SandboxFlags;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// A fake `nika`: it writes the server and token it was given to `seen` in its own folder, and its
/// `run control` either prints `{}` (it knows the command) or ends as a server does that is older.
fn nika(dir: &Path, name: &str, knows: bool) -> PathBuf {
    let body = if knows {
        "echo '{}'"
    } else {
        "echo 'crew: this server does not know \"run control\": it is older than this nika, so it cannot do that yet' >&2; exit 4"
    };
    let script = format!("#!/bin/sh\necho \"$CREW_SERVER|$CREW_TOKEN\" >> \"$(dirname \"$0\")/{name}.seen\"\n{body}\n");
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn places(dir: &Path, nika_bin: PathBuf) -> Places {
    Places {
        runs_dir: dir.join("runs"),
        worktrees_dir: dir.join("worktrees"),
        personas_dir: dir.join("personas"),
        skills_dirs: vec![],
        prices_file: None,
        claude_bin: dir.join("no-claude"),
        codex_bin: dir.join("no-codex"),
        nika_bin,
        git_bin: dir.join("no-git"),
        gh_bin: dir.join("no-gh"),
    }
}

fn the_stop_row(rows: &[Row]) -> Row {
    rows.iter().find(|row| row.name == "stop from Nanika").cloned().unwrap_or_else(|| panic!("no stop row in {rows:?}"))
}

fn doctor(dir: &Path, places: &Places, config: Option<PathBuf>) -> Vec<Row> {
    let env = |name: &str| match name {
        "HOME" => Some(dir.display().to_string()),
        "PATH" => Some(String::new()),
        _ => None,
    };
    gather(&DoctorArgs { repo: None, json: false, sandbox: SandboxFlags::default(), config, workers: false }, places, &env, dir)
}

#[test]
fn with_config_the_row_is_asked_with_the_serve_settings_own_nika_program_server_and_token_not_the_persons_own() {
    let dir = tempfile::tempdir().unwrap();
    // The person's own `nika` knows `run control`; the one the loop is set up with does not.
    let own = nika(dir.path(), "crew-own", true);
    let loops = nika(dir.path(), "crew-loop", false);
    let settings = dir.path().join("serve.json");
    std::fs::write(
        &settings,
        format!(
            r#"{{"agent": "nk", "crew_program": "{}", "server": "http://loop.crew.test", "token": "tok-loop-secret", "state_file": "{}"}}"#,
            loops.display(),
            dir.path().join("state.json").display()
        ),
    )
    .unwrap();
    let rows = doctor(dir.path(), &places(dir.path(), own), Some(settings));
    let row = the_stop_row(&rows);
    assert_eq!(row.status, Status::Warn, "the loop's Nanika has no run control: {row:?}");
    assert!(row.detail.starts_with("not available (this nika has no \"run control\")"), "{}", row.detail);
    assert!(row.detail.contains("the serve settings' nika program, server and token"), "it says whose Nanika was asked: {}", row.detail);
    let seen = std::fs::read_to_string(dir.path().join("crew-loop.seen")).unwrap_or_default();
    assert!(seen.contains("http://loop.crew.test|tok-loop-secret"), "asked with the settings' server and token: {seen}");
    assert!(!row.detail.contains("tok-loop-secret"), "the token is never shown");
}

#[test]
fn without_config_the_row_says_it_was_asked_with_the_persons_own_nika_settings() {
    let dir = tempfile::tempdir().unwrap();
    let own = nika(dir.path(), "crew-own", true);
    let rows = doctor(dir.path(), &places(dir.path(), own), None);
    let row = the_stop_row(&rows);
    assert_eq!(row.status, Status::Ok, "{row:?}");
    assert!(row.detail.starts_with("asked every 3 s"), "{}", row.detail);
    assert!(row.detail.contains("your own Nanika settings"), "{}", row.detail);
}

#[test]
fn with_config_and_a_settings_nika_that_is_not_there_the_row_says_so_whatever_the_persons_own_nika_does() {
    let dir = tempfile::tempdir().unwrap();
    let own = nika(dir.path(), "crew-own", true);
    let settings = dir.path().join("serve.json");
    std::fs::write(
        &settings,
        format!(r#"{{"agent": "nk", "crew_program": "{}", "state_file": "{}"}}"#, dir.path().join("no-such-crew").display(), dir.path().join("state.json").display()),
    )
    .unwrap();
    let rows = doctor(dir.path(), &places(dir.path(), own), Some(settings));
    let row = the_stop_row(&rows);
    assert_eq!(row.status, Status::Warn, "{row:?}");
    assert!(row.detail.contains("not found"), "{}", row.detail);
}
