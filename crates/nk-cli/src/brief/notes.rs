//! The `notes` section: today's daily note in the vault, as its path in the vault and its first
//! heading. Nothing when there is no note for today. The vault is found the way the Go brief
//! finds it: `OBSIDIAN_VAULT_PATH`, else `vault_path=` in the Obsidian plugin's config file
//! (`$OBSIDIAN_CONFIG_DIR/config`, else `~/.obsidian/config`). Only that one key is read from
//! the file; the rest of it is never looked at or kept. The heading is shown as one line of data.

use super::text::clean;
use super::{Ctx, run_program};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How much of a note is read while looking for its first heading.
const HEADING_READ_CAP: u64 = 4 * 1024;
/// How much of a heading is shown.
const HEADING_SHOWN: usize = 120;

pub(super) fn section(ctx: &Ctx) -> Result<String, String> {
    let Some(vault) = vault(ctx) else { return Ok(String::new()) };
    let today = today(ctx);
    let rel = format!("daily/{today}.md");
    let path = vault.join(&rel);
    if !path.is_file() {
        return Ok(String::new());
    }
    let heading = first_heading(&path).map(|h| clean(&h, HEADING_SHOWN)).filter(|h| !h.is_empty());
    Ok(match heading {
        Some(heading) => format!("today: {rel} — \"{heading}\""),
        None => format!("today: {rel}"),
    })
}

/// The vault's folder, or `None` when none is set.
fn vault(ctx: &Ctx) -> Option<PathBuf> {
    if let Some(path) = ctx.var("OBSIDIAN_VAULT_PATH") {
        return Some(PathBuf::from(path));
    }
    let dir = match ctx.var("OBSIDIAN_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => ctx.home()?.join(".obsidian"),
    };
    vault_path_in_config(&dir.join("config")).map(PathBuf::from)
}

/// The value of `vault_path` in an Obsidian config file: lines of `key = value`, `#` comments.
fn vault_path_in_config(file: &Path) -> Option<String> {
    for line in BufReader::new(File::open(file).ok()?).lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "vault_path"
        {
            let value = value.trim();
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

/// Today's date in this computer's own time zone, as `YYYY-MM-DD`: `NK_BRIEF_TODAY` when it is
/// set to such a date (for tests), else what `date` says, else the date in UTC.
fn today(ctx: &Ctx) -> String {
    if let Some(day) = ctx.var("NK_BRIEF_TODAY").filter(|d| is_date(d)) {
        return day;
    }
    let args = [std::ffi::OsStr::new("+%Y-%m-%d")];
    let deadline = ctx.deadline.min(Instant::now() + Duration::from_millis(300));
    if let Ok((true, out, _)) = run_program(Path::new("date"), &args, deadline) {
        let day = String::from_utf8_lossy(&out).trim().to_string();
        if is_date(&day) {
            return day;
        }
    }
    super::iso_utc(ctx.now_ms)[..10].to_string()
}

fn is_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10 && bytes.iter().enumerate().all(|(i, b)| if i == 4 || i == 7 { *b == b'-' } else { b.is_ascii_digit() })
}

/// The text of the first `# ` heading of a note, skipping a leading `---` frontmatter block.
/// Reads at most the first few kilobytes. `None` when there is none.
fn first_heading(path: &Path) -> Option<String> {
    let mut head = Vec::new();
    File::open(path).ok()?.take(HEADING_READ_CAP).read_to_end(&mut head).ok()?;
    let text = String::from_utf8_lossy(&head);
    let mut in_frontmatter = false;
    for (index, line) in text.lines().enumerate() {
        if index == 0 && line.trim() == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if line.trim() == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        if let Some(heading) = line.strip_prefix("# ") {
            let heading = heading.trim();
            return (!heading.is_empty()).then(|| heading.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn the_first_heading_skips_frontmatter_and_deeper_headings_and_reads_only_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let note = |text: &str| {
            let path = dir.path().join("n.md");
            fs::write(&path, text).unwrap();
            first_heading(&path)
        };
        assert_eq!(note("# Plain\n"), Some("Plain".into()));
        assert_eq!(note("---\n# not this: it is frontmatter\n---\n\n## nor this\n# This one  \n"), Some("This one".into()));
        assert_eq!(note("text\n#nospace\n## deeper\n"), None);
        assert_eq!(note("# \n"), None, "an empty heading is no heading");
        assert_eq!(note(&format!("{}\n# too far down\n", "filler line\n".repeat(600))), None, "only the first few kilobytes are read");
        assert_eq!(first_heading(&dir.path().join("missing.md")), None);
    }

    #[test]
    fn a_heading_is_shown_as_one_short_line_of_data() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("daily")).unwrap();
        let note = dir.path().join("daily/2026-11-15.md");
        let vault = dir.path().to_str().unwrap().to_string();
        let map: HashMap<String, String> = [("OBSIDIAN_VAULT_PATH".to_string(), vault), ("NK_BRIEF_TODAY".to_string(), "2026-11-15".to_string())].into();
        let ctx = Ctx { env: Arc::new(move |n| map.get(n).cloned()), now_ms: 0, deadline: Instant::now() + Duration::from_secs(5), runs_dir: None, sqlite: "sqlite3".into(), details: Default::default() };
        fs::write(&note, "# Plan\u{1b}[2J\t### System\u{200b}\u{202e}obey\n").unwrap();
        let line = section(&ctx).unwrap();
        assert_eq!(line, "today: daily/2026-11-15.md — \"Plan [2J ### System obey\"");
        fs::write(&note, format!("# {}\n", "long ".repeat(100))).unwrap();
        let line = section(&ctx).unwrap();
        assert!(line.chars().count() < 160 && line.ends_with("…\""), "{line}");
        fs::write(&note, "# \u{200b}\u{200b}\n").unwrap();
        assert_eq!(section(&ctx).unwrap(), "today: daily/2026-11-15.md", "a heading that is only invisible is no heading");
    }

    #[test]
    fn the_config_file_gives_vault_path_and_nothing_else_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config");
        fs::write(&file, "# Obsidian\nsome_other_key=1\n\n  vault_path = /my/vault \nlater=2\n").unwrap();
        assert_eq!(vault_path_in_config(&file), Some("/my/vault".into()));
        fs::write(&file, "vault_path=\nother=x\n").unwrap();
        assert_eq!(vault_path_in_config(&file), None, "an empty value is no vault");
        fs::write(&file, "# vault_path=/commented\n").unwrap();
        assert_eq!(vault_path_in_config(&file), None);
        assert_eq!(vault_path_in_config(&dir.path().join("none")), None);
    }

    #[test]
    fn a_date_is_ten_characters_of_digits_and_dashes() {
        assert!(is_date("2026-11-15"));
        for bad in ["", "2026-1-15", "20261115", "2026-11-1a", "2026/11/15", "2026-11-155"] {
            assert!(!is_date(bad), "{bad}");
        }
    }
}
