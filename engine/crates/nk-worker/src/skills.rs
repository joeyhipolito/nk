//! Making exactly the skills a phase names usable by a Claude worker.
//!
//! The worker starts with `--setting-sources project`, so the person's own skills in
//! `~/.claude/skills` are not loaded. For each name a phase asks for we look in
//! `<workdir>/.claude/skills/<name>` and then in each of the person's skills folders, in
//! the order they were given, and link the first one found into a generated folder
//! `<temp>/nk-skills-…/.claude/skills/<name>`. The folder is handed to Claude with
//! `--add-dir`, which loads skills from an added folder's `.claude/skills` under their plain
//! names, and the `Skill` tool is added to the tool list. Nothing is written in the
//! workspace, so a commit cannot pick anything up, and the folder is removed when the
//! attempt ends: link by link, never by following a link.

use nk_core::{Fault, Outcome};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The generated folder for one attempt. Dropping it removes the folder.
#[derive(Debug)]
pub(crate) struct SkillFolder {
    root: PathBuf,
    links: Vec<PathBuf>,
}

impl SkillFolder {
    /// The folder to pass to `--add-dir`.
    pub(crate) fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for SkillFolder {
    /// Removes each link (not what it points at), then the three empty folders. Anything
    /// unexpected is left in place rather than deleted.
    fn drop(&mut self) {
        for link in &self.links {
            let _ = fs::remove_file(link);
        }
        let _ = fs::remove_dir(self.root.join(".claude").join("skills"));
        let _ = fs::remove_dir(self.root.join(".claude"));
        let _ = fs::remove_dir(&self.root);
    }
}

/// What was made for a request, and what could not be found.
#[derive(Debug)]
pub(crate) struct Prepared {
    /// `None` when none of the named skills could be found (or none were named).
    pub(crate) folder: Option<SkillFolder>,
    /// One sentence per skill that could not be used.
    pub(crate) warnings: Vec<String>,
}

/// Looks for each of `names` in `<workdir>/.claude/skills` and then in each of
/// `user_skills`, in order (the first folder that has the skill wins), and links what it
/// finds into a new generated folder. A name that cannot be found, or is not a plain folder
/// name, is a warning, never a failure; the warning for a missing skill lists every folder
/// that was searched. Only a failure to create the folder is a `Fault`.
pub(crate) fn prepare(names: &[String], workdir: &Path, user_skills: &[PathBuf]) -> Outcome<Prepared> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let mut warnings = Vec::new();
    let searched: Vec<PathBuf> = std::iter::once(workdir.join(".claude").join("skills")).chain(user_skills.iter().cloned()).collect();
    for name in names {
        if found.iter().any(|(n, _)| n == name) {
            continue;
        }
        if !plain_name(name) {
            warnings.push(format!("skill \"{name}\" is not a plain skill name, so it was not made available"));
            continue;
        }
        let hit = searched
            .iter()
            .map(|root| root.join(name))
            .find(|dir| dir.join("SKILL.md").is_file())
            .and_then(|dir| fs::canonicalize(dir).ok());
        match hit {
            Some(dir) => found.push((name.clone(), dir)),
            None => {
                let places: Vec<String> = searched.iter().map(|p| p.display().to_string()).collect();
                warnings.push(format!(
                    "skill \"{name}\" was not found in {}, so it was not made available",
                    places.join(", ")
                ));
            }
        }
    }
    if found.is_empty() {
        return Ok(Prepared { folder: None, warnings });
    }

    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("nk-skills-{}-{stamp}-{unique}", std::process::id()));
    let skills = root.join(".claude").join("skills");
    // `create_dir` (not `create_dir_all`) for the root, so an existing folder is an error.
    fs::create_dir(&root).map_err(|e| Fault::io(format!("cannot create skill folder {}: {e}", root.display())))?;
    let mut folder = SkillFolder { root, links: Vec::new() };
    fs::create_dir_all(&skills).map_err(|e| Fault::io(format!("cannot create skill folder {}: {e}", skills.display())))?;
    for (name, target) in found {
        let link = skills.join(&name);
        std::os::unix::fs::symlink(&target, &link)
            .map_err(|e| Fault::io(format!("cannot link skill \"{name}\" from {}: {e}", target.display())))?;
        folder.links.push(link);
    }
    Ok(Prepared { folder: Some(folder), warnings })
}

