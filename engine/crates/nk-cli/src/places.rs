//! Where things live: runs, worktrees, personas, skills, the price table and the agent
//! programs. Each place comes from its flag, else its environment variable, else a default.

use crate::args::{Dirs, parse_budget};
use crate::sandbox::normalize;
use nk_core::{Fault, Outcome};
use std::path::{Path, PathBuf};

/// Every folder and program the `nk` commands touch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Places {
    /// The runs folder, always a whole path (a relative one is made whole against the folder
    /// `nk` was started in when it is read).
    pub runs_dir: PathBuf,
    /// The worktrees folder, whole in the same way.
    pub worktrees_dir: PathBuf,
    pub personas_dir: PathBuf,
    /// The folders the person's skills are looked for in, in order; the first folder that
    /// has a skill wins. Folders that do not exist are skipped by the worker.
    pub skills_dirs: Vec<PathBuf>,
    /// The model price file. `None` when none was named and the default file is absent.
    pub prices_file: Option<PathBuf>,
    pub claude_bin: PathBuf,
    pub codex_bin: PathBuf,
    pub nika_bin: PathBuf,
    /// The `git` program (`NK_GIT_BIN`); `nk deliver` and `nk doctor` use it.
    pub git_bin: PathBuf,
    /// The `gh` program (`NK_GH_BIN`); `nk deliver --pr` and `nk doctor` use it.
    pub gh_bin: PathBuf,
}

/// `~` and `~/rest` mean the home folder; anything else is returned as it is. Without a home
/// folder a `~` path is returned unchanged, so the caller's "does it exist" check says so.
pub(crate) fn expand_tilde(text: &str, home: Option<&Path>) -> PathBuf {
    match (text, home) {
        ("~", Some(home)) => home.to_path_buf(),
        (_, Some(home)) if text.starts_with("~/") => home.join(&text[2..]),
        _ => PathBuf::from(text),
    }
}

impl Places {
    /// Settles the places. `env` looks up an environment variable; an empty value counts
    /// as unset. `HOME` is only needed when a default under it is used.
    ///
    /// The runs and worktrees folders are made whole here: a relative one (from a flag or a
    /// variable) is joined to the folder `nk` was started in, and a leading `~/` is the home
    /// folder, so every later reader (the hidden list among them) sees the same whole path.
    ///
    /// The price file is named by `--prices`, else `NK_PRICES`, else
    /// `<HOME>/.alluka/engine/prices.json` **only if that file exists**. A file named
    /// explicitly that does not exist is not hidden here: loading it fails later.
    ///
    /// The skills folders are the `--skills-dir` flags (any number, in the order given),
    /// else `NK_SKILLS_DIRS` (folders separated by `:`, empty parts ignored, a leading `~/`
    /// expanded), else `<HOME>/.claude/skills` then `<HOME>/nanika/.claude/skills`.
    pub(crate) fn resolve(dirs: &Dirs, env: &dyn Fn(&str) -> Option<String>) -> Outcome<Places> {
        let var = |name: &str| env(name).filter(|v| !v.is_empty());
        let home_dir = var("HOME").map(PathBuf::from);
        let cwd = std::env::current_dir().ok();
        let home = || home_dir.clone().ok_or_else(|| Fault::invalid("HOME is not set; give the place with a flag or NK_* variable"));
        let pick = |flag: &Option<PathBuf>, name: &str, default: &dyn Fn() -> Outcome<PathBuf>| -> Outcome<PathBuf> {
            if let Some(path) = flag {
                return Ok(path.clone());
            }
            match var(name) {
                Some(value) => Ok(PathBuf::from(value)),
                None => default(),
            }
        };
        let whole = |path: PathBuf| normalize(&path, home_dir.as_deref(), cwd.as_deref());
        let under_home = |rest: &'static str| move || -> Outcome<PathBuf> { Ok(home()?.join(rest)) };
        let program = |name: &str, default: &str| PathBuf::from(var(name).unwrap_or_else(|| default.to_string()));
        let prices_file = dirs.prices.clone().or_else(|| var("NK_PRICES").map(PathBuf::from)).or_else(|| {
            let default = home().ok()?.join(".alluka/engine/prices.json");
            default.is_file().then_some(default)
        });
        let from_env: Vec<PathBuf> = var("NK_SKILLS_DIRS")
            .map(|list| list.split(':').filter(|part| !part.is_empty()).map(|part| expand_tilde(part, home_dir.as_deref())).collect())
            .unwrap_or_default();
        let skills_dirs = if !dirs.skills.is_empty() {
            dirs.skills.clone()
        } else if !from_env.is_empty() {
            from_env
        } else {
            home_dir.iter().flat_map(|h| [h.join(".claude/skills"), h.join("nanika/.claude/skills")]).collect()
        };
        Ok(Places {
            runs_dir: whole(pick(&dirs.runs, "NK_RUNS_DIR", &under_home(".alluka/engine/runs"))?),
            worktrees_dir: whole(pick(&dirs.worktrees, "NK_WORKTREES_DIR", &under_home(".alluka/engine/worktrees"))?),
            personas_dir: pick(&dirs.personas, "NK_PERSONAS_DIR", &under_home("nanika/personas"))?,
            skills_dirs,
            prices_file,
            claude_bin: program("NK_CLAUDE_BIN", "claude"),
            codex_bin: program("NK_CODEX_BIN", "codex"),
            // `NK_NIKA_BIN` names the program; the old `NK_CREW_BIN` is read when the new one is not set.
            nika_bin: PathBuf::from(var("NK_NIKA_BIN").or_else(|| var("NK_CREW_BIN")).unwrap_or_else(|| "nika".to_string())),
            git_bin: program("NK_GIT_BIN", "git"),
            gh_bin: program("NK_GH_BIN", "gh"),
        })
    }
}

