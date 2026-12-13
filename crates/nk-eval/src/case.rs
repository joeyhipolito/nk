//! Eval cases: what is on disk, and how a starting repo is rebuilt for each trial.

use crate::git::{git, git_os};
use nk_core::{CheckSpec, Fault, MissionSpec, Outcome};
use serde::Deserialize;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Where a case's starting repo comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoSource {
    /// A folder of files. Each trial copies it (leaving out any `.git`) and runs `git init`
    /// with the files committed as one base commit on branch `main`.
    Folder(PathBuf),
    /// A git bundle and the commit inside it to start from. Each trial rebuilds a repo
    /// from the bundle with that commit checked out on branch `eval-base`.
    Bundle { path: PathBuf, commit: String },
}

/// What a case expects of the run, which decides how a trial is scored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Expect {
    /// The run ends accepted (today's rule).
    #[default]
    Accepted,
    /// The run ends failed because a review had blockers it could not resolve: the catch of a reviewer is what is scored.
    ReviewBlocked,
}

impl Expect {
    fn parse(text: &str) -> Outcome<Self> {
        match text {
            "accepted" => Ok(Self::Accepted),
            "review_blocked" => Ok(Self::ReviewBlocked),
            other => Err(Fault::invalid(format!("\"expect\" must be \"accepted\" or \"review_blocked\", not {other:?}"))),
        }
    }
}

/// One eval case, ready to run: the mission is already read and paths are absolute
/// (or relative to wherever the caller built them).
#[derive(Clone, Debug, PartialEq)]
pub struct Case {
    /// Short unique name, used in reports.
    pub name: String,
    /// What the case checks, in a sentence.
    pub description: String,
    /// The mission to run. Its own `repo` and `base` are replaced for every trial.
    pub mission: MissionSpec,
    /// The repo the mission starts from.
    pub repo: RepoSource,
    /// The answer key: each is run on a fresh checkout of the run's branch. The mission
    /// never sees these.
    pub graders: Vec<CheckSpec>,
    /// How many times to run the case by default.
    pub trials: u32,
    /// How the run must end for a trial to pass (with every grader passing too).
    pub expect: Expect,
}

impl Case {
    /// Refuses a case that cannot give a meaningful score: no name, no graders (nothing
    /// would check the work) or no trials.
    pub fn validate(&self) -> Outcome<()> {
        if self.name.trim().is_empty() {
            return Err(Fault::invalid("eval case has no name"));
        }
        if self.graders.is_empty() {
            return Err(Fault::invalid(format!("eval case {} has no graders", self.name)));
        }
        if self.trials == 0 {
            return Err(Fault::invalid(format!("eval case {} has zero trials", self.name)));
        }
        Ok(())
    }
}

impl RepoSource {
    /// Builds a fresh git repo at `dest` (which must not exist yet or be empty) from this
    /// source. The repo has no remote.
    pub fn materialize(&self, dest: &Path) -> Outcome<()> {
        match self {
            RepoSource::Folder(src) => {
                if !src.is_dir() {
                    return Err(Fault::invalid(format!("repo folder {} does not exist", src.display())));
                }
                copy_tree(src, dest)?;
                git(dest, &["init", "-q", "-b", "main"])?;
                git(dest, &["add", "-A"])?;
                git(dest, &["commit", "-q", "--allow-empty", "--no-verify", "-m", "eval base"])?;
                Ok(())
            }
            RepoSource::Bundle { path, commit } => {
                if commit.is_empty() || commit.starts_with('-') {
                    return Err(Fault::invalid(format!("bad commit {commit:?} for bundle {}", path.display())));
                }
                if !path.is_file() {
                    return Err(Fault::invalid(format!("bundle {} does not exist", path.display())));
                }
                fs::create_dir_all(dest).map_err(|e| Fault::io(format!("create {}: {e}", dest.display())))?;
                git(dest, &["init", "-q", "-b", "eval-base"])?;
                git_os(
                    Some(dest),
                    &[OsStr::new("fetch"), OsStr::new("-q"), path.as_os_str(), OsStr::new("+refs/*:refs/bundle/*")],
                )?;
                git(dest, &["checkout", "-q", "-B", "eval-base", commit, "--"])?;
                Ok(())
            }
        }
    }
}

