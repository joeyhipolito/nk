//! More sign-in files on the read wall.
//!
//! The wall is a **denylist**: a path a confined worker cannot read is one that is named on a list. This module adds, to the list
//! `confine::hidden_list` builds, two things the security review found missing:
//!
//! - the sign-in folders and files of tools that are common and were not named: `~/.config/configstore` (firebase-tools and other
//!   npm programs keep refresh tokens there), `~/.terraform.d`, `~/.supabase`, `~/.config/doctl`, `~/.config/hcloud`, `~/.wrangler`,
//!   `~/.config/heroku`, and a few like them ([`SIGN_INS`]);
//! - the `.env` files (`.env`, `.env.local`, `.envrc`, ...) of the person's **other** repositories, found by listing the folders where
//!   code is usually kept ([`CODE_FOLDERS`]) a few levels down. Their own `.env.example`, `.env.sample` and `.env.template` stay
//!   readable. Nothing is opened: only names are listed. The attempt's own workspace is never hidden, and neither is what it holds.
//!
//! What this does not do: a sign-in that is on neither list stays readable. Turning the wall into an allowlist (deny `$HOME`, allow
//! back only the workspace, the toolchains, nk's caches and the program folders) was not done: a worker's tools read from many places
//! a list of that kind would have to know in advance, and one it missed would stop real work. The README says the wall is a denylist.

use std::path::{Path, PathBuf};

/// Sign-in files and folders under the home folder that the first rounds did not name. Each is added only when it exists.
pub(crate) const SIGN_INS: &[&str] = &[
    ".config/configstore",
    ".terraform.d",
    ".supabase",
    ".config/doctl",
    ".config/hcloud",
    ".wrangler",
    ".config/.wrangler",
    ".config/heroku",
    ".local/share/heroku",

    ".heroku",
    ".config/doppler",
    ".doppler",
    ".railway",
    ".config/railway",
    ".pulumi/credentials.json",
    ".config/glab-cli",
    ".config/hub",
    ".cloudflared",
    ".databrickscfg",
    ".oci",
    ".turso",
    ".config/turso",
];

/// Folders under the home folder where a person keeps code. Their repositories' `.env` files are hidden.
pub(crate) const CODE_FOLDERS: [&str; 5] = ["dev", "code", "src", "projects", "work"];

/// How many folder levels are listed, counting the code folder itself as the first: `<code folder>/.env` is found at level 1,
/// `<code folder>/<repo>/.env` at level 2, and the deepest file found is at `<code folder>/a/b/c/d/e/.env` (level 6). It was 3 once:
/// on one Mac 41 of 84 `.env` files were deeper than two folders below the code folder (`apps/web/.env.local` in a monorepo,
/// `<group>/<repo>/sub/.env`). The [`SKIP`] list keeps the walk out of `node_modules` and `target`.
pub(crate) const DEPTH: usize = 6;

/// The most folders listed under ONE code folder, so that a code folder with a huge tree cannot make a start slow, and so that a big
/// `~/dev` cannot use up the budget of `~/work` and the rest (fix round 1: the budget was one for all five). When a code folder runs
/// out, the files in the folders it did not list are not hidden, and the attempt's log says so ([`Extra::notes`]).
pub(crate) const FOLDERS_MAX: usize = 4_000;

/// Folders never walked into: what a build or an install leaves, and git's own.
const SKIP: [&str; 9] = [".git", "node_modules", "target", "vendor", ".venv", "venv", "dist", "Pods", ".cache"];

/// What [`extra_hidden`] found.
#[derive(Debug, Default)]
pub(crate) struct Extra {
    /// The paths to add to the hidden list.
    pub(crate) paths: Vec<PathBuf>,
    /// Plain sentences for the attempt's log (a `Warn` note each): a code folder whose walk stopped at the folder budget, so that
    /// some `.env` files in it are NOT on the wall.
    pub(crate) notes: Vec<String>,
}

