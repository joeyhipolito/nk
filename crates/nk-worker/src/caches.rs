//! The build tools' caches a confined writer's shell may write to: nk's own, never the person's.
//!
//! A confined worker can write only its workspace, the temp folders and the configured extra
//! folders, so `go test`, `cargo build` and `bun add` fail on their first write to a cache. The
//! answer once was to open the person's own caches (`~/.cargo/registry`, `GOMODCACHE`, the
//! pip and uv caches, ...) to the worker's shell. That lets a worker plant code there (an
//! extracted crate's `build.rs`) that runs later in the person's own builds, outside nk. Now each
//! tool is pointed, by an environment variable the worker's program is started with, at a folder
//! of nk's own under `WorkerConfig::nk_caches_dir` (`~/.alluka/engine/caches/<tool>`), and only
//! those folders are added to the shell's writable list. The person's caches stay readable (the
//! sandbox's reads are open) and are not writable. The first run of each toolchain downloads once.
//!
//! Cargo needs one more thing: its config. `CARGO_HOME` is nk's, so a copy of the person's
//! `config.toml` (or `config`) is put there at the start of the attempt, and nothing else of the
//! person's cargo folder: never `credentials*`.
//!
//! The caches are for the shell only (Claude's `sandbox.filesystem.allowWrite`); the file tools
//! never get them. Codex has one list for everything and gets them as extra `writable_roots`.
//!
//! What stays from the person's side: `WorkerConfig::extra_cache_dirs`, which the person named.
//! Only folders that already exist are taken from them, and never `/`, the home folder or a parent
//! of it: one that wide would undo the confinement. Anything refused for that reason is returned
//! in `Found::skipped` so the caller can say so once. The person's own `CARGO_TARGET_DIR` is NOT
//! one of them: a worker that could write a shared build folder could
//! replace a compiled proc macro there, which the person's next build would load. The variable is
//! taken out of the worker's environment (see `ProcessWorker::run`), so cargo builds in
//! `<workspace>/target`, inside the wall.
//!
//! nk's own folders are made without ever following a link (see [`make_ready`]): a worker may
//! write inside them, so it could put a link where a folder or the cargo config goes.
//!
//! Every function here takes the environment and the home folder as arguments so the tests
//! need not touch the process's own.

use crate::WorkerConfig;
use nk_core::{Fault, Outcome};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, mkdirat, openat, renameat, statat, unlinkat};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

/// The variable each tool reads its cache folder from, and where under nk's caches folder it goes.
/// The folder is made before the attempt starts. Paths with a `/` are folders inside a tool's own
/// folder (Go keeps three apart). `GOPATH` is nk's too, because Go keeps its checksum database in
/// `<gopath>/pkg/sumdb` and writes it.
const TOOLS: [(&str, &str); 18] = [
    ("CARGO_HOME", "cargo"),
    ("GOPATH", "go/path"),
    ("GOMODCACHE", "go/mod"),
    ("GOCACHE", "go/build"),
    ("UV_CACHE_DIR", "uv"),
    ("PIP_CACHE_DIR", "pip"),
    ("npm_config_cache", "npm"),
    ("PLAYWRIGHT_BROWSERS_PATH", "playwright"),
    ("BUN_INSTALL_CACHE_DIR", "bun"),
    ("YARN_CACHE_FOLDER", "yarn"),
    // Yarn 4 keeps its cache under its global folder (`enableGlobalCache`) and ignores `cacheFolder`.
    ("YARN_GLOBAL_FOLDER", "yarn"),
    ("npm_config_store_dir", "pnpm"),
    // pnpm's metadata cache is separate from its store.
    ("npm_config_cache_dir", "pnpm-cache"),
    ("POETRY_CACHE_DIR", "poetry"),
    ("DENO_DIR", "deno"),
    ("npm_config_devdir", "node-gyp"),
    ("GRADLE_USER_HOME", "gradle"),
    // The Maven Wrapper (`mvnw`) keeps the Maven it downloads in `${MAVEN_USER_HOME:-$HOME/.m2}/wrapper/dists`;
    // a worker cannot write the person's `~/.m2`, so the wrapper's first download would fail.
    ("MAVEN_USER_HOME", "maven-home"),
];

/// Maven has no variable for its repository: it takes `-Dmaven.repo.local=...`. `MAVEN_OPTS` carries it for every Maven 3,
/// `MAVEN_ARGS` too for Maven 3.9 and later. Each keeps the person's own words after nk's (minus any `-Dmaven.repo.local=`
/// of theirs, which would win over nk's).
const MAVEN_FOLDER: &str = "maven";

/// The variables whose value is nk's own word first and the person's words after it.
pub(crate) const PERSONS_WORDS: [&str; 2] = ["MAVEN_OPTS", "MAVEN_ARGS"];

/// What of `value` is to be written where a process's arguments can be read by other processes (Codex's `-c` copy of the cache
/// variables, which the dry-run report prints too): for a variable of [`PERSONS_WORDS`] only nk's own word, the first, and not
/// the person's words after it (a proxy password may be among them); any other variable as it is.
pub(crate) fn nk_words_only<'a>(name: &str, value: &'a str) -> &'a str {
    if PERSONS_WORDS.contains(&name) { value.split_whitespace().next().unwrap_or("") } else { value }
}