/// The budget for a run, in cents: the `--budget` flag when it was given, else `NK_BUDGET`
/// (an empty value counts as unset), else none. A `NK_BUDGET` that is not a positive amount
/// is a `Fault::invalid` naming the variable, which the commands turn into exit 2. It is read
/// only by the commands that spend money, so a stray value does not break `nk runs`.
pub(crate) fn budget_cents(flag: Option<u64>, env: &dyn Fn(&str) -> Option<String>) -> Outcome<Option<u64>> {
    if flag.is_some() {
        return Ok(flag);
    }
    match env("NK_BUDGET").filter(|v| !v.is_empty()) {
        Some(text) => parse_budget(&text).map(Some).map_err(|why| Fault::invalid(format!("NK_BUDGET: {why}"))),
        None => Ok(None),
    }
}

/// A persona name that is safe to turn into a file name: not empty, not starting with `.`,
/// and made only of letters, digits, `-`, `_` and `.`.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The text of persona `name`, read from `<dir>/<name>.md`. `None` when there is no such
/// file. A name that is not a plain file name (it has a `/`, or starts with `.`) is never
/// looked up, so a mission cannot read files outside the personas folder.
pub(crate) fn read_persona(dir: &Path, name: &str) -> Option<String> {
    if !is_plain_name(name) {
        return None;
    }
    std::fs::read_to_string(dir.join(format!("{name}.md"))).ok()
}