/// The paths this wave adds to the hidden list: those of [`SIGN_INS`] that exist under `home`, then the `.env` files found under
/// `home`'s [`CODE_FOLDERS`] outside `workdir`.
pub(crate) fn extra_hidden(home: &Path, workdir: Option<&Path>) -> Extra {
    extra_hidden_within(home, workdir, FOLDERS_MAX)
}

/// [`extra_hidden`] with the folder budget of one code folder given (the tests use a small one).
fn extra_hidden_within(home: &Path, workdir: Option<&Path>, folders_max: usize) -> Extra {
    let mut out = Extra { paths: SIGN_INS.iter().map(|rel| home.join(rel)).filter(|path| std::fs::symlink_metadata(path).is_ok()).collect(), notes: Vec::new() };
    let work_real = workdir.and_then(|w| w.canonicalize().ok());
    for folder in CODE_FOLDERS {
        let mut budget = folders_max;
        let mut spent = false;
        walk(&home.join(folder), 0, &mut budget, &mut spent, &mut |file| {
            let inside = workdir.is_some_and(|w| file.starts_with(w)) || work_real.as_deref().is_some_and(|w| file.canonicalize().is_ok_and(|real| real.starts_with(w)));
            if !inside {
                out.paths.push(file.to_path_buf());
            }
        });
        if spent {
            out.notes.push(format!(
                "the read wall lists the `.env` files under ~/{folder} only in the first {folders_max} folders it walked, and ~/{folder} has more: the `.env` files in the folders not walked are NOT hidden from this worker"
            ));
        }
    }
    out
}

/// Lists `dir` (when it is a real folder, not a link) and calls `found` for each env file in it, then walks into the folders in it
/// until `DEPTH` levels. A folder that cannot be listed is passed over: this is an addition to a wall, and what cannot be listed
/// cannot be read by a worker that runs as the same person either. When the folder budget is used up, `spent` is set and the
/// folders left are not walked.
fn walk(dir: &Path, level: usize, budget: &mut usize, spent: &mut bool, found: &mut dyn FnMut(&Path)) {
    if level >= DEPTH {
        return;
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        _ => return,
    }
    if *budget == 0 {
        *spent = true;
        return;
    }
    *budget -= 1;
    let Ok(listing) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<(PathBuf, bool)> = listing
        .filter_map(Result::ok)
        .map(|entry| {
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            (entry.path(), is_dir)
        })
        .collect();
    names.sort();
    for (path, is_dir) in names {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if is_dir {
            if !SKIP.contains(&name) {
                walk(&path, level + 1, budget, spent, found);
            }
        } else if is_env_file(name) {
            found(&path);
        }
    }
}

