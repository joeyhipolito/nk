//! What every fake `nika` of this crate's tests shares.
//!
//! Two `nika` calls can run at once (the loop's thread and a run's), and a test machine that is busy makes
//! that overlap often. Three things of the old fakes went wrong then:
//!
//! - A call was recorded with one `printf` appended to `calls.log`. A long record is not written in one step, so two
//!   records could be mixed, and a reader that read the file as one UTF-8 string got **nothing at all** when a single
//!   byte was not valid.
//! - The counters of question and message numbers (`qn`, `n`: read, add one, write) could give two questions one number.
//! - The deadline of every "wait until the loop reaches this point" was shorter than a loaded machine needs.
//!
//! Now each fake's script goes through [`script`] before it is written: **one file per call** in `calls/` (created under
//! the next free number, which only one caller can win), and each counter is **claimed** the same way. A test reads the
//! calls with [`raw_calls`], which reads each file as it is and loses at most a record that is broken, never the whole
//! log. A deadline is [`LONG`]: it only matters when a test is going to fail, so it costs nothing to make it long.
//!
//! The helpers in the script use only what the shell has built in. A busy machine makes every program a script starts
//! slow, and a call that is slow between the moment it is recorded and the moment its effect is written widens every
//! race a test has with the fake.

use std::path::Path;
use std::time::Duration;

/// How long a test waits for the loop to reach a point before it gives up and fails. It is long on purpose: the wait
/// ends the moment the point is reached, so a long limit costs nothing when the test passes.
pub(crate) const LONG: Duration = Duration::from_secs(120);

/// The functions the cured script defines right after its first line. A number is **claimed** by creating a file of that
/// name with the shell's no-overwrite option (`set -C`), which only one caller can win.
const PRELUDE: &str = r#"
[ "$1" = "--nk-probe" ] && exit 0
# Takes the next number of the counter file named by $1 (the number is left in $n): the number is claimed by creating a file
# of that number, which only one caller can win, so two calls at once never get the same number. The counter file is only a
# hint where to start (a test may set it before the first call; a half-written hint just means a longer look).
nextnum() {
  [ -d "$dir/$1.d" ] || mkdir -p "$dir/$1.d"
  { read -r n < "$dir/$1"; } 2>/dev/null
  case "$n" in ''|*[!0-9]*) n=0 ;; esac
  set -C
  while :; do n=$((n+1)); { : > "$dir/$1.d/$n"; } 2>/dev/null && break; done
  set +C
  echo $n > "$dir/$1"
}
# Records the call ($rec, whole) as a file of its own under the next free number in calls/. The file is created, so a call
# is never written over, and it is written in one `printf`; a reader that sees it before the write is done sees a record
# with no end and leaves it out until it is whole.
record() {
  [ -d "$dir/calls" ] || mkdir -p "$dir/calls"
  { read -r _rh < "$dir/calls.hint"; } 2>/dev/null
  case "$_rh" in ''|*[!0-9]*) _rh=0 ;; esac
  set -C
  while :; do _rh=$((_rh+1)); _rp="000000000$_rh"; _rp="${_rp#${_rp%?????????}}"; { printf '%s' "$rec" > "$dir/calls/$_rp"; } 2>/dev/null && break; done
  set +C
  echo $_rh > "$dir/calls.hint"
}
"#;

/// Waits until the fake at `path`, which has just been written, can be run. A program that was written a moment ago cannot
/// be started while any process still holds it open for writing, and on a busy machine another thread's child can hold
/// the file for a long while between its fork and its exec (the start fails with "text file busy"). The probe runs the
/// script with an argument that makes it leave at once, before it records anything.
pub(crate) fn ready(path: &Path) {
    let started = std::time::Instant::now();
    while started.elapsed() < LONG {
        match std::process::Command::new(path).arg("--nk-probe").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status() {
            Err(error) if error.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            _ => return,
        }
    }
}