/// Copies a folder tree, skipping every `.git` entry so the copy starts with no history.
fn copy_tree(src: &Path, dst: &Path) -> Outcome<()> {
    let io = |what: &str, p: &Path, e: std::io::Error| Fault::io(format!("{what} {}: {e}", p.display()));
    fs::create_dir_all(dst).map_err(|e| io("create", dst, e))?;
    for entry in fs::read_dir(src).map_err(|e| io("read", src, e))? {
        let entry = entry.map_err(|e| io("read", src, e))?;
        if entry.file_name() == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let kind = entry.file_type().map_err(|e| io("inspect", &from, e))?;
        if kind.is_dir() {
            copy_tree(&from, &to)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&from).map_err(|e| io("read link", &from, e))?;
            link(&target, &to).map_err(|e| io("link", &to, e))?;
        } else {
            fs::copy(&from, &to).map_err(|e| io("copy", &from, e))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn link(target: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

#[cfg(not(unix))]
fn link(_target: &Path, _at: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("symbolic links in a case folder are only supported on unix"))
}

// ------------------------------------------------------------------ loading

/// The shape of `case.json`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseFile {
    name: String,
    #[serde(default)]
    description: String,
    /// File name of the mission, inside the case folder.
    mission: String,
    repo: RepoFile,
    graders: Vec<CheckSpec>,
    #[serde(default = "one")]
    trials: u32,
    /// `"accepted"` (the default) or `"review_blocked"`.
    #[serde(default)]
    expect: Option<String>,
}

fn one() -> u32 {
    1
}

/// `{"kind": "folder", "path": "repo"}` or `{"kind": "bundle", "path": "repo.bundle", "commit": "abc123"}`.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RepoFile {
    Folder { path: String },
    Bundle { path: String, commit: String },
}

/// Reads the case in `dir`: `case.json`, the mission file it names and the repo source.
///
/// `read_mission` turns the mission file into a [`MissionSpec`]. It is passed in because
/// this crate depends only on `nk-core`; give it `nk_spec::load_mission`. Every path in
/// `case.json` must stay inside the case folder.
pub fn load_case(dir: &Path, read_mission: &dyn Fn(&Path) -> Outcome<MissionSpec>) -> Outcome<Case> {
    let file = dir.join("case.json");
    let text = fs::read_to_string(&file).map_err(|e| Fault::io(format!("read {}: {e}", file.display())))?;
    let raw: CaseFile =
        serde_json::from_str(&text).map_err(|e| Fault::invalid(format!("{}: {e}", file.display())))?;
    let mission = read_mission(&inside(dir, &raw.mission)?)?;
    let repo = match raw.repo {
        RepoFile::Folder { path } => RepoSource::Folder(inside(dir, &path)?),
        RepoFile::Bundle { path, commit } => RepoSource::Bundle { path: inside(dir, &path)?, commit },
    };
    let expect = match raw.expect.as_deref() {
        Some(text) => Expect::parse(text).map_err(|f| Fault::invalid(format!("{}: {f}", file.display())))?,
        None => Expect::Accepted,
    };
    let case = Case {
        name: raw.name,
        description: raw.description,
        mission,
        repo,
        graders: raw.graders,
        trials: raw.trials,
        expect,
    };
    case.validate()?;
    Ok(case)
}