/// The names of the personas in `dir`: each `<name>.md` with a plain name, sorted. A
/// missing folder has none.
pub(crate) fn persona_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|file| file.strip_suffix(".md").map(str::to_string))
        .filter(|name| is_plain_name(name))
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn defaults_live_under_home() {
        let places = Places::resolve(&Dirs::default(), &env_of(&[("HOME", "/home/example")])).unwrap();
        assert_eq!(places.runs_dir, PathBuf::from("/home/example/.alluka/engine/runs"));
        assert_eq!(places.worktrees_dir, PathBuf::from("/home/example/.alluka/engine/worktrees"));
        assert_eq!(places.personas_dir, PathBuf::from("/home/example/nanika/personas"));
        assert_eq!(places.prices_file, None, "no default price file when none exists");
        assert_eq!(places.claude_bin, PathBuf::from("claude"));
        assert_eq!(places.codex_bin, PathBuf::from("codex"));
        assert_eq!(places.nika_bin, PathBuf::from("nika"), "the program nk calls is found as `nika` by default");
    }

    #[test]
    fn the_program_nk_calls_is_named_by_nk_nika_bin_and_the_old_nk_crew_bin_is_read_when_the_new_is_not_set() {
        let nika = Places::resolve(&Dirs::default(), &env_of(&[("HOME", "/h"), ("NK_NIKA_BIN", "/fake/nika")])).unwrap();
        assert_eq!(nika.nika_bin, PathBuf::from("/fake/nika"));
        let old = Places::resolve(&Dirs::default(), &env_of(&[("HOME", "/h"), ("NK_CREW_BIN", "/fake/crew")])).unwrap();
        assert_eq!(old.nika_bin, PathBuf::from("/fake/crew"), "the old name is read when the new one is not set");
        let both = Places::resolve(&Dirs::default(), &env_of(&[("HOME", "/h"), ("NK_CREW_BIN", "/fake/crew"), ("NK_NIKA_BIN", "/fake/nika")])).unwrap();
        assert_eq!(both.nika_bin, PathBuf::from("/fake/nika"), "the new name wins when both are set");
        let empty = Places::resolve(&Dirs::default(), &env_of(&[("HOME", "/h"), ("NK_NIKA_BIN", ""), ("NK_CREW_BIN", "/fake/crew")])).unwrap();
        assert_eq!(empty.nika_bin, PathBuf::from("/fake/crew"), "an empty new name counts as not set");
    }

    #[test]
    fn a_variable_beats_the_default_and_a_flag_beats_the_variable() {
        let env = env_of(&[("HOME", "/h"), ("NK_RUNS_DIR", "/env/runs"), ("NK_WORKTREES_DIR", "/env/wt")]);
        let dirs = Dirs { runs: Some("/flag/runs".into()), ..Dirs::default() };
        let places = Places::resolve(&dirs, &env).unwrap();
        assert_eq!(places.runs_dir, PathBuf::from("/flag/runs"));
        assert_eq!(places.worktrees_dir, PathBuf::from("/env/wt"));
    }

    #[test]
    fn a_relative_runs_or_worktrees_folder_is_made_whole_against_the_folder_nk_was_started_in() {
        let cwd = std::env::current_dir().unwrap();
        let dirs = Dirs { runs: Some("runs-here".into()), worktrees: Some("./.worktrees/".into()), ..Dirs::default() };
        let places = Places::resolve(&dirs, &env_of(&[("HOME", "/h")])).unwrap();
        assert_eq!(places.runs_dir, cwd.join("runs-here"));
        assert_eq!(places.worktrees_dir, cwd.join(".worktrees"), "a leading ./ and a trailing / are tidied away");
        // The same from the variables, and `~/` is the home folder.
        let env = env_of(&[("HOME", "/h"), ("NK_RUNS_DIR", "var-runs"), ("NK_WORKTREES_DIR", "~/wt")]);
        let places = Places::resolve(&Dirs::default(), &env).unwrap();
        assert_eq!(places.runs_dir, cwd.join("var-runs"));
        assert_eq!(places.worktrees_dir, PathBuf::from("/h/wt"));
        assert!(places.runs_dir.is_absolute() && places.worktrees_dir.is_absolute());
    }

    #[test]
    fn the_skills_folders_default_to_the_two_claude_skills_folders_in_order() {
        let places = Places::resolve(&Dirs::default(), &env_of(&[("HOME", "/home/example")])).unwrap();
        assert_eq!(places.skills_dirs, [PathBuf::from("/home/example/.claude/skills"), PathBuf::from("/home/example/nanika/.claude/skills")]);
    }

    #[test]
    fn nk_skills_dirs_is_a_colon_separated_list_and_flags_beat_it() {
        let env = env_of(&[("HOME", "/h"), ("NK_SKILLS_DIRS", "/a/skills::~/b/skills:/c")]);
        let places = Places::resolve(&Dirs::default(), &env).unwrap();
        assert_eq!(places.skills_dirs, [PathBuf::from("/a/skills"), PathBuf::from("/h/b/skills"), PathBuf::from("/c")], "empty parts are ignored, ~ expanded");
        let dirs = Dirs { skills: vec!["/x".into(), "/y".into()], ..Dirs::default() };
        assert_eq!(Places::resolve(&dirs, &env).unwrap().skills_dirs, [PathBuf::from("/x"), PathBuf::from("/y")], "flags keep the order given");
    }

    #[test]
    fn an_empty_or_all_colon_nk_skills_dirs_means_the_default_and_no_home_means_no_default_folders() {
        for value in ["", ":", "::"] {
            let env = env_of(&[("HOME", "/h"), ("NK_SKILLS_DIRS", value)]);
            assert_eq!(Places::resolve(&Dirs::default(), &env).unwrap().skills_dirs.len(), 2, "`{value}`");
        }
        let env = env_of(&[("NK_RUNS_DIR", "/r"), ("NK_WORKTREES_DIR", "/w"), ("NK_PERSONAS_DIR", "/p")]);
        assert!(Places::resolve(&Dirs::default(), &env).unwrap().skills_dirs.is_empty());
    }

    #[test]
    fn tilde_means_the_home_folder_only_at_the_start() {
        let home = Path::new("/home/example");
        assert_eq!(expand_tilde("~", Some(home)), PathBuf::from("/home/example"));
        assert_eq!(expand_tilde("~/code/x", Some(home)), PathBuf::from("/home/example/code/x"));
        assert_eq!(expand_tilde("/abs/~/x", Some(home)), PathBuf::from("/abs/~/x"));
        assert_eq!(expand_tilde("~other/x", Some(home)), PathBuf::from("~other/x"));
        assert_eq!(expand_tilde("~/x", None), PathBuf::from("~/x"));
    }

    #[test]
    fn program_variables_are_read_and_empty_values_are_ignored() {
        let env = env_of(&[("HOME", "/h"), ("NK_CLAUDE_BIN", "/fake/claude"), ("NK_CODEX_BIN", ""), ("NK_CREW_BIN", "/fake/crew"), ("NK_GH_BIN", "/fake/gh")]);
        let places = Places::resolve(&Dirs::default(), &env).unwrap();
        assert_eq!(places.claude_bin, PathBuf::from("/fake/claude"));
        assert_eq!(places.codex_bin, PathBuf::from("codex"));
        assert_eq!(places.nika_bin, PathBuf::from("/fake/crew"));
        assert_eq!(places.gh_bin, PathBuf::from("/fake/gh"));
        assert_eq!(places.git_bin, PathBuf::from("git"));
    }

    #[test]
    fn without_home_a_default_place_is_refused_but_explicit_ones_work() {
        assert!(Places::resolve(&Dirs::default(), &env_of(&[])).is_err());
        let env = env_of(&[("NK_RUNS_DIR", "/r"), ("NK_WORKTREES_DIR", "/w"), ("NK_PERSONAS_DIR", "/p")]);
        let places = Places::resolve(&Dirs::default(), &env).unwrap();
        assert_eq!(places.prices_file, None, "a missing HOME just means no default price file");
    }

    #[test]
    fn the_price_file_comes_from_the_flag_then_the_variable_then_an_existing_default() {
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().to_str().unwrap();
        let default = home.path().join(".alluka/engine/prices.json");
        std::fs::create_dir_all(default.parent().unwrap()).unwrap();
        let env = env_of(&[("HOME", home_str)]);
        assert_eq!(Places::resolve(&Dirs::default(), &env).unwrap().prices_file, None, "the default is used only when the file exists");
        std::fs::write(&default, "{}").unwrap();
        assert_eq!(Places::resolve(&Dirs::default(), &env).unwrap().prices_file, Some(default.clone()));
        let env = env_of(&[("HOME", home_str), ("NK_PRICES", "/env/prices.json")]);
        assert_eq!(Places::resolve(&Dirs::default(), &env).unwrap().prices_file, Some("/env/prices.json".into()));
        let dirs = Dirs { prices: Some("/flag/prices.json".into()), ..Dirs::default() };
        assert_eq!(Places::resolve(&dirs, &env).unwrap().prices_file, Some("/flag/prices.json".into()));
        let empty = env_of(&[("HOME", home_str), ("NK_PRICES", "")]);
        assert_eq!(Places::resolve(&Dirs::default(), &empty).unwrap().prices_file, Some(default), "an empty variable is unset");
    }

    #[test]
    fn the_budget_comes_from_the_flag_then_nk_budget_then_nothing() {
        assert_eq!(budget_cents(None, &env_of(&[])), Ok(None));
        assert_eq!(budget_cents(None, &env_of(&[("NK_BUDGET", "2.5")])), Ok(Some(250)));
        assert_eq!(budget_cents(Some(75), &env_of(&[("NK_BUDGET", "2.5")])), Ok(Some(75)), "the flag wins");
        assert_eq!(budget_cents(None, &env_of(&[("NK_BUDGET", "")])), Ok(None), "an empty variable is unset");
        assert_eq!(budget_cents(Some(75), &env_of(&[("NK_BUDGET", "garbage")])), Ok(Some(75)), "a flag means the variable is not read");
    }

    #[test]
    fn a_bad_nk_budget_is_an_invalid_fault_naming_the_variable() {
        for bad in ["abc", "0", "-5", "nan", "0.001"] {
            let fault = budget_cents(None, &env_of(&[("NK_BUDGET", bad)])).unwrap_err();
            assert_eq!(fault.kind, nk_core::FaultKind::Invalid, "{bad}");
            assert!(fault.message.starts_with("NK_BUDGET: "), "{bad}: {fault}");
        }
    }

    #[test]
    fn personas_are_read_by_plain_name_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("reviewer.md"), "Be strict.").unwrap();
        std::fs::write(dir.path().join(".hidden.md"), "no").unwrap();
        assert_eq!(read_persona(dir.path(), "reviewer").as_deref(), Some("Be strict."));
        assert_eq!(read_persona(dir.path(), "missing"), None);
        assert_eq!(read_persona(dir.path(), "../reviewer"), None);
        assert_eq!(read_persona(dir.path(), ".hidden"), None);
        assert_eq!(read_persona(dir.path(), ""), None);
    }

    #[test]
    fn persona_names_lists_plain_markdown_files_sorted() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["b-writer.md", "a-reviewer.md", ".hidden.md", "notes.txt", "has space.md"] {
            std::fs::write(dir.path().join(file), "x").unwrap();
        }
        assert_eq!(persona_names(dir.path()), ["a-reviewer", "b-writer"]);
        assert!(persona_names(&dir.path().join("missing")).is_empty());
    }
}