/// The caches found for one attempt.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Found {
    /// The folders the shell may write, each once: nk's own tool folders, then the person's
    /// `extra_cache_dirs` that exist.
    pub(crate) dirs: Vec<PathBuf>,
    /// One line for each candidate refused as too wide, saying which and why.
    pub(crate) skipped: Vec<String>,
    /// The variables the worker's program is started with, so that each tool uses nk's folder. Set after
    /// the environment the worker inherits, so the person's own value of the same name never wins.
    pub(crate) env: Vec<(String, String)>,
    /// The folders of nk's own that must exist before the attempt starts.
    pub(crate) make: Vec<PathBuf>,
    /// nk's caches folder: every folder of `make` is inside it.
    pub(crate) root: Option<PathBuf>,
    /// The person's cargo config and where its copy goes (`<nk cargo home>/config.toml`), when there is one.
    pub(crate) cargo_config: Option<(PathBuf, PathBuf)>,
    /// The file nk keeps in each tool folder (`<tool>/.nk-keep`): on the shell's `denyWrite` and the file tools'
    /// deny rules, so a worker can never empty, remove or rename the folder. [`make_ready`] makes them.
    pub(crate) keep: Vec<PathBuf>,
}

/// Finds the caches for an attempt, using the real environment.
pub(crate) fn for_attempt(config: &WorkerConfig, _workdir: &Path) -> Found {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let home = env("HOME").map(PathBuf::from);
    find(config, &env, home.as_deref())
}

/// Makes ready what [`find`] named, at the start of a real attempt (the report that only shows what
/// a worker would be given does not call this): nk's own folders are made, each tool folder gets its
/// `.nk-keep` file, and the person's cargo config is copied into nk's cargo home when there is one. A
/// folder that cannot be made fails the attempt, because the worker would be started with a variable
/// that points at nothing it can write.
///
/// Nothing here follows a link: a worker may write inside nk's cache
/// folders, so it can put a link where a folder, or the cargo config, is expected, and this runs in nk's own process, as the
/// person, outside the wall. Each folder is opened one part at a time from `root`, by file descriptor, with `O_NOFOLLOW`
/// and `O_DIRECTORY` at each part, and a part that is a link (or not a folder) is refused. Everything written afterwards is
/// written through the descriptor of the folder that was opened, never through its path again, so a folder swapped for a link
/// after the check changes nothing: the descriptor still leads to the folder that was checked. The cargo config is written to
/// a NEW file (`O_CREAT|O_EXCL|O_NOFOLLOW`) under a name nobody has, and renamed over `config.toml` with `renameat` on that same
/// descriptor: a rename replaces a link, it never writes through one.
pub(crate) fn make_ready(root: Option<&Path>, make: &[PathBuf], cargo_config: Option<&(PathBuf, PathBuf)>) -> Outcome<()> {
    for dir in make {
        make_folder(root, dir)?;
    }
    for file in keep_files(root, make) {
        make_keep_file(root, &file)?;
    }
    if let Some((from, to)) = cargo_config {
        // A copy that cannot be made leaves cargo without the person's settings (a mirror, a proxy), which a build says itself.
        let _ = copy_without_following(root, from, to, &|| {});
    }
    Ok(())
}

/// The file nk keeps in each tool's top folder under `root` (`<root>/<tool>/.nk-keep`), one for each distinct top folder of
/// `make`. It is on the shell's `denyWrite` (and the file tools' deny rules), so a worker can never remove it: a folder that
/// cannot be emptied cannot be removed, and so cannot be swapped for a link. Without a `root` there are none.
pub(crate) fn keep_files(root: Option<&Path>, make: &[PathBuf]) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let Some(root) = root else { return files };
    for dir in make {
        let top = dir.strip_prefix(root).ok().and_then(|rest| rest.components().next()).map(|first| root.join(first).join(KEEP_FILE));
        if let Some(file) = top
            && !files.contains(&file)
        {
            files.push(file);
        }
    }
    files
}

/// The name of the file nk keeps in each tool's folder.
pub(crate) const KEEP_FILE: &str = ".nk-keep";

/// What `.nk-keep` says, for whoever finds it.
const KEEP_TEXT: &str = "nk keeps this file so that this folder is never emptied, removed or swapped by a worker. Do not remove it.\n";

fn read_only_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn folder_mode() -> Mode {
    Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH
}

fn file_mode() -> Mode {
    Mode::RUSR | Mode::WUSR
}

/// Opens `root`, which is the person's own (its parents may be links they chose), making it when it is not there.
fn open_root(root: &Path) -> Outcome<OwnedFd> {
    std::fs::create_dir_all(root).map_err(|e| Fault::io(format!("cannot make the tool cache folder {}: {e}", root.display())))?;
    openat(CWD, root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
        .map_err(|e| Fault::io(format!("cannot open the tool cache folder {}: {e}", root.display())))
}

/// Opens each part of `parts` in turn below `start`, by descriptor, never following a link. With `create` a part that is not there
/// is made. A part that is a link, or is not a folder, is refused with a fault that names `shown` (the folder being made).
fn open_parts(start: OwnedFd, parts: &[&OsStr], create: bool, root: &Path, shown: &Path) -> Outcome<OwnedFd> {
    let mut here = root.to_path_buf();
    let mut current = start;
    for part in parts {
        here.push(part);
        let refuse = |what: &str| {
            Fault::invalid(format!(
                "the tool cache folder {} cannot be used: {} {what}. A worker may have put it there, or you made it a link: remove it and the attempt can start",
                shown.display(),
                here.display()
            ))
        };
        let opened = match openat(&current, *part, read_only_flags(), Mode::empty()) {
            Err(Errno::NOENT) if create => {
                mkdirat(&current, *part, folder_mode()).map_err(|e| Fault::io(format!("cannot make the tool cache folder {}: {e}", here.display())))?;
                openat(&current, *part, read_only_flags(), Mode::empty())
            }
            other => other,
        };
        current = match opened {
            Ok(fd) => fd,
            Err(Errno::LOOP | Errno::NOTDIR) => {
                // Only to find the words: a link, or something else that is not a folder.
                let is_link = statat(&current, *part, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Symlink);
                return Err(refuse(if is_link { "is a link" } else { "is not a folder" }));
            }
            Err(e) => return Err(Fault::io(format!("cannot look at the tool cache folder {}: {e}", here.display()))),
        };
    }
    Ok(current)
}

/// The parts of `inner` (a path under `root`) as names.
fn parts_of<'a>(root: &Path, inner: &'a Path) -> Option<Vec<&'a OsStr>> {
    let rest = inner.strip_prefix(root).ok()?;
    rest.components().map(|c| match c {
        std::path::Component::Normal(name) => Some(name),
        _ => None,
    }).collect()
}