/// `dir` joined with `relative`, refusing anything that could leave `dir`.
fn inside(dir: &Path, relative: &str) -> Outcome<PathBuf> {
    let rel = Path::new(relative);
    let plain = rel.components().all(|c| matches!(c, Component::Normal(_)));
    if relative.is_empty() || !plain {
        return Err(Fault::invalid(format!("{relative:?} must be a plain path inside the case folder")));
    }
    Ok(dir.join(rel))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;

    fn mission_reader(_: &Path) -> Outcome<MissionSpec> {
        Ok(mission("fix it"))
    }

    fn write_case_json(dir: &Path, body: &str) {
        fs::write(dir.join("case.json"), body).unwrap();
    }

    #[test]
    fn load_case_reads_case_json_and_resolves_paths() {
        let dir = tempfile::tempdir().unwrap();
        write_case_json(
            dir.path(),
            r#"{"name":"parser","description":"adds one","mission":"mission.md",
                "repo":{"kind":"folder","path":"repo"},
                "graders":[{"name":"g","argv":["true"],"timeout_secs":5}],"trials":3}"#,
        );
        let case = load_case(dir.path(), &mission_reader).unwrap();
        assert_eq!(case.name, "parser");
        assert_eq!(case.trials, 3);
        assert_eq!(case.repo, RepoSource::Folder(dir.path().join("repo")));
        assert_eq!(case.graders[0].name, "g");
    }

    #[test]
    fn expect_unknown_value_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_case_json(
            dir.path(),
            r#"{"name":"x","mission":"m.md","repo":{"kind":"folder","path":"r"},"expect":"sometimes",
                "graders":[{"name":"g","argv":["true"],"timeout_secs":5}]}"#,
        );
        let why = load_case(dir.path(), &mission_reader).unwrap_err().to_string();
        assert!(why.contains("accepted") && why.contains("review_blocked"), "{why}");
    }

    #[test]
    fn expect_absent_means_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let body = |expect: &str| {
            format!(
                r#"{{"name":"x","mission":"m.md","repo":{{"kind":"folder","path":"r"}}{expect},
                    "graders":[{{"name":"g","argv":["true"],"timeout_secs":5}}]}}"#
            )
        };
        write_case_json(dir.path(), &body(""));
        assert_eq!(load_case(dir.path(), &mission_reader).unwrap().expect, Expect::Accepted);
        write_case_json(dir.path(), &body(r#","expect":"accepted""#));
        assert_eq!(load_case(dir.path(), &mission_reader).unwrap().expect, Expect::Accepted);
        write_case_json(dir.path(), &body(r#","expect":"review_blocked""#));
        assert_eq!(load_case(dir.path(), &mission_reader).unwrap().expect, Expect::ReviewBlocked);
    }

    #[test]
    fn load_case_defaults_to_one_trial_and_reads_bundles() {
        let dir = tempfile::tempdir().unwrap();
        write_case_json(
            dir.path(),
            r#"{"name":"b","mission":"m.md","repo":{"kind":"bundle","path":"r.bundle","commit":"abc"},
                "graders":[{"name":"g","argv":["true"],"timeout_secs":5}]}"#,
        );
        let case = load_case(dir.path(), &mission_reader).unwrap();
        assert_eq!(case.trials, 1);
        assert_eq!(case.repo, RepoSource::Bundle { path: dir.path().join("r.bundle"), commit: "abc".into() });
    }

    #[test]
    fn load_case_refuses_paths_that_leave_the_case_folder() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../repo", "/etc", "a/../../b"] {
            write_case_json(
                dir.path(),
                &format!(
                    r#"{{"name":"x","mission":"m.md","repo":{{"kind":"folder","path":"{bad}"}},
                        "graders":[{{"name":"g","argv":["true"],"timeout_secs":5}}]}}"#
                ),
            );
            assert!(load_case(dir.path(), &mission_reader).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn load_case_refuses_a_case_with_no_graders_or_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        write_case_json(dir.path(), r#"{"name":"x","mission":"m.md","repo":{"kind":"folder","path":"r"},"graders":[]}"#);
        assert!(load_case(dir.path(), &mission_reader).is_err());
        write_case_json(
            dir.path(),
            r#"{"name":"x","mission":"m.md","repo":{"kind":"folder","path":"r"},"grader":[],"graders":[]}"#,
        );
        assert!(load_case(dir.path(), &mission_reader).is_err());
    }

    #[test]
    fn load_case_passes_the_mission_path_to_the_reader() {
        let dir = tempfile::tempdir().unwrap();
        write_case_json(
            dir.path(),
            r#"{"name":"x","mission":"m.md","repo":{"kind":"folder","path":"r"},
                "graders":[{"name":"g","argv":["true"],"timeout_secs":5}]}"#,
        );
        let seen = std::sync::Mutex::new(PathBuf::new());
        let reader = |p: &Path| {
            *seen.lock().unwrap() = p.to_path_buf();
            Ok(mission("m"))
        };
        load_case(dir.path(), &reader).unwrap();
        assert_eq!(*seen.lock().unwrap(), dir.path().join("m.md"));
    }

    #[test]
    fn folder_source_becomes_a_one_commit_repo_without_the_source_history() {
        let src = tempfile::tempdir().unwrap();
        fs::create_dir_all(src.path().join("sub")).unwrap();
        fs::write(src.path().join("a.txt"), "alpha").unwrap();
        fs::write(src.path().join("sub/b.txt"), "beta").unwrap();
        // A stray history in the source must not come along.
        fs::create_dir_all(src.path().join(".git")).unwrap();
        fs::write(src.path().join(".git/marker"), "x").unwrap();

        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("repo");
        RepoSource::Folder(src.path().to_path_buf()).materialize(&dest).unwrap();

        assert_eq!(fs::read_to_string(dest.join("sub/b.txt")).unwrap(), "beta");
        assert!(!dest.join(".git/marker").exists());
        assert_eq!(git(&dest, &["rev-list", "--count", "HEAD"]).unwrap().trim(), "1");
        assert_eq!(git(&dest, &["branch", "--show-current"]).unwrap().trim(), "main");
        assert_eq!(git(&dest, &["remote"]).unwrap().trim(), "");
        assert_eq!(git(&dest, &["status", "--porcelain"]).unwrap().trim(), "");
    }

    #[test]
    fn bundle_source_checks_out_the_named_commit_not_the_tip() {
        let work = tempfile::tempdir().unwrap();
        let origin = work.path().join("origin");
        fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]).unwrap();
        fs::write(origin.join("f.txt"), "one").unwrap();
        git(&origin, &["add", "-A"]).unwrap();
        git(&origin, &["commit", "-q", "-m", "first"]).unwrap();
        let first = git(&origin, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        fs::write(origin.join("f.txt"), "two").unwrap();
        git(&origin, &["commit", "-q", "-am", "second"]).unwrap();
        let bundle = work.path().join("o.bundle");
        git(&origin, &["bundle", "create", "-q", bundle.to_str().unwrap(), "--all"]).unwrap();

        let dest = work.path().join("copy");
        RepoSource::Bundle { path: bundle.clone(), commit: first.clone() }.materialize(&dest).unwrap();
        assert_eq!(fs::read_to_string(dest.join("f.txt")).unwrap(), "one");
        assert_eq!(git(&dest, &["rev-parse", "HEAD"]).unwrap().trim(), first);
        assert_eq!(git(&dest, &["branch", "--show-current"]).unwrap().trim(), "eval-base");
        assert_eq!(git(&dest, &["remote"]).unwrap().trim(), "");

        let bad = work.path().join("copy2");
        let missing = RepoSource::Bundle { path: bundle, commit: "0".repeat(40) };
        assert!(missing.materialize(&bad).is_err());
    }

    #[test]
    fn bundle_source_refuses_an_option_looking_commit() {
        let dir = tempfile::tempdir().unwrap();
        let source = RepoSource::Bundle { path: dir.path().join("x.bundle"), commit: "--upload-pack=x".into() };
        assert!(source.materialize(&dir.path().join("d")).is_err());
    }
}
