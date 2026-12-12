//! A hidden path is made whole before anything else: a path with `..` (or `.`) in it is put right
//! by its own words, so the wall is built from the file the path really names.
//!
//! `/project/not-yet/../token` is `/project/token`, whether or not `not-yet` exists: a folder that is
//! not there cannot lead anywhere else. Where the folders do exist, the path is resolved through
//! links as the system would resolve it (`/project/link/../token` is the parent of what `link`
//! leads to, then `token`), as far as it exists, and what is not there yet is put right by its words.
//! Both readings are kept, the words alone and the resolved one, because a program that is told
//! to hide a path matches on one spelling and the system resolves the other. A path with no dots
//! in it is left exactly as it is; the next steps (`confine::finish`) resolve it through links.

use std::path::{Component, Path, PathBuf};

/// `list` with every whole path that has `..` or `.` in it replaced by the paths it names (by its
/// words, and resolved as far as it exists). Every other path, a path that is not whole included
/// (it is a failure further on), is left as it is. Each path is listed once, in order.
pub(crate) fn made_whole(list: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for path in list {
        let candidates = if path.is_absolute() && has_dots(&path) {
            vec![by_its_words(&path), resolved_as_far_as_it_exists(&path)]
        } else {
            vec![path]
        };
        for candidate in candidates {
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// Whether `path` has a `..` or a `.` part.
fn has_dots(path: &Path) -> bool {
    path.components().any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

/// `path` put right by its words alone, touching no file: `a/../b` is `b`, `a/./b` is `a/b`, and
/// `..` at the root stays at the root.
fn by_its_words(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` resolved through links as far as it exists: each part that is there is followed, and from
/// the first part that is not, the rest is put right by its words (`..` takes a part back off).
fn resolved_as_far_as_it_exists(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    // Set from the first part that is not there: from then on the parts are only words.
    let mut missing = false;
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
                if missing && let Ok(real) = out.canonicalize() {
                    out = real;
                    missing = false;
                }
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                out.push(name);
                if !missing {
                    match out.canonicalize() {
                        Ok(real) => out = real,
                        Err(_) => missing = true,
                    }
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::fs;

    fn home() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    #[test]
    fn a_path_is_put_right_by_its_own_words() {
        assert_eq!(by_its_words(Path::new("/project/not-yet/../token")), PathBuf::from("/project/token"));
        assert_eq!(by_its_words(Path::new("/a/./b/../../c")), PathBuf::from("/c"));
        assert_eq!(by_its_words(Path::new("/../x")), PathBuf::from("/x"), "nothing is above the root");
    }

    #[test]
    fn a_path_with_no_dots_is_left_exactly_as_it_is_and_one_that_is_not_whole_is_left_for_the_failure() {
        let list = vec![PathBuf::from("/a/b"), PathBuf::from("../relative"), PathBuf::from("/a/b")];
        assert_eq!(made_whole(list), [PathBuf::from("/a/b"), PathBuf::from("../relative")]);
    }

    #[test]
    fn a_folder_that_is_not_there_leads_nowhere_so_the_file_is_the_one_beside_it() {
        let (_keep, h) = home();
        fs::create_dir_all(h.join("project")).unwrap();
        let got = made_whole(vec![h.join("project/not-yet/../token")]);
        assert_eq!(got, [h.join("project/token")]);
        // The same when the folder is made afterwards.
        fs::create_dir_all(h.join("project/not-yet")).unwrap();
        assert_eq!(made_whole(vec![h.join("project/not-yet/../token")]), [h.join("project/token")]);
    }

    #[test]
    fn a_path_that_goes_up_from_a_link_is_read_both_ways() {
        let (_keep, h) = home();
        fs::create_dir_all(h.join("elsewhere/data")).unwrap();
        fs::create_dir_all(h.join("project")).unwrap();
        std::os::unix::fs::symlink(h.join("elsewhere/data"), h.join("project/link")).unwrap();
        let got = made_whole(vec![h.join("project/link/../token")]);
        assert_eq!(got, [h.join("project/token"), h.join("elsewhere/token")], "by the words, then as the system resolves it");
    }

    #[test]
    fn the_parts_after_a_missing_one_are_followed_again_once_a_dot_dot_comes_back_to_a_folder_that_is_there() {
        let (_keep, h) = home();
        fs::create_dir_all(h.join("project/data")).unwrap();
        std::os::unix::fs::symlink(h.join("project/data"), h.join("project/link")).unwrap();
        // `gone/..` comes back to `project`, so `link` is followed: the file is in `data`.
        let got = made_whole(vec![h.join("project/gone/../link/token")]);
        assert!(got.contains(&h.join("project/data/token")), "{got:?}");
    }
}