/// [`ready`] for a fake that logs every call it gets (the fake `gh`, which writes `gh-calls.txt` next to itself): the probe's
/// own line is taken out of the log again.
pub(crate) fn wait_until_free(path: &Path) {
    ready(path);
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_file(dir.join("gh-calls.txt"));
    }
}

/// A fake `nika` script, cured: its first line is kept, the two functions above come after it, the write of the call is
/// `record`, and each counter is `nextnum`. Panics when the script is not one of the shapes the fakes have (a test helper
/// that quietly did nothing would leave the fault in).
pub(crate) fn script(raw: &str) -> String {
    let first = "dir=\"$(dirname \"$0\")\"\n";
    assert!(raw.contains(first), "the fake nika has no `dir=` line to put the helpers after");
    let mut text = raw.replacen(first, &format!("{first}{PRELUDE}"), 1);
    // The old lock around the write is no longer needed.
    text = text.replace("until mkdir \"$dir/.lock\" 2>/dev/null; do :; done\n", "").replace("rmdir \"$dir/.lock\"\n", "");
    let with_separator = "printf '%s' \"$rec$rs\" >> \"$dir/calls.log\"";
    let plain = "printf '%s' \"$rec\" >> \"$dir/calls.log\"";
    assert!(text.contains(with_separator) || text.contains(plain), "the fake nika does not write its calls the way the helper knows");
    // Every call is recorded at once, before anything else it does: some block or hang (`ask`, a withdraw, a slow `run control`)
    // and a test must see them while they do. A test that reads what a call wrote (a state file) after it saw the call waits for
    // that file, not for a pause (recording at the end of the call was tried, and changed the order other tests depend on).
    let at = "record";
    text = text.replace(with_separator, &format!("rec=\"$rec$rs\"; {at}")).replace(plain, at);
    for counter in ["n", "qn"] {
        text = text.replace(&format!("n=$(cat \"$dir/{counter}\" 2>/dev/null || echo 0); n=$((n+1)); echo $n > \"$dir/{counter}\""), &format!("nextnum {counter}"));
    }
    text
}

/// Everything the fake recorded, as one string of records (each ends with the record separator): the files of `calls/` in
/// the order of their numbers, then whatever a test wrote into `calls.log` itself. A file is read as it is, with a byte
/// that is not valid text turned into a replacement character; a record that does not end with its separator (one that is
/// still being written, or was cut off) is left out. At most a broken record is lost, never the whole log.
pub(crate) fn raw_calls(dir: &Path) -> String {
    let mut names: Vec<std::path::PathBuf> = std::fs::read_dir(dir.join("calls")).map(|entries| entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect()).unwrap_or_default();
    names.sort();
    let mut out = String::new();
    for name in names {
        let Ok(bytes) = std::fs::read(&name) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        if text.ends_with('\x1e') {
            out.push_str(&text);
        }
    }
    if let Ok(bytes) = std::fs::read(dir.join("calls.log")) {
        out.push_str(&String::from_utf8_lossy(&bytes));
    }
    out
}

/// One option of a question as `nika ask --choices` carried it: the words on the button, what it does, and whether it is a risk.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct Said {
    pub label: String,
    #[serde(default)]
    pub does: String,
    #[serde(default)]
    pub risky: bool,
}

/// What a question carried beyond its words: `--choices`, `--summary` and `--about`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Carried {
    pub choices: Option<Vec<Said>>,
    pub summary: Option<String>,
    pub about: Option<String>,
}