/// A skill name must be one plain folder name: no separators, no `.`/`..`, not hidden.
fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(root: &Path, name: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        fs::write(dir.join("SKILL.md"), "---\nname: x\ndescription: y\n---\nbody").unwrap_or_else(|e| panic!("{e}"));
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn one(dir: &Path) -> Vec<PathBuf> {
        vec![dir.to_path_buf()]
    }

    #[test]
    fn skills_are_found_in_the_workspace_first_then_the_persons_folder() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        skill(&work.path().join(".claude").join("skills"), "local");
        skill(&work.path().join(".claude").join("skills"), "both");
        skill(home.path(), "both");
        skill(home.path(), "personal");
        let prepared = prepare(&names(&["local", "both", "personal"]), work.path(), &one(home.path())).unwrap_or_else(|e| panic!("{e}"));
        assert!(prepared.warnings.is_empty(), "{:?}", prepared.warnings);
        let folder = prepared.folder.unwrap_or_else(|| panic!("no folder"));
        let skills = folder.path().join(".claude").join("skills");
        for name in ["local", "both", "personal"] {
            assert!(skills.join(name).join("SKILL.md").is_file(), "{name} is not reachable");
        }
        // "both" is the workspace's copy.
        let target = fs::read_link(skills.join("both")).unwrap_or_default();
        assert!(target.starts_with(fs::canonicalize(work.path()).unwrap_or_default()), "{target:?}");
        // Nothing was written in the workspace except what was already there.
        let leftovers = fs::read_dir(work.path()).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leftovers, 1, "only the .claude folder the test made");
        assert!(!folder.path().starts_with(work.path()));
    }

    #[test]
    fn a_skill_in_the_second_folder_is_found_and_the_first_folder_wins_when_both_have_it() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let first = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let second = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        skill(first.path(), "shared");
        skill(second.path(), "shared");
        skill(second.path(), "golang-testing");
        let dirs = vec![first.path().to_path_buf(), second.path().to_path_buf()];
        let prepared = prepare(&names(&["shared", "golang-testing"]), work.path(), &dirs).unwrap_or_else(|e| panic!("{e}"));
        assert!(prepared.warnings.is_empty(), "{:?}", prepared.warnings);
        let folder = prepared.folder.unwrap_or_else(|| panic!("no folder"));
        let skills = folder.path().join(".claude").join("skills");
        let shared = fs::read_link(skills.join("shared")).unwrap_or_default();
        assert!(shared.starts_with(fs::canonicalize(first.path()).unwrap_or_default()), "the first folder wins: {shared:?}");
        let only_second = fs::read_link(skills.join("golang-testing")).unwrap_or_default();
        assert!(only_second.starts_with(fs::canonicalize(second.path()).unwrap_or_default()), "{only_second:?}");
    }

    #[test]
    fn a_folder_that_does_not_exist_in_the_list_is_simply_skipped() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let real = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        skill(real.path(), "kb");
        let dirs = vec![PathBuf::from("/nonexistent/skills"), real.path().to_path_buf()];
        let prepared = prepare(&names(&["kb"]), work.path(), &dirs).unwrap_or_else(|e| panic!("{e}"));
        assert!(prepared.warnings.is_empty(), "{:?}", prepared.warnings);
        assert!(prepared.folder.is_some());
    }

    #[test]
    fn a_missing_skill_is_a_warning_naming_every_folder_searched_and_the_others_still_work() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let other = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        skill(home.path(), "real");
        let dirs = vec![home.path().to_path_buf(), other.path().to_path_buf()];
        let prepared = prepare(&names(&["ghost", "real"]), work.path(), &dirs).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(prepared.warnings.len(), 1);
        let warning = &prepared.warnings[0];
        assert!(warning.contains("ghost"), "{warning}");
        for searched in [work.path().join(".claude").join("skills"), home.path().to_path_buf(), other.path().to_path_buf()] {
            assert!(warning.contains(&searched.display().to_string()), "{warning} should name {searched:?}");
        }
        assert!(prepared.folder.is_some());
    }

    #[test]
    fn no_skills_found_means_no_folder() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let none = prepare(&[], work.path(), &[]).unwrap_or_else(|e| panic!("{e}"));
        assert!(none.folder.is_none() && none.warnings.is_empty());
        let ghosts = prepare(&names(&["ghost"]), work.path(), &[]).unwrap_or_else(|e| panic!("{e}"));
        assert!(ghosts.folder.is_none());
        assert_eq!(ghosts.warnings.len(), 1);
    }

    #[test]
    fn names_that_could_climb_out_of_the_folder_are_refused() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        skill(home.path(), "ok");
        let bad = names(&["../ok", "a/b", ".hidden", "", ".."]);
        let prepared = prepare(&bad, work.path(), &one(home.path())).unwrap_or_else(|e| panic!("{e}"));
        assert!(prepared.folder.is_none());
        assert_eq!(prepared.warnings.len(), 5);
    }

    #[test]
    fn dropping_the_folder_removes_it_but_never_what_the_links_point_at() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        skill(home.path(), "keep");
        let prepared = prepare(&names(&["keep", "keep"]), work.path(), &one(home.path())).unwrap_or_else(|e| panic!("{e}"));
        let folder = prepared.folder.unwrap_or_else(|| panic!("no folder"));
        let root = folder.path().to_path_buf();
        assert!(root.is_dir());
        drop(folder);
        assert!(!root.exists(), "the generated folder is still there");
        assert!(home.path().join("keep").join("SKILL.md").is_file(), "the person's skill was touched");
    }
}