/// Makes `dir`, which is inside `root`, one part at a time by descriptor, refusing a part that is a link or is not a folder.
fn make_folder(root: Option<&Path>, dir: &Path) -> Outcome<()> {
    let Some((root, parts)) = root.and_then(|root| parts_of(root, dir).map(|parts| (root, parts))) else {
        // Not under a root nk knows: made as a whole, as it always was.
        return std::fs::create_dir_all(dir).map_err(|e| Fault::io(format!("cannot make the tool cache folder {}: {e}", dir.display())));
    };
    open_parts(open_root(root)?, &parts, true, root, dir).map(|_| ())
}

/// Makes the `.nk-keep` file `file` (inside a tool's folder under `root`) when it is not there. One that is there is left as it is
/// when it is a plain file; a link or anything else in its place is refused.
fn make_keep_file(root: Option<&Path>, file: &Path) -> Outcome<()> {
    let Some((root, parts)) = root.and_then(|root| parts_of(root, file).map(|parts| (root, parts))) else { return Ok(()) };
    let Some((name, folders)) = parts.split_last() else { return Ok(()) };
    let folder = open_parts(open_root(root)?, folders, true, root, file)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(&folder, *name, flags, file_mode()) {
        Ok(fd) => std::fs::File::from(fd)
            .write_all(KEEP_TEXT.as_bytes())
            .map_err(|e| Fault::io(format!("cannot write {}: {e}", file.display()))),
        Err(Errno::EXIST) => {
            let plain = statat(&folder, *name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::RegularFile);
            if plain {
                Ok(())
            } else {
                Err(Fault::invalid(format!("{} is not a plain file. A worker may have put it there: remove it and the attempt can start", file.display())))
            }
        }
        Err(e) => Err(Fault::io(format!("cannot make {}: {e}", file.display()))),
    }
}

/// Copies the file `from` to `to` (inside `root`) as a new file that is renamed into place: the old `to`, a link or not, is
/// replaced and never written through, and the folder is the one opened and checked, never its path again. `between` is called
/// after the folder was opened and before anything is written (a test swaps the folder there).
fn copy_without_following(root: Option<&Path>, from: &Path, to: &Path, between: &dyn Fn()) -> Outcome<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let bytes = std::fs::read(from).map_err(|e| Fault::io(format!("cannot read {}: {e}", from.display())))?;
    let Some((root, parts)) = root.and_then(|root| parts_of(root, to).map(|parts| (root, parts))) else {
        return Err(Fault::internal(format!("{} is not inside nk's caches folder", to.display())));
    };
    let Some((name, folders)) = parts.split_last() else { return Err(Fault::internal("the cargo config has no name")) };
    let folder = open_parts(open_root(root)?, folders, false, root, to)?;
    between();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp = format!(".config-{}-{nanos}-{}.tmp", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst));
    // `O_EXCL` fails on anything already there, a link included, and `O_NOFOLLOW` never follows one.
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(&folder, tmp.as_str(), flags, file_mode()).map_err(|e| Fault::io(format!("cannot make a copy beside {}: {e}", to.display())))?;
    let mut file = std::fs::File::from(fd);
    let written = file.write_all(&bytes).and_then(|()| file.flush());
    drop(file);
    let moved = written.map_err(|e| Fault::io(format!("cannot write the copy beside {}: {e}", to.display()))).and_then(|()| {
        renameat(&folder, tmp.as_str(), &folder, *name).map_err(|e| Fault::io(format!("cannot put the copy in place at {}: {e}", to.display())))
    });
    if moved.is_err() {
        let _ = unlinkat(&folder, tmp.as_str(), AtFlags::empty());
    }
    moved
}

/// Decides why `path` may not be a cache, or `None` when it may: it must be absolute, and not
/// `/`, the home folder or any folder that contains the home folder (checked as written and
/// with symlinks resolved).
pub(crate) fn too_wide(path: &Path, home: Option<&Path>) -> Option<String> {
    if !path.is_absolute() {
        return Some("not an absolute path".to_string());
    }
    if path.parent().is_none() {
        return Some("the root folder".to_string());
    }
    let home = home?;
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let (real_path, real_home) = (real(path), real(home));
    if path == home || real_path == real_home {
        return Some("the home folder".to_string());
    }
    if home.starts_with(path) || real_home.starts_with(&real_path) {
        return Some("a folder that contains the home folder".to_string());
    }
    None
}

/// `path` without trailing slashes (the root stays `/`).
fn trimmed(path: &Path) -> PathBuf {
    let text = path.display().to_string();
    PathBuf::from(if text.len() > 1 { text.trim_end_matches('/') } else { text.as_str() })
}

