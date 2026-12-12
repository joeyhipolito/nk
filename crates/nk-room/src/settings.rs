//! The room's settings: `room.json` in the room's folder.
//!
//! A missing file is the defaults. A file that says something the room does not know, or a
//! number out of range, is refused with the key named, and the defaults are NOT used in its
//! place: a person who wrote a limit meant it, and a silent fallback would run heavy work
//! under a limit they did not choose.

use nk_core::{Fault, Outcome};
use serde::Serialize;
use serde_json::Value;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The name of the settings file inside the room's folder.
pub const FILE: &str = "room.json";

/// The most heavy jobs one Mac may be asked to run at once.
pub const MAX_SLOTS: u64 = 64;
/// The longest a job may wait for room: a week, in seconds.
pub const MAX_WAIT_SECS: u64 = 604_800;
/// The largest disk floor that can mean anything, in GB.
pub const MAX_DISK_GB: u64 = 100_000;
/// The longest a Mac signal may hold a start back: an hour, in seconds.
pub const MAX_SIGNAL_WAIT_SECS: u64 = 3600;

/// What the room is told: how many heavy jobs at once, how long to wait, how much disk to keep free.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Settings {
    /// Heavy jobs that may run at once on this Mac (1 to 64).
    pub heavy_slots: u32,
    /// How long a job waits for room before it is run anyway, in seconds (1 to 604800).
    pub wait_secs: u64,
    /// A waiter does not take a slot while the home volume has less free than this, in GB (0 to
    /// 100000; 0 turns the floor off).
    pub min_free_disk_gb: u64,
    /// How long a waiter that is first in line and finds a free slot waits for the Mac's signals
    /// (memory pressure at warning or worse, free disk under the floor) before it takes the slot and
    /// runs despite them, in seconds (0 to 3600; 0 means a signal never holds a start back). Counted
    /// from the first look at which the slot was free for it. A slot that is really held is waited
    /// for as long as `wait_secs` says.
    pub signal_wait_secs: u64,
    /// The programs that are light: a check whose command starts only these takes no room. `None` is the default list
    /// ([`crate::DEFAULT_LIGHT_PROGRAMS`]); a list given here replaces it, and an empty list means no check is light.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_programs: Option<Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { heavy_slots: 1, wait_secs: 3600, min_free_disk_gb: 40, signal_wait_secs: 120, light_programs: None }
    }
}

impl Settings {
    /// The programs that are light: the list `room.json` gave, else the default one.
    pub fn light(&self) -> Vec<String> {
        self.light_programs.clone().unwrap_or_else(crate::default_light_programs)
    }

    /// Reads `room.json` in `dir`. A missing file gives the defaults; a file that cannot be read
    /// or is wrong is a fault whose message names the file and the key.
    pub fn load(dir: &Path) -> Outcome<Settings> {
        let path = dir.join(FILE);
        let shown = path.display().to_string();
        // Opened so that a link is not followed (`O_NOFOLLOW`) and a pipe cannot block the open (`O_NONBLOCK`): a file
        // that anybody who can write the room's folder replaced by a link or a pipe must not hang or steer every job on
        // this Mac. What is opened must be an ordinary file, and it is refused by name, as a bad key is.
        let mut file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Settings::default()),
            // `O_NOFOLLOW` on a link is ELOOP (or EMLINK on some systems).
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::EMLINK)) => {
                return Err(Fault::invalid(format!("{shown} is a link, not an ordinary file: the room's settings are not read through a link")));
            }
            Err(e) => return Err(Fault::io(format!("cannot read {shown}: {e}"))),
        };
        let kind = file.metadata().map_err(|e| Fault::io(format!("cannot read {shown}: {e}")))?;
        if !kind.is_file() {
            return Err(Fault::invalid(format!("{shown} is not an ordinary file (it is a pipe, a folder or a device): the room's settings are not read from it")));
        }
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(|e| Fault::io(format!("cannot read {shown}: {e}")))?;
        Settings::parse(&text, &shown)
    }

    /// Reads settings from `text`; `shown` names where the text came from, for the messages.
    pub fn parse(text: &str, shown: &str) -> Outcome<Settings> {
        let value: Value = serde_json::from_str(text).map_err(|e| Fault::invalid(format!("{shown} is not valid JSON: {e}")))?;
        let Value::Object(map) = value else {
            return Err(Fault::invalid(format!("{shown} must be a JSON object, like {{\"heavy_slots\": 1}}")));
        };
        let mut settings = Settings::default();
        for (key, value) in &map {
            match key.as_str() {
                "heavy_slots" => settings.heavy_slots = whole(shown, key, value, 1, MAX_SLOTS)? as u32,
                "wait_secs" => settings.wait_secs = whole(shown, key, value, 1, MAX_WAIT_SECS)?,
                "min_free_disk_gb" => settings.min_free_disk_gb = whole(shown, key, value, 0, MAX_DISK_GB)?,
                "signal_wait_secs" => settings.signal_wait_secs = whole(shown, key, value, 0, MAX_SIGNAL_WAIT_SECS)?,
                "light_programs" => settings.light_programs = Some(program_names(shown, key, value)?),
                other => {
                    return Err(Fault::invalid(format!(
                        "{shown}: unknown key `{other}` (the room knows heavy_slots, wait_secs, min_free_disk_gb, signal_wait_secs and light_programs)"
                    )));
                }
            }
        }
        Ok(settings)
    }
}