/// Whether a file name is one a person keeps secrets in: `.env`, `.envrc` and `.env.<anything>` except the ones that are meant to be
/// shared (`.env.example`, `.env.sample`, `.env.template`, `.env.dist`, `.env.defaults`). Case does not matter (fix round 1: `.ENV` and
/// `.Env.Local` are the same files on this Mac's usual file system, and `nk-remote` already matches names without case).
pub(crate) fn is_env_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        ".env" | ".envrc" => true,
        _ => name.strip_prefix(".env.").is_some_and(|rest| !matches!(rest, "example" | "sample" | "template" | "dist" | "defaults")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confine::{HiddenInputs, hidden_list};

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{e}"));
        }
        std::fs::write(path, "x").unwrap_or_else(|e| panic!("{e}"));
    }

    fn list(home: &Path, workdir: Option<&Path>) -> Vec<PathBuf> {
        hidden_list(Some(home), &HiddenInputs { workdir, ..HiddenInputs::default() }).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn the_sign_in_folders_the_review_named_are_on_the_wall_when_they_exist_and_only_then() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let named = [".config/configstore", ".terraform.d", ".supabase", ".config/doctl", ".config/hcloud", ".wrangler", ".config/heroku"];
        assert!(list(h, None).iter().all(|p| !named.iter().any(|n| p.ends_with(n))), "nothing is listed for what is not there");
        for rel in named {
            touch(&h.join(rel).join("token"));
        }
        let got = list(h, None);
        for rel in named {
            assert!(got.contains(&h.join(rel)), "{rel} is on the wall: {got:#?}");
        }
    }

    #[test]
    fn the_env_files_of_other_repositories_under_the_code_folders_are_hidden_and_the_shared_ones_and_the_workspace_are_not() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        touch(&h.join("dev/other/.env"));
        touch(&h.join("dev/other/.env.local"));
        touch(&h.join("dev/other/.env.example"));
        touch(&h.join("dev/group/deep/.envrc"));
        touch(&h.join("dev/other/node_modules/pkg/.env"));
        touch(&h.join("dev/mine/.env"));
        touch(&h.join("dev/mine/sub/.env.production"));
        touch(&h.join("code/app/.env"));
        let mine = h.join("dev/mine");
        let got = list(h, Some(&mine));
        for hidden in ["dev/other/.env", "dev/other/.env.local", "dev/group/deep/.envrc", "code/app/.env"] {
            assert!(got.contains(&h.join(hidden)), "{hidden} is hidden: {got:#?}");
        }
        for open in ["dev/other/.env.example", "dev/other/node_modules/pkg/.env", "dev/mine/.env", "dev/mine/sub/.env.production"] {
            assert!(!got.contains(&h.join(open)), "{open} stays readable: {got:#?}");
        }
        // With no workspace named, every one is hidden.
        assert!(list(h, None).contains(&h.join("dev/mine/.env")));
    }

    /// Fix round 1, W3: the walk reaches `<code folder>/<repo>/apps/web/.env.local` (a monorepo) and `<group>/<repo>/sub/sub/.env`, which the
    /// old depth of 3 left readable; and names are matched without case.
    #[test]
    fn env_files_deep_in_a_repository_and_in_any_case_are_hidden() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        for deep in ["dev/mono/apps/web/.env.local", "dev/group/repo/sub/pkg/.env", "dev/a/b/c/d/.env.production", "dev/up/UPPER/.ENV", "dev/up/Mixed/.Env.Local"] {
            touch(&h.join(deep));
        }
        touch(&h.join("dev/a/b/c/d/e/f/g/.env.too.deep"));
        let got = list(h, None);
        for hidden in ["dev/mono/apps/web/.env.local", "dev/group/repo/sub/pkg/.env", "dev/a/b/c/d/.env.production", "dev/up/UPPER/.ENV", "dev/up/Mixed/.Env.Local"] {
            assert!(got.contains(&h.join(hidden)), "{hidden} is hidden: {got:#?}");
        }
        // The walk stops at DEPTH levels; what is past it is not listed (and the README says how deep).
        assert!(!got.contains(&h.join("dev/a/b/c/d/e/f/g/.env.too.deep")), "{got:#?}");
        assert_eq!(DEPTH, 6);
    }

    /// Fix round 1, W3: a code folder with more folders than the budget says so, and the budget of one code folder is not the
    /// budget of the next.
    #[test]
    fn a_code_folder_that_runs_out_of_budget_is_said_and_does_not_starve_the_next() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        for n in 0..6 {
            touch(&h.join(format!("dev/repo{n}/.env")));
        }
        touch(&h.join("work/app/.env"));
        let found = extra_hidden_within(h, None, 4);
        assert_eq!(found.notes.len(), 1, "{:?}", found.notes);
        assert!(found.notes[0].contains("~/dev") && found.notes[0].contains("NOT hidden"), "{:?}", found.notes);
        assert!(found.paths.contains(&h.join("work/app/.env")), "work has its own budget: {:?}", found.paths);
        // With room enough, nothing is said.
        assert!(extra_hidden_within(h, None, 100).notes.is_empty());
    }

    #[test]
    fn which_names_are_env_files() {
        for yes in [".env", ".envrc", ".env.local", ".env.production", ".env.development.local", ".ENV", ".Env.Local", ".ENVRC"] {
            assert!(is_env_file(yes), "{yes}");
        }
        for no in [".env.example", ".env.sample", ".env.template", ".env.dist", "env", ".environment", "dotenv.rs", ".envelope", ".ENV.EXAMPLE"] {
            assert!(!is_env_file(no), "{no}");
        }
    }
}