/// The pure part: given the environment and the home folder, nk's caches for the attempt and the
/// person's build folders that exist, and the candidates refused.
pub(crate) fn find(config: &WorkerConfig, env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Found {
    let mut found = Found::default();

    // nk's own caches: the same folders for every run, so that each toolchain downloads once.
    if config.discover_tool_caches
        && let Some(root) = config.nk_caches_dir.as_deref().map(trimmed)
    {
        match too_wide(&root, home) {
            Some(why) => found.skipped.push(format!("{} ({why})", root.display())),
            None => nk_caches(&root, env, home, &mut found),
        }
    }

    // What the person named: only if it is there. (Not their `CARGO_TARGET_DIR`: see the module's words.)
    for candidate in &config.extra_cache_dirs {
        let path = trimmed(candidate);
        if let Some(why) = too_wide(&path, home) {
            let line = format!("{} ({why})", path.display());
            if !found.skipped.contains(&line) {
                found.skipped.push(line);
            }
        } else if path.is_dir() && !found.dirs.contains(&path) {
            found.dirs.push(path);
        }
    }
    found
}

/// Fills `found` with the folders, variables and cargo config of nk's caches under `root`.
fn nk_caches(root: &Path, env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>, found: &mut Found) {
    for (variable, folder) in TOOLS {
        found.env.push((variable.to_string(), root.join(folder).display().to_string()));
        found.make.push(root.join(folder));
    }
    found.root = Some(root.to_path_buf());
    let maven = root.join(MAVEN_FOLDER);
    let repo_local = format!("-Dmaven.repo.local={}", maven.display());
    for variable in PERSONS_WORDS {
        // The person's own words come after nk's, without a repository of their own, which would win over nk's.
        let theirs: Vec<String> = env(variable).iter().flat_map(|text| text.split_whitespace().map(str::to_string)).filter(|word| !word.starts_with("-Dmaven.repo.local=")).collect();
        let value = std::iter::once(repo_local.clone()).chain(theirs).collect::<Vec<_>>().join(" ");
        found.env.push((variable.to_string(), value));
    }
    found.make.push(maven);
    found.keep = keep_files(Some(root), &found.make);
    // The folder the shell may write is each tool's own, never `root` itself.
    for folder in found.make.clone() {
        let top = folder.strip_prefix(root).ok().and_then(|rest| rest.components().next()).map(|first| root.join(first));
        if let Some(top) = top
            && !found.dirs.contains(&top)
        {
            found.dirs.push(top);
        }
    }
    // Cargo's settings are the person's to give: a copy of `config.toml` (or the older name `config`), never `credentials*`.
    let cargo_home = env("CARGO_HOME").map(PathBuf::from).or_else(|| home.map(|h| h.join(".cargo")));
    let source = cargo_home.and_then(|dir| ["config.toml", "config"].iter().map(|name| dir.join(name)).find(|file| file.is_file()));
    found.cargo_config = source.map(|from| (from, root.join("cargo").join("config.toml")));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;

    fn dirs(home: &Path, rels: &[&str]) {
        for rel in rels {
            fs::create_dir_all(home.join(rel)).unwrap_or_else(|e| panic!("{e}"));
        }
    }

    fn env_of<'a>(vars: &'a [(&str, String)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        move |name: &str| map.get(name).cloned()
    }

    /// A configuration whose nk caches are under `<home>/.alluka/engine/caches`, as `nk` sets them.
    fn config_for(home: &Path) -> WorkerConfig {
        WorkerConfig { nk_caches_dir: Some(home.join(".alluka/engine/caches")), ..WorkerConfig::default() }
    }

    fn found(home: &Path, vars: &[(&str, String)], config: &WorkerConfig) -> Found {
        find(config, &env_of(vars), Some(home))
    }

    fn names(found: &Found, home: &Path) -> Vec<String> {
        found.dirs.iter().map(|d| d.strip_prefix(home).unwrap_or(d).display().to_string()).collect()
    }

    fn var<'a>(found: &'a Found, name: &str) -> Option<&'a str> {
        found.env.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// With a fake home that has every one of the person's caches, the writable list holds nk's folders and none of the person's.
    #[test]
    fn the_writable_list_holds_the_nk_caches_and_none_of_the_persons() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        dirs(
            h,
            &[
                ".cargo/registry", ".cargo/git", ".npm", ".bun/install/cache", "Library/pnpm/store", ".local/share/pnpm/store",
                "Library/Caches/pnpm", ".cache/pnpm", "Library/Caches/Yarn", ".yarn/berry/cache", "Library/Caches/pip", ".cache/uv",
                "Library/Caches/pypoetry", "Library/Caches/ms-playwright", ".cache/node-gyp", "Library/Caches/deno", ".gradle/caches",
                ".m2/repository", "go/pkg/mod", "go/pkg/sumdb", "Library/Caches/go-build", ".cache/go-build",
            ],
        );
        let f = found(h, &[], &config_for(h));
        let n = names(&f, h);
        let nk = ".alluka/engine/caches";
        for tool in ["cargo", "go", "uv", "pip", "npm", "playwright", "bun", "yarn", "pnpm", "pnpm-cache", "poetry", "deno", "node-gyp", "gradle", "maven", "maven-home"] {
            assert!(n.contains(&format!("{nk}/{tool}")), "{tool} missing from {n:?}");
        }
        for person in [".cargo", ".npm", "go", "Library", ".cache", ".gradle", ".m2", ".bun", ".yarn", ".local"] {
            assert!(!n.iter().any(|d| d == person || d.starts_with(&format!("{person}/"))), "the person's {person} is writable: {n:?}");
        }
        assert!(f.dirs.iter().all(|d| d.starts_with(h.join(nk))), "{n:?}");
        assert!(!f.dirs.contains(&h.join(nk)), "the caches folder itself is not writable, only each tool's own");
    }

    #[test]
    fn each_tool_is_pointed_at_nks_folder_by_its_variable_whatever_the_person_set() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let root = h.join(".alluka/engine/caches");
        let vars = [("CARGO_HOME", h.join("mine/cargo").display().to_string()), ("GOMODCACHE", h.join("mine/gomod").display().to_string())];
        let f = found(h, &vars, &config_for(h));
        let want = |tool: &str| root.join(tool).display().to_string();
        assert_eq!(var(&f, "CARGO_HOME"), Some(want("cargo").as_str()), "the person's CARGO_HOME is replaced");
        assert_eq!(var(&f, "GOMODCACHE"), Some(want("go/mod").as_str()));
        assert_eq!(var(&f, "GOCACHE"), Some(want("go/build").as_str()));
        assert_eq!(var(&f, "GOPATH"), Some(want("go/path").as_str()));
        assert_eq!(var(&f, "UV_CACHE_DIR"), Some(want("uv").as_str()));
        assert_eq!(var(&f, "PIP_CACHE_DIR"), Some(want("pip").as_str()));
        assert_eq!(var(&f, "npm_config_cache"), Some(want("npm").as_str()));
        assert_eq!(var(&f, "PLAYWRIGHT_BROWSERS_PATH"), Some(want("playwright").as_str()));
        assert_eq!(var(&f, "GRADLE_USER_HOME"), Some(want("gradle").as_str()));
        assert_eq!(var(&f, "MAVEN_ARGS"), Some(format!("-Dmaven.repo.local={}", want("maven")).as_str()));
        assert_eq!(var(&f, "MAVEN_OPTS"), Some(format!("-Dmaven.repo.local={}", want("maven")).as_str()));
        // Every folder a variable names is made before the attempt, and is under the writable list.
        for (name, value) in &f.env {
            if name == "MAVEN_ARGS" || name == "MAVEN_OPTS" {
                continue;
            }
            let folder = PathBuf::from(value);
            assert!(f.make.contains(&folder), "{name}: {value} is not made");
            assert!(f.dirs.iter().any(|d| folder.starts_with(d)), "{name}: {value} is not under a writable folder");
        }
    }

    #[test]
    fn a_copy_of_the_persons_cargo_config_is_planned_and_credentials_never_are() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        dirs(h, &[".cargo"]);
        fs::write(h.join(".cargo/credentials.toml"), "token").unwrap_or_else(|e| panic!("{e}"));
        fs::write(h.join(".cargo/credentials"), "token").unwrap_or_else(|e| panic!("{e}"));
        // No config: nothing to copy.
        assert_eq!(found(h, &[], &config_for(h)).cargo_config, None);
        fs::write(h.join(".cargo/config"), "[net]\n").unwrap_or_else(|e| panic!("{e}"));
        let root = h.join(".alluka/engine/caches");
        let f = found(h, &[], &config_for(h));
        assert_eq!(f.cargo_config, Some((h.join(".cargo/config"), root.join("cargo/config.toml"))), "the older name is copied to the one cargo prefers");
        fs::write(h.join(".cargo/config.toml"), "[net]\n").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(found(h, &[], &config_for(h)).cargo_config.map(|(from, _)| from), Some(h.join(".cargo/config.toml")));

        // Made ready: the folders exist, the config is copied, and no credentials file is anywhere in nk's cargo home.
        let ready = found(h, &[], &config_for(h));
        make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(fs::read_to_string(root.join("cargo/config.toml")).unwrap_or_default(), "[net]\n");
        assert!(!root.join("cargo/credentials.toml").exists() && !root.join("cargo/credentials").exists());
        assert!(root.join("go/mod").is_dir() && root.join("uv").is_dir());
        // The person's own cargo folder was only read.
        assert_eq!(fs::read_to_string(h.join(".cargo/credentials.toml")).unwrap_or_default(), "token");
    }

    #[test]
    fn a_cargo_home_the_person_set_is_where_the_config_is_copied_from() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        dirs(h, &["elsewhere", ".cargo"]);
        fs::write(h.join("elsewhere/config.toml"), "x").unwrap_or_else(|e| panic!("{e}"));
        fs::write(h.join(".cargo/config.toml"), "y").unwrap_or_else(|e| panic!("{e}"));
        let vars = [("CARGO_HOME", h.join("elsewhere").display().to_string())];
        let f = found(h, &vars, &config_for(h));
        assert_eq!(f.cargo_config.map(|(from, _)| from), Some(h.join("elsewhere/config.toml")));
    }

    #[test]
    fn the_extra_folders_are_the_persons_to_name_and_only_if_they_exist() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        dirs(h, &["my-cache"]);
        let config = WorkerConfig { extra_cache_dirs: vec![h.join("my-cache"), h.join("not-there")], ..config_for(h) };
        let n = names(&found(h, &[], &config), h);
        assert!(n.contains(&"my-cache".to_string()), "{n:?}");
        assert!(!n.contains(&"not-there".to_string()), "{n:?}");
    }

    /// The person's `CARGO_TARGET_DIR` is not on the shell's writable list (a compiled proc macro
    /// planted in a shared build folder is loaded by the person's next build).
    #[test]
    fn the_persons_cargo_target_dir_is_not_writable_whatever_the_environment_says() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        dirs(h, &["target-shared"]);
        let vars = [("CARGO_TARGET_DIR", h.join("target-shared").display().to_string())];
        let f = found(h, &vars, &config_for(h));
        assert!(!f.dirs.iter().any(|d| d.ends_with("target-shared")), "{:?}", f.dirs);
        assert!(f.skipped.is_empty() && !f.env.iter().any(|(name, _)| name == "CARGO_TARGET_DIR"), "{f:?}");
    }

    /// The cargo config is copied without writing through a link a worker put at `config.toml`.
    #[test]
    fn a_link_where_the_cargo_config_goes_is_replaced_never_written_through() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        dirs(h, &[".cargo"]);
        fs::write(h.join(".cargo/config.toml"), "[net]\noffline = true\n").unwrap_or_else(|e| panic!("{e}"));
        let precious = h.join("precious.txt");
        fs::write(&precious, "keep me\n").unwrap_or_else(|e| panic!("{e}"));
        let root = h.join(".alluka/engine/caches");
        fs::create_dir_all(root.join("cargo")).unwrap_or_else(|e| panic!("{e}"));
        let config = root.join("cargo/config.toml");
        std::os::unix::fs::symlink(&precious, &config).unwrap_or_else(|e| panic!("{e}"));

        let ready = found(h, &[], &config_for(h));
        make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(fs::read_to_string(&precious).unwrap_or_default(), "keep me\n", "the file the link led to was written");
        let meta = fs::symlink_metadata(&config).unwrap_or_else(|e| panic!("{e}"));
        assert!(meta.file_type().is_file(), "config.toml is a plain file now");
        assert_eq!(fs::read_to_string(&config).unwrap_or_default(), "[net]\noffline = true\n");
        // No half-written copy is left beside it.
        let left: Vec<String> = fs::read_dir(root.join("cargo")).unwrap_or_else(|e| panic!("{e}")).filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|name| name != KEEP_FILE).collect();
        assert_eq!(left, ["config.toml"], "{left:?}");

        // A link to a file that does not exist yet is not created through either.
        let missing = h.join("not-yet.txt");
        fs::remove_file(&config).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&missing, &config).unwrap_or_else(|e| panic!("{e}"));
        make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).unwrap_or_else(|e| panic!("{e}"));
        assert!(!missing.exists(), "the copy was written through a dangling link");
        assert!(fs::symlink_metadata(&config).map(|m| m.file_type().is_file()).unwrap_or(false));
    }

    /// A cache folder that is a link (or a folder inside one, or not a folder) is refused.
    #[test]
    fn a_cache_folder_that_is_a_link_is_refused_and_nothing_is_made_through_it() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let root = h.join(".alluka/engine/caches");
        fs::create_dir_all(&root).unwrap_or_else(|e| panic!("{e}"));
        let elsewhere = h.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap_or_else(|e| panic!("{e}"));
        let ready = found(h, &[], &config_for(h));

        // The whole tool folder is a link.
        std::os::unix::fs::symlink(&elsewhere, root.join("cargo")).unwrap_or_else(|e| panic!("{e}"));
        let fault = make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).err().map(|f| f.message).unwrap_or_default();
        assert!(fault.contains("is a link") && fault.contains("cargo"), "{fault}");
        assert_eq!(fs::read_dir(&elsewhere).map(|d| d.count()).unwrap_or(99), 0, "something was made through the link");
        fs::remove_file(root.join("cargo")).unwrap_or_else(|e| panic!("{e}"));

        // A folder INSIDE a tool's folder (Go keeps three apart) is a link.
        fs::create_dir_all(root.join("go")).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&elsewhere, root.join("go/mod")).unwrap_or_else(|e| panic!("{e}"));
        let fault = make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).err().map(|f| f.message).unwrap_or_default();
        assert!(fault.contains("is a link"), "{fault}");
        fs::remove_file(root.join("go/mod")).unwrap_or_else(|e| panic!("{e}"));

        // A plain file where a folder goes.
        fs::write(root.join("uv"), "x").unwrap_or_else(|e| panic!("{e}"));
        let fault = make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).err().map(|f| f.message).unwrap_or_default();
        assert!(fault.contains("is not a folder"), "{fault}");
        fs::remove_file(root.join("uv")).unwrap_or_else(|e| panic!("{e}"));

        // And with nothing in the way every folder is made.
        make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).unwrap_or_else(|e| panic!("{e}"));
        assert!(root.join("go/mod").is_dir() && root.join("cargo").is_dir() && root.join("maven").is_dir());
    }

    /// Yarn 4's global folder, pnpm's metadata cache and Maven's repository are nk's too, and the
    /// person's own Maven words stay after nk's.
    #[test]
    fn yarn_global_pnpm_metadata_and_maven_are_pointed_at_nks_folders() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let root = h.join(".alluka/engine/caches");
        let vars = [
            ("MAVEN_OPTS", "-Xmx2g -Dmaven.repo.local=/mine/repo -Dx=1".to_string()),
            ("MAVEN_ARGS", "--batch-mode".to_string()),
        ];
        let f = found(h, &vars, &config_for(h));
        let want = |tool: &str| root.join(tool).display().to_string();
        assert_eq!(var(&f, "YARN_GLOBAL_FOLDER"), Some(want("yarn").as_str()));
        assert_eq!(var(&f, "npm_config_cache_dir"), Some(want("pnpm-cache").as_str()));
        let repo = format!("-Dmaven.repo.local={}", want("maven"));
        assert_eq!(var(&f, "MAVEN_OPTS"), Some(format!("{repo} -Xmx2g -Dx=1").as_str()), "nk's repository first, the person's words after, theirs for the repository dropped");
        assert_eq!(var(&f, "MAVEN_ARGS"), Some(format!("{repo} --batch-mode").as_str()));
        // With none of the person's own, only nk's words.
        let bare = found(h, &[], &config_for(h));
        assert_eq!(var(&bare, "MAVEN_OPTS"), Some(repo.as_str()));
        // The folders exist before the attempt and are writable.
        assert!(bare.make.contains(&root.join("pnpm-cache")) && bare.dirs.contains(&root.join("pnpm-cache")));
    }

    /// The Maven Wrapper's own Maven folder is nk's, not `~/.m2`.
    #[test]
    fn the_maven_wrappers_user_home_is_nks_folder() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let root = h.join(".alluka/engine/caches");
        // Whatever the person's own says.
        let f = found(h, &[("MAVEN_USER_HOME", h.join(".m2").display().to_string())], &config_for(h));
        assert_eq!(var(&f, "MAVEN_USER_HOME"), Some(root.join("maven-home").display().to_string().as_str()));
        assert!(f.make.contains(&root.join("maven-home")) && f.dirs.contains(&root.join("maven-home")), "{f:?}");
        assert!(!f.dirs.iter().any(|d| d.ends_with(".m2")), "{:?}", f.dirs);
    }

    /// Each tool folder holds a `.nk-keep` file, named in `Found::keep`, made by `make_ready`, kept
    /// when it is there, and refused when something else is.
    #[test]
    fn each_tool_folder_gets_an_nk_keep_file_that_make_ready_makes_and_keeps() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let root = h.join(".alluka/engine/caches");
        let ready = found(h, &[], &config_for(h));
        let tops = ["cargo", "go", "uv", "pip", "npm", "playwright", "bun", "yarn", "pnpm", "pnpm-cache", "poetry", "deno", "node-gyp", "gradle", "maven", "maven-home"];
        assert_eq!(ready.keep.len(), tops.len(), "one for each tool folder, once: {:?}", ready.keep);
        for tool in tops {
            assert!(ready.keep.contains(&root.join(tool).join(KEEP_FILE)), "{tool} missing from {:?}", ready.keep);
        }
        make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).unwrap_or_else(|e| panic!("{e}"));
        for file in &ready.keep {
            assert!(fs::symlink_metadata(file).map(|m| m.file_type().is_file()).unwrap_or(false), "{} was not made", file.display());
        }
        // Run again: the files stay as they are.
        fs::write(root.join("uv").join(KEEP_FILE), "mine\n").unwrap_or_else(|e| panic!("{e}"));
        make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(fs::read_to_string(root.join("uv").join(KEEP_FILE)).unwrap_or_default(), "mine\n");
        // A link in its place is refused, and what it leads to is not written.
        let elsewhere = h.join("elsewhere.txt");
        fs::write(&elsewhere, "keep me\n").unwrap_or_else(|e| panic!("{e}"));
        fs::remove_file(root.join("pip").join(KEEP_FILE)).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&elsewhere, root.join("pip").join(KEEP_FILE)).unwrap_or_else(|e| panic!("{e}"));
        let fault = make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref()).err().map(|f| f.message).unwrap_or_default();
        assert!(fault.contains("is not a plain file"), "{fault}");
        assert_eq!(fs::read_to_string(&elsewhere).unwrap_or_default(), "keep me\n");
        // Without discovery there are none.
        let off = WorkerConfig { discover_tool_caches: false, ..config_for(h) };
        assert!(found(h, &[], &off).keep.is_empty());
    }

    /// A tool folder swapped for a link AFTER it was checked and BEFORE the copy is written leads to no
    /// write outside the root: the copy goes through the descriptor of the folder that was checked.
    #[test]
    fn a_folder_swapped_for_a_link_between_the_check_and_the_write_leads_to_no_write_outside_the_root() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        dirs(h, &[".cargo", "elsewhere"]);
        fs::write(h.join(".cargo/config.toml"), "[net]\noffline = true\n").unwrap_or_else(|e| panic!("{e}"));
        let root = h.join(".alluka/engine/caches");
        let ready = found(h, &[], &config_for(h));
        make_ready(ready.root.as_deref(), &ready.make, None).unwrap_or_else(|e| panic!("{e}"));
        let (from, to) = ready.cargo_config.clone().unwrap_or_else(|| panic!("a config to copy"));
        let swap = || {
            fs::rename(root.join("cargo"), root.join("cargo-moved")).unwrap_or_else(|e| panic!("{e}"));
            std::os::unix::fs::symlink(h.join("elsewhere"), root.join("cargo")).unwrap_or_else(|e| panic!("{e}"));
        };
        copy_without_following(ready.root.as_deref(), &from, &to, &swap).unwrap_or_else(|e| panic!("{e}"));
        let outside: Vec<_> = fs::read_dir(h.join("elsewhere")).unwrap_or_else(|e| panic!("{e}")).filter_map(|e| e.ok()).collect();
        assert!(outside.is_empty(), "something was written through the link: {outside:?}");
        assert_eq!(fs::read_to_string(root.join("cargo-moved/config.toml")).unwrap_or_default(), "[net]\noffline = true\n", "the copy is in the folder that was checked");
        assert!(fs::symlink_metadata(root.join("cargo")).map(|m| m.file_type().is_symlink()).unwrap_or(false), "the swap happened");
    }

    /// The same, with a thread that swaps the folder over and over while `make_ready` runs: whatever it refuses or does, nothing is
    /// written outside the root.
    #[test]
    fn a_folder_swapped_over_and_over_while_make_ready_runs_never_leads_to_a_write_outside_the_root() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path().to_path_buf();
        dirs(&h, &[".cargo", "elsewhere"]);
        fs::write(h.join(".cargo/config.toml"), "[net]\n").unwrap_or_else(|e| panic!("{e}"));
        let root = h.join(".alluka/engine/caches");
        let ready = found(&h, &[], &config_for(&h));
        make_ready(ready.root.as_deref(), &ready.make, None).unwrap_or_else(|e| panic!("{e}"));
        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let (stop, root, elsewhere) = (stop.clone(), root.clone(), h.join("elsewhere"));
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    // The folder goes aside and a link takes its name, then the link goes and the folder comes back.
                    if fs::rename(root.join("cargo"), root.join("cargo-aside")).is_ok() {
                        let _ = std::os::unix::fs::symlink(&elsewhere, root.join("cargo"));
                        let _ = fs::remove_file(root.join("cargo"));
                        let _ = fs::rename(root.join("cargo-aside"), root.join("cargo"));
                    }
                }
            })
        };
        for _ in 0..300 {
            let _ = make_ready(ready.root.as_deref(), &ready.make, ready.cargo_config.as_ref());
        }
        stop.store(true, Ordering::SeqCst);
        let _ = swapper.join();
        let outside: Vec<_> = fs::read_dir(h.join("elsewhere")).unwrap_or_else(|e| panic!("{e}")).filter_map(|e| e.ok()).collect();
        assert!(outside.is_empty(), "something was written outside the root: {outside:?}");
    }

    #[test]
    fn nk_words_only_keeps_the_first_word_of_the_variables_that_carry_the_persons_words_after_nks() {
        assert_eq!(nk_words_only("MAVEN_OPTS", "-Dmaven.repo.local=/n -Xmx2g -Dproxy.password=secret"), "-Dmaven.repo.local=/n");
        assert_eq!(nk_words_only("MAVEN_ARGS", "-Dmaven.repo.local=/n --batch-mode"), "-Dmaven.repo.local=/n");
        assert_eq!(nk_words_only("MAVEN_ARGS", ""), "");
        assert_eq!(nk_words_only("GOMODCACHE", "/n/go/mod x"), "/n/go/mod x");
    }

    #[test]
    fn a_folder_that_does_not_exist_is_left_out_without_a_complaint() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let config = WorkerConfig { nk_caches_dir: None, ..WorkerConfig::default() };
        let f = found(home.path(), &[], &config);
        assert!(f.dirs.is_empty() && f.env.is_empty() && f.make.is_empty(), "{f:?}");
        assert!(f.skipped.is_empty(), "{:?}", f.skipped);
    }

    #[test]
    fn a_variable_naming_root_home_a_parent_of_home_or_a_relative_path_is_refused_and_said_so() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = root.path().join("people").join("me");
        dirs(&h, &[".npm"]);
        let parent = root.path().join("people");
        let config = WorkerConfig { extra_cache_dirs: vec!["/".into(), h.clone(), format!("{}/", h.display()).into(), "relative/cache".into(), parent.clone()], ..config_for(&h) };
        let f = found(&h, &[], &config);
        assert!(!f.dirs.contains(&h) && !f.dirs.contains(&parent) && !f.dirs.contains(&PathBuf::from("/")), "{:?}", f.dirs);
        assert!(f.dirs.iter().all(|d| d != Path::new("relative/cache")), "{:?}", f.dirs);
        let said = f.skipped.join("\n");
        assert!(said.contains("(the home folder)"), "{said}");
        assert!(said.contains("(the root folder)"), "{said}");
        assert!(said.contains("(a folder that contains the home folder)"), "{said}");
        assert!(said.contains("(not an absolute path)"), "{said}");
        // `h` and `h/` are the same refusal and are said once.
        assert_eq!(f.skipped.iter().filter(|s| s.ends_with("(the home folder)")).count(), 1, "{said}");
        // The person's own `.npm` is not writable, whatever else was refused.
        assert!(!f.dirs.contains(&h.join(".npm")), "{:?}", f.dirs);
    }

    #[test]
    fn an_nk_caches_folder_that_is_the_home_folder_is_refused_and_gives_nothing() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        let config = WorkerConfig { nk_caches_dir: Some(h.to_path_buf()), ..WorkerConfig::default() };
        let f = found(h, &[], &config);
        assert!(f.dirs.is_empty() && f.env.is_empty() && f.make.is_empty(), "{f:?}");
        assert!(f.skipped.iter().any(|s| s.contains("the home folder")), "{:?}", f.skipped);
    }

    #[test]
    fn a_symlink_to_the_home_folder_is_refused_too() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = root.path().join("home");
        fs::create_dir_all(&h).unwrap_or_else(|e| panic!("{e}"));
        let link = root.path().join("cachelink");
        std::os::unix::fs::symlink(&h, &link).unwrap_or_else(|e| panic!("{e}"));
        let config = WorkerConfig { extra_cache_dirs: vec![link], ..config_for(&h) };
        let f = found(&h, &[], &config);
        assert!(!f.dirs.iter().any(|d| d.ends_with("cachelink")), "{:?}", f.dirs);
        assert!(f.skipped.iter().any(|s| s.contains("the home folder")), "{:?}", f.skipped);
    }

    #[test]
    fn with_discovery_switched_off_only_the_extra_folders_remain() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let h = home.path();
        dirs(h, &[".npm", ".cargo/registry", "mine", "target-shared"]);
        let config = WorkerConfig { discover_tool_caches: false, extra_cache_dirs: vec![h.join("mine")], ..config_for(h) };
        let vars = [("CARGO_TARGET_DIR", h.join("target-shared").display().to_string())];
        let f = found(h, &vars, &config);
        assert_eq!(names(&f, h), ["mine"]);
        assert!(f.env.is_empty() && f.make.is_empty() && f.cargo_config.is_none(), "{f:?}");
    }

    #[test]
    fn too_wide_names_the_reason() {
        let home = Path::new("/Users/example");
        assert_eq!(too_wide(Path::new("/"), Some(home)).as_deref(), Some("the root folder"));
        assert_eq!(too_wide(Path::new("/Users"), Some(home)).as_deref(), Some("a folder that contains the home folder"));
        assert_eq!(too_wide(home, Some(home)).as_deref(), Some("the home folder"));
        assert_eq!(too_wide(Path::new("rel"), Some(home)).as_deref(), Some("not an absolute path"));
        assert_eq!(too_wide(Path::new("/Users/example/.npm"), Some(home)), None);
        assert_eq!(too_wide(Path::new("/opt/cache"), Some(home)), None);
        // Without a home folder only the root and relative paths can be refused.
        assert_eq!(too_wide(Path::new("/Users"), None), None);
    }
}