/// A list of program names (words with no space, `/` or `$` in them), or a fault that names `key`. An empty list is allowed: it means
/// no check is light.
fn program_names(shown: &str, key: &str, value: &Value) -> Outcome<Vec<String>> {
    let bad = || Fault::invalid(format!("{shown}: `{key}` must be a list of program names (words with no space, `/` or `$`), like [\"grep\", \"wc\"], not {value}"));
    let Value::Array(items) = value else { return Err(bad()) };
    items
        .iter()
        .map(|item| match item {
            Value::String(name) if STARTS_OTHERS.contains(&name.as_str()) => Err(Fault::invalid(format!(
                "{shown}: `{key}` may not name `{name}`: it exists to start other programs, so a check that uses it is never light (the programs it names: {})",
                STARTS_OTHERS.join(", ")
            ))),
            Value::String(name) if !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || c == '/' || c == '$') => Ok(name.clone()),
            _ => Err(bad()),
        })
        .collect()
}

/// Programs that exist to start others: `light_programs` refuses them by name.
const STARTS_OTHERS: [&str; 16] = ["find", "xargs", "parallel", "watch", "nice", "env", "sh", "bash", "zsh", "timeout", "time", "nohup", "command", "sudo", "eval", "exec"];

/// A whole number in `low..=high`, or a fault that names `key`.
fn whole(shown: &str, key: &str, value: &Value, low: u64, high: u64) -> Outcome<u64> {
    match value.as_u64() {
        Some(n) if (low..=high).contains(&n) => Ok(n),
        _ => Err(Fault::invalid(format!("{shown}: `{key}` must be a whole number from {low} to {high}, not {value}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_text_means_the_defaults_and_a_partial_file_keeps_the_rest() {
        assert_eq!(Settings::parse("{}", "x").ok(), Some(Settings::default()));
        let two = Settings::parse(r#"{"heavy_slots": 2}"#, "x").ok();
        assert_eq!(two, Some(Settings { heavy_slots: 2, wait_secs: 3600, min_free_disk_gb: 40, signal_wait_secs: 120, light_programs: None }));
    }

    #[test]
    fn an_unknown_key_is_refused_by_name() {
        let message = Settings::parse(r#"{"heavy_slot": 2}"#, "room.json").err().map(|f| f.message).unwrap_or_default();
        assert!(message.contains("`heavy_slot`") && message.contains("unknown key"), "{message}");
    }

    #[test]
    fn a_slot_count_of_zero_and_other_out_of_range_numbers_are_refused_by_name() {
        for (text, key) in [
            (r#"{"heavy_slots": 0}"#, "heavy_slots"),
            (r#"{"heavy_slots": 65}"#, "heavy_slots"),
            (r#"{"heavy_slots": -1}"#, "heavy_slots"),
            (r#"{"heavy_slots": 1.5}"#, "heavy_slots"),
            (r#"{"wait_secs": 0}"#, "wait_secs"),
            (r#"{"wait_secs": "soon"}"#, "wait_secs"),
            (r#"{"min_free_disk_gb": 100001}"#, "min_free_disk_gb"),
            (r#"{"signal_wait_secs": 3601}"#, "signal_wait_secs"),
            (r#"{"signal_wait_secs": -1}"#, "signal_wait_secs"),
            (r#"{"signal_wait_secs": "soon"}"#, "signal_wait_secs"),
            (r#"{"signal_wait_secs": 1.5}"#, "signal_wait_secs"),
        ] {
            let message = Settings::parse(text, "room.json").err().map(|f| f.message).unwrap_or_default();
            assert!(message.contains(&format!("`{key}`")), "{text}: {message}");
        }
        // A signal wait of 0 is allowed: a signal then never holds a start back. The default is 2 minutes.
        assert_eq!(Settings::parse(r#"{"signal_wait_secs": 0}"#, "x").map(|s| s.signal_wait_secs).ok(), Some(0));
        assert_eq!(Settings::parse(r#"{"signal_wait_secs": 3600}"#, "x").map(|s| s.signal_wait_secs).ok(), Some(3600));
        assert_eq!(Settings::default().signal_wait_secs, 120);
        // A floor of 0 is allowed: it turns the floor off.
        assert_eq!(Settings::parse(r#"{"min_free_disk_gb": 0}"#, "x").map(|s| s.min_free_disk_gb).ok(), Some(0));
    }

    /// `light_programs` replaces the default list, an empty list is allowed (no check is light), and anything else is refused by name.
    #[test]
    fn light_programs_replaces_the_default_an_empty_list_is_allowed_and_a_bad_value_is_refused_by_name() {
        let default = Settings::parse("{}", "x").unwrap();
        assert_eq!(default.light_programs, None);
        assert_eq!(default.light(), crate::default_light_programs(), "no key: the default list");
        let two = Settings::parse(r#"{"light_programs": ["grep", "make"]}"#, "x").unwrap();
        assert_eq!(two.light(), ["grep", "make"], "a list replaces the default");
        let empty = Settings::parse(r#"{"light_programs": []}"#, "x").unwrap();
        assert_eq!(empty.light(), Vec::<String>::new(), "an empty list means no check is light");
        for text in [
            r#"{"light_programs": "grep"}"#,
            r#"{"light_programs": [1]}"#,
            r#"{"light_programs": [""]}"#,
            r#"{"light_programs": ["grep wc"]}"#,
            r#"{"light_programs": ["/bin/grep"]}"#,
            r#"{"light_programs": ["$CMD"]}"#,
            r#"{"light_programs": null}"#,
            r#"{"light_programs": {"grep": true}}"#,
        ] {
            let message = Settings::parse(text, "room.json").err().map(|f| f.message).unwrap_or_default();
            assert!(message.contains("`light_programs`") && message.contains("room.json"), "{text}: {message}");
        }
        // W1: a program that exists to start others is refused by name.
        for name in ["find", "xargs", "parallel", "watch", "nice", "env", "sh", "bash", "zsh", "timeout", "time", "nohup", "command", "sudo", "eval", "exec"] {
            let text = format!(r#"{{"light_programs": ["grep", "{name}"]}}"#);
            let message = Settings::parse(&text, "room.json").err().map(|f| f.message).unwrap_or_default();
            assert!(message.contains("`light_programs`") && message.contains(&format!("`{name}`")) && message.contains("start other programs"), "{name}: {message}");
        }
        let unknown = Settings::parse(r#"{"light_program": []}"#, "room.json").err().map(|f| f.message).unwrap_or_default();
        assert!(unknown.contains("`light_program`") && unknown.contains("light_programs"), "the refusal of unknown keys stays and now names the new key: {unknown}");
    }

    #[test]
    fn text_that_is_not_an_object_is_refused() {
        assert!(Settings::parse("[1]", "room.json").is_err());
        assert!(Settings::parse("nope", "room.json").is_err());
    }

    #[test]
    fn a_missing_file_is_the_defaults_and_a_bad_one_is_not() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(Settings::load(dir.path()).ok(), Some(Settings::default()));
        std::fs::write(dir.path().join(FILE), r#"{"wait_secs": 0}"#).unwrap_or_else(|e| panic!("{e}"));
        assert!(Settings::load(dir.path()).is_err(), "no silent fall back to the defaults");
    }

    /// The settings file may be a link or a pipe only if somebody who can write the room's folder made it so. A link is not
    /// followed and a pipe does not block the open: both are refused by name, quickly.
    #[test]
    fn a_link_or_a_pipe_in_place_of_the_settings_file_is_refused_by_name_and_never_blocks() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let target = dir.path().join("elsewhere.json");
        std::fs::write(&target, r#"{"heavy_slots": 64}"#).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&target, dir.path().join(FILE)).unwrap_or_else(|e| panic!("{e}"));
        let message = Settings::load(dir.path()).err().map(|f| f.message).unwrap_or_default();
        assert!(message.contains(FILE) && message.contains("link"), "a link is refused, not followed: {message}");
        std::fs::remove_file(dir.path().join(FILE)).unwrap_or_else(|e| panic!("{e}"));

        let fifo = dir.path().join(FILE);
        let made = std::process::Command::new("mkfifo").arg(&fifo).status().map(|s| s.success()).unwrap_or(false);
        assert!(made, "mkfifo makes the pipe");
        let (sent, got) = std::sync::mpsc::channel();
        let path = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = sent.send(Settings::load(&path));
        });
        let loaded = got.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_else(|_| panic!("opening a pipe must not block"));
        let message = loaded.err().map(|f| f.message).unwrap_or_default();
        assert!(message.contains(FILE) && message.contains("not an ordinary file"), "a pipe is refused by name: {message}");

        // A folder is not an ordinary file either.
        std::fs::remove_file(&fifo).unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir(dir.path().join(FILE)).unwrap_or_else(|e| panic!("{e}"));
        let message = Settings::load(dir.path()).err().map(|f| f.message).unwrap_or_default();
        assert!(message.contains("not an ordinary file"), "{message}");
    }
}