/// The three flags of a recorded `ask`, read back from its arguments. This fake `nika` takes them (it records every argument it is given,
/// whole, and a flag it does not know changes nothing), and a test reads what a question carried with this. `choices` is `None` when
/// the flag is not there and also when its JSON cannot be read (a test that sent unreadable JSON fails on the comparison).
pub(crate) fn carried(args: &[String]) -> Carried {
    let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|at| args.get(at + 1)).cloned();
    Carried {
        choices: after("--choices").and_then(|json| serde_json::from_str(&json).ok()),
        summary: after("--summary"),
        about: after("--about"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn what_a_question_carried_is_read_back_from_its_arguments() {
        let args: Vec<String> = ["ask", "t", "--choices", r#"[{"label":"Run it","does":"Starts \"now\".\nOr later.","risky":false},{"label":"Drop it"}]"#, "--summary", "S\n```diff\n+x\n```", "--about", "plan"]
            .iter()
            .map(|a| a.to_string())
            .collect();
        let found = carried(&args);
        assert_eq!(found.about.as_deref(), Some("plan"));
        assert_eq!(found.summary.as_deref(), Some("S\n```diff\n+x\n```"));
        let choices = found.choices.unwrap();
        assert_eq!(choices[0], Said { label: "Run it".into(), does: "Starts \"now\".\nOr later.".into(), risky: false });
        assert_eq!(choices[1], Said { label: "Drop it".into(), does: String::new(), risky: false });
        assert_eq!(carried(&["ask".to_string(), "t".to_string()]), Carried::default());
    }

    /// A fake in the shape the crate's fakes have, whose calls are long and not plain text.
    const SHAPE: &str = "#!/bin/sh\ndir=\"$(dirname \"$0\")\"\nrec=$({ for a in \"$@\"; do printf '%s\\037' \"$a\"; done; printf '\\036'; }); printf '%s' \"$rec\" >> \"$dir/calls.log\"\ncase \"$1\" in\n  ask) n=$(cat \"$dir/qn\" 2>/dev/null || echo 0); n=$((n+1)); echo $n > \"$dir/qn\"; echo \"apr_$n\" ;;\n  *) echo '{}' ;;\nesac\n";

    fn fake() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let nika = dir.path().join("crew");
        std::fs::write(&nika, script(SHAPE)).unwrap();
        std::fs::set_permissions(&nika, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, nika)
    }

    #[test]
    fn calls_made_at_the_same_time_are_all_kept_whole_and_numbered_apart() {
        let (dir, nika) = fake();
        let long = "é".repeat(6_000);
        let seen = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let (nika, long, seen) = (&nika, &long, &seen);
                scope.spawn(move || {
                    for turn in 0..10 {
                        let out = std::process::Command::new(nika).args(["ask", &format!("{writer}-{turn}-{long}")]).output().unwrap();
                        seen.lock().unwrap().push(String::from_utf8_lossy(&out.stdout).trim().to_string());
                    }
                });
            }
        });
        let raw = raw_calls(dir.path());
        let records: Vec<&str> = raw.split('\x1e').filter(|r| !r.is_empty()).collect();
        assert_eq!(records.len(), 80, "every call is kept");
        assert!(records.iter().all(|r| r.contains(&long) && r.starts_with("ask\x1f")), "each record is whole");
        let mut numbers = seen.into_inner().unwrap();
        numbers.sort();
        numbers.dedup();
        assert_eq!(numbers.len(), 80, "no two questions got one number");
    }

    #[test]
    fn a_file_that_is_not_text_loses_only_itself() {
        let (dir, _nika) = fake();
        std::fs::create_dir_all(dir.path().join("calls")).unwrap();
        std::fs::write(dir.path().join("calls/000000001"), b"ask\x1fone\x1f\x1e").unwrap();
        std::fs::write(dir.path().join("calls/000000002"), b"ask\x1ftw\xffo\x1f\x1e").unwrap();
        std::fs::write(dir.path().join("calls/000000003"), b"ask\x1fbroken").unwrap();
        std::fs::write(dir.path().join("calls/000000004"), b"ask\x1ffour\x1f\x1e").unwrap();
        let raw = raw_calls(dir.path());
        let records: Vec<&str> = raw.split('\x1e').filter(|r| !r.is_empty()).collect();
        assert_eq!(records.len(), 3, "the record with no end is left out, the others stay: {records:?}");
        assert!(records[2].contains("four"));
    }

    #[test]
    fn a_counter_a_test_set_is_where_the_numbers_go_on_from() {
        let (dir, nika) = fake();
        std::fs::write(dir.path().join("qn"), "2").unwrap();
        let out = std::process::Command::new(&nika).args(["ask", "x"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "apr_3");
    }
}
