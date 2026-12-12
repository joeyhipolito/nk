//! What is sent to the machine, and only that.
//!
//! The files of a workspace that git tracks or would track (not ignored), as they are on disk at that moment, so work that is not
//! committed yet is seen, and a file deleted here (even if git still lists it) is not sent. Never `.git`. A file is left out, and
//! counted for a note, when any part of its path (a folder or the file's own name) is named `.env`, `.env.*`, `.envrc`, `.netrc`, `.npmrc`,
//! `.pypirc`, `id_rsa*`, `id_ed25519*` or `id_ecdsa*`, ends `.pem`, `.p8`, `.p12`, `.key` or `.mobileprovision`, or holds `secret` or
//! `credential`, unless the repository's `send_also` names that exact path and git tracks it in the workspace. A link whose
//! target is an absolute path, or climbs out of the workspace at any point (even to come back in), is left out, and so is a regular file
//! with more than one hard link (it may be a file of somewhere else). A file is opened without following a link and must be the very file
//! that was looked at first. Names are kept as bytes, whatever they are.
//!
//! What is sent is first written down as a **manifest** (for each file or link: path, kind, mode, size and the SHA-256 of its bytes
//! or of its link target), and only the entries the machine lacks are written into the tar (their times kept to the second and their modes,
//! which the runner on the machine puts in place of the machine's copy), which is gzipped for the wire.

use crate::sha256::{Sha256, to_hex};
use crate::tool::{Call, Called, call};
use nk_core::{CancelToken, Fault, FaultKind, Outcome};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path};
use std::time::Duration;

/// How long `git ls-files` may take.
const LIST_LIMIT: Duration = Duration::from_secs(60);
/// The most bytes of the file list that are read (a workspace with this many bytes of names is refused).
const LIST_BYTES: usize = 64 * 1024 * 1024;
/// A file this big cannot be written in a tar header's size field.
const MAX_FILE: u64 = 0o77_777_777_777;

/// What was packed.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Packed {
    /// How many files and links are in the tar that was sent (the ones the machine lacked).
    pub files: usize,
    /// How many bytes of file content are in it.
    pub bytes: u64,
    /// How many files were left out because their name looks like a secret's.
    pub secrets_left_out: usize,
    /// How many links were left out because they point outside the workspace.
    pub links_left_out: usize,
    /// How many regular files were left out because they have more than one hard link.
    pub hard_links_left_out: usize,
    /// How many files and links the workspace has to send: the entries of its manifest.
    pub total: usize,
    /// How many of those have a secret-looking name and are there because the repository's `send_also` names them.
    pub allowed_also: usize,
    /// Whether the machine had none of them (an empty slot): everything was sent.
    pub whole: bool,
    /// How many bytes went over the wire in all: the manifest and the compressed tar, as uploaded.
    pub wire_bytes: u64,
}

impl Packed {
    /// How many files and links were left out for any reason.
    pub fn left_out(&self) -> usize {
        self.secrets_left_out + self.links_left_out + self.hard_links_left_out
    }

    /// What was left out and why, in words: `2 file(s) named like secrets, 1 link(s) that point outside the workspace`.
    pub fn left_out_words(&self) -> String {
        let mut parts = Vec::new();
        if self.secrets_left_out > 0 {
            parts.push(format!("{} file(s) named like secrets (.env, keys, certificates)", self.secrets_left_out));
        }
        if self.links_left_out > 0 {
            parts.push(format!("{} link(s) that point outside the workspace", self.links_left_out));
        }
        if self.hard_links_left_out > 0 {
            parts.push(format!("{} file(s) with more than one hard link", self.hard_links_left_out));
        }
        parts.join(", ")
    }
}

/// Whether a file's own name is one that is never sent.
pub fn looks_secret(name: &str) -> bool {
    secret_by_shape(name) || secret_by_word(name)
}

/// A name that is a secret by its shape (`.env`, `.env.*`, `.envrc`, `.netrc`, `.npmrc`, `.pypirc`, `id_rsa*`, `id_ed25519*`, `id_ecdsa*`,
/// or ending `.pem`, `.p8`, `.p12`, `.key`, `.mobileprovision`). `send_also` never lifts these.
pub fn secret_by_shape(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == ".env"
        || lower == ".envrc"
        || lower.starts_with(".env.")
        || [".netrc", ".npmrc", ".pypirc"].contains(&lower.as_str())
        || ["id_rsa", "id_ed25519", "id_ecdsa"].iter().any(|start| lower.starts_with(start))
        || [".pem", ".p8", ".p12", ".key", ".mobileprovision"].iter().any(|end| lower.ends_with(end))
}

/// A name that only holds the word `secret` or `credential` (`credentials.ts`): the one kind `send_also` may lift, for source files.
fn secret_by_word(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("secret") || lower.contains("credential")
}

/// Whether any part of a path (a folder or the file itself) is named like a secret.
pub(crate) fn path_looks_secret(rel: &Path) -> bool {
    rel.components().any(|part| matches!(part, Component::Normal(name) if looks_secret(&name.to_string_lossy())))
}

/// Whether any part of a path is a secret by its shape: the paths `send_also` may not name.
pub(crate) fn path_secret_by_shape(rel: &Path) -> bool {
    rel.components().any(|part| matches!(part, Component::Normal(name) if secret_by_shape(&name.to_string_lossy())))
}

/// The paths git lists for `ws` with `extra` arguments after `ls-files -z`. Relative to `ws`, in order, once each, as bytes.
fn list(ws: &Path, git: &Path, extra: &[String], cancel: &CancelToken) -> Outcome<BTreeSet<Vec<u8>>> {
    // Pinned to the git folder recorded when the workspace was made, with `core.fsmonitor` off: a worker that rewrote `.git` gets a
    // refusal here, not a git that reads the index of a repository of its own.
    let mut args = nk_git::pinned_git_args(ws)?;
    args.extend(["--literal-pathspecs", "ls-files", "-z"].iter().map(|s| (*s).to_string()));
    args.extend(extra.iter().cloned());
    let spec = Call { program: git, args: &args, stdin: None, dir: Some(ws), limit: LIST_LIMIT, keep_stdout: LIST_BYTES, env: &[nk_git::GIT_ENV] };
    match call(&spec, cancel, &|_, _, _| Ok(()))? {
        Called::Exited { code: Some(0), raw, truncated: false, .. } => Ok(raw.split(|byte| *byte == 0).filter(|p| !p.is_empty()).map(<[u8]>::to_vec).collect()),
        Called::Exited { truncated: true, .. } => Err(Fault::invalid(format!("{} lists more files than can be sent", ws.display()))),
        Called::Exited { code, stderr, .. } => Err(Fault::invalid(format!(
            "git could not list the files of {} (exit {}): {}",
            ws.display(),
            code.map_or("none".to_string(), |c| c.to_string()),
            stderr.lines().next().unwrap_or("")
        ))),
        Called::TimedOut => Err(Fault::new(FaultKind::Timeout, format!("git took over {} s to list the files of {}", LIST_LIMIT.as_secs(), ws.display()))),
        Called::Cancelled => Err(Fault::new(FaultKind::Cancelled, "cancelled while listing the files to send")),
        Called::NotStarted(why) | Called::NoTurn(why) => Err(Fault::io(why)),
    }
}

/// Which of the exact paths `paths` git tracks (in the index) in `ws`, as bytes. Asked with the pinned git, the paths taken literally.
pub(crate) fn tracked_of(ws: &Path, git: &Path, paths: &[String], cancel: &CancelToken) -> Outcome<BTreeSet<Vec<u8>>> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut extra = vec!["--cached".to_string(), "--".to_string()];
    extra.extend(paths.iter().cloned());
    list(ws, git, &extra, cancel)
}

/// Whether the link at `link` may be sent: its target, as written, is relative and never climbs out of the workspace, not even
/// to come back in (a path of this Mac, or a way out and back through the workspace's own folder name, means something else, or
/// nothing, on the machine).
pub(crate) fn stays_inside(ws_real: &Path, link: &Path) -> bool {
    let Ok(target) = std::fs::read_link(link) else { return false };
    if target.is_absolute() {
        return false;
    }
    let Some(folder) = link.parent().and_then(|p| p.strip_prefix(ws_real).ok()) else { return false };
    let mut depth = i64::try_from(folder.components().count()).unwrap_or(0);
    for part in target.components() {
        match part {
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return false,
        }
    }
    true
}

/// What one entry of a workspace is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Link,
}

/// One file or link of the workspace, as it was when it was looked at.
#[derive(Clone, Debug)]
pub(crate) struct Item {
    pub rel: Vec<u8>,
    pub kind: Kind,
    pub mode: u32,
    pub mtime: u64,
    pub size: u64,
    /// The SHA-256 of a file's bytes, or of a link's target text (as bytes).
    pub hash: String,
    /// A link's target.
    pub link: Vec<u8>,
    pub dev: u64,
    pub ino: u64,
}

/// Everything about a workspace that is to be sent, before any of it is written: what the manifest holds and what was left out.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    pub ws_real: std::path::PathBuf,
    pub items: Vec<Item>,
    pub secrets_left_out: usize,
    pub links_left_out: usize,
    pub hard_links_left_out: usize,
    pub allowed_also: usize,
}

impl Plan {
    /// The counts of a [`Packed`] before anything is written: what was left out and what the workspace holds.
    pub fn packed(&self) -> Packed {
        Packed {
            secrets_left_out: self.secrets_left_out,
            links_left_out: self.links_left_out,
            hard_links_left_out: self.hard_links_left_out,
            total: self.items.len(),
            allowed_also: self.allowed_also,
            ..Packed::default()
        }
    }
}

/// Opens `full` without following a link, and checks it is the very file (`dev`, `ino`) that was looked at.
fn open_same(full: &Path, dev: u64, ino: u64) -> Outcome<File> {
    let source = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(full)
        .map_err(|e| Fault::io(format!("cannot read {} (it changed while the files were being listed?): {e}", full.display())))?;
    let opened = source.metadata().map_err(|e| Fault::io(format!("cannot read {}: {e}", full.display())))?;
    if opened.dev() != dev || opened.ino() != ino {
        return Err(Fault::io(format!("{} changed while the files were being listed", full.display())));
    }
    Ok(source)
}

/// Looks at the workspace: lists its files with git, judges each, and fingerprints what is to be sent. `also` is the repository's
/// `send_also`: exact relative paths that are sent although their name looks like a secret's, when git tracks them in `ws`.
pub(crate) fn plan(ws: &Path, git: &Path, also: &[String], cancel: &CancelToken) -> Outcome<Plan> {
    let ws_real = std::fs::canonicalize(ws).map_err(|e| Fault::invalid(format!("the workspace {} cannot be read: {e}", ws.display())))?;
    let paths = list(&ws_real, git, &["--cached".to_string(), "--others".to_string(), "--exclude-standard".to_string()], cancel)?;
    let allowed = tracked_of(&ws_real, git, also, cancel)?;
    let mut plan = Plan { ws_real: ws_real.clone(), items: Vec::new(), secrets_left_out: 0, links_left_out: 0, hard_links_left_out: 0, allowed_also: 0 };
    for rel in &paths {
        let rel_path = Path::new(OsStr::from_bytes(rel));
        if cancel.is_cancelled() {
            return Err(Fault::new(FaultKind::Cancelled, "cancelled while looking at the files to send"));
        }
        if rel_path.components().any(|part| matches!(part, Component::Normal(name) if name == ".git")) {
            continue;
        }
        let full = ws_real.join(rel_path);
        // Not on disk (deleted here, git still lists it), a folder (a nested repository), or a socket or pipe: not sent.
        let Ok(meta) = std::fs::symlink_metadata(&full) else { continue };
        if !(meta.is_file() || meta.file_type().is_symlink()) {
            continue;
        }
        let mut by_also = false;
        if path_looks_secret(rel_path) {
            if allowed.contains(rel) && !path_secret_by_shape(rel_path) && also.iter().any(|path| path.as_bytes() == rel.as_slice()) {
                by_also = true;
            } else {
                plan.secrets_left_out += 1;
                continue;
            }
        }
        let mtime = u64::try_from(meta.mtime()).unwrap_or(0);
        if meta.file_type().is_symlink() {
            if !stays_inside(&ws_real, &full) {
                plan.links_left_out += 1;
                continue;
            }
            let target = std::fs::read_link(&full).map_err(|e| Fault::io(format!("cannot read the link {}: {e}", full.display())))?;
            let target = target.as_os_str().as_bytes().to_vec();
            let mut sha = Sha256::new();
            sha.update(&target);
            plan.items.push(Item { rel: rel.clone(), kind: Kind::Link, mode: 0o777, mtime, size: 0, hash: sha.finish(), link: target, dev: 0, ino: 0 });
            plan.allowed_also += usize::from(by_also);
            continue;
        }
        if meta.len() > MAX_FILE {
            return Err(Fault::invalid(format!("{} is too big to send ({} bytes)", full.display(), meta.len())));
        }
        if meta.nlink() > 1 {
            plan.hard_links_left_out += 1;
            continue;
        }
        // Opened without following a link, and it must be the file that was looked at: one swapped for a link since is not read.
        let mut source = open_same(&full, meta.dev(), meta.ino())?;
        let mut sha = Sha256::new();
        let mut buffer = vec![0u8; 1 << 20];
        let mut read = 0u64;
        loop {
            let n = source.read(&mut buffer).map_err(|e| Fault::io(format!("cannot read {}: {e}", full.display())))?;
            if n == 0 {
                break;
            }
            sha.update(&buffer[..n]);
            read += n as u64;
        }
        if read != meta.len() {
            return Err(Fault::io(format!("{} changed while it was being read: {read} of {} bytes", full.display(), meta.len())));
        }
        let mode = meta.permissions().mode() & 0o777;
        plan.items.push(Item { rel: rel.clone(), kind: Kind::File, mode, mtime, size: meta.len(), hash: sha.finish(), link: Vec::new(), dev: meta.dev(), ino: meta.ino() });
        plan.allowed_also += usize::from(by_also);
    }
    Ok(plan)
}

/// The manifest as JSON: `{"v":1,"entries":[{"p": path, "k": "f" or "l", "m": mode, "s": size, "h": SHA-256}, ...]}`. A path that is not
/// UTF-8 is given as `"pb"`, its bytes in hex. The runner on the machine hashes what is really on its disk against this.
pub(crate) fn manifest_json(plan: &Plan) -> Vec<u8> {
    let entries: Vec<Value> = plan
        .items
        .iter()
        .map(|item| {
            let mut entry = serde_json::Map::new();
            match std::str::from_utf8(&item.rel) {
                Ok(text) => entry.insert("p".into(), json!(text)),
                Err(_) => entry.insert("pb".into(), json!(to_hex(&item.rel))),
            };
            entry.insert("k".into(), json!(if item.kind == Kind::Link { "l" } else { "f" }));
            entry.insert("m".into(), json!(item.mode));
            entry.insert("s".into(), json!(item.size));
            entry.insert("h".into(), json!(item.hash));
            Value::Object(entry)
        })
        .collect();
    json!({"v": 1, "entries": entries}).to_string().into_bytes()
}

/// Writes `bytes` gzipped into `dst`.
pub(crate) fn gzip_bytes(bytes: &[u8], dst: &Path, cancel: &CancelToken) -> Outcome<()> {
    let raw = dst.with_extension("raw");
    std::fs::write(&raw, bytes).map_err(|e| Fault::io(format!("cannot write {}: {e}", raw.display())))?;
    let done = gzip(&raw, dst, cancel);
    let _ = std::fs::remove_file(&raw);
    done
}

/// Gzips the file `src` into `dst` with the system's `gzip` (the standard library has none), ended at once on a cancel.
pub(crate) fn gzip(src: &Path, dst: &Path, cancel: &CancelToken) -> Outcome<()> {
    let input = File::open(src).map_err(|e| Fault::io(format!("cannot read {}: {e}", src.display())))?;
    let output = File::create(dst).map_err(|e| Fault::io(format!("cannot write {}: {e}", dst.display())))?;
    let mut command = std::process::Command::new("gzip");
    command.args(["-1", "-n", "-c"]).env_clear().stdin(input).stdout(output).stderr(std::process::Stdio::null());
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let mut child = command.spawn().map_err(|e| Fault::io(format!("cannot start gzip: {e}")))?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(Fault::io(format!("gzip failed ({status}) on {}", src.display()))),
            Ok(None) => {}
            Err(e) => return Err(Fault::io(format!("cannot wait for gzip: {e}"))),
        }
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Fault::new(FaultKind::Cancelled, "cancelled while compressing the files to send"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A reader that fingerprints what passes through it.
struct Fingerprinting<'a, R> {
    inner: R,
    sha: &'a mut Sha256,
}

impl<R: Read> Read for Fingerprinting<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buffer)?;
        self.sha.update(&buffer[..n]);
        Ok(n)
    }
}

/// Writes the items of `plan` that `wanted` says yes to into the tar file `out`: the files as they are now (and each must still be the bytes
/// the manifest names: one that changed since is a fault, never a file the machine would check against another fingerprint). Returns how many
/// entries and how many bytes of content were written.
pub(crate) fn write_tar(plan: &Plan, wanted: &[bool], out: &Path, cancel: &CancelToken) -> Outcome<(usize, u64)> {
    let file = File::create(out).map_err(|e| Fault::io(format!("cannot write {}: {e}", out.display())))?;
    let mut tar = BufWriter::new(file);
    let (mut files, mut bytes) = (0usize, 0u64);
    for (item, _) in plan.items.iter().zip(wanted).filter(|(_, wanted)| **wanted) {
        if cancel.is_cancelled() {
            return Err(Fault::new(FaultKind::Cancelled, "cancelled while packing the files to send"));
        }
        let rel = item.rel.as_slice();
        let full = plan.ws_real.join(OsStr::from_bytes(rel));
        match item.kind {
            Kind::Link => {
                let now = std::fs::read_link(&full).map_err(|e| Fault::io(format!("cannot read the link {}: {e}", full.display())))?;
                if now.as_os_str().as_bytes() != item.link.as_slice() {
                    return Err(Fault::io(format!("the link {} changed while the files were being sent", full.display())));
                }
                write_entry(&mut tar, rel, Entry::Link { target: &item.link, mtime: item.mtime })?;
            }
            Kind::File => {
                let mut source = open_same(&full, item.dev, item.ino)?;
                let mut sha = Sha256::new();
                {
                    let mut reading = Fingerprinting { inner: &mut source, sha: &mut sha };
                    write_entry(&mut tar, rel, Entry::File { mode: item.mode, mtime: item.mtime, size: item.size, source: &mut reading })?;
                }
                if sha.finish() != item.hash {
                    return Err(Fault::io(format!("{} changed while the files were being sent", full.display())));
                }
                bytes += item.size;
            }
        }
        files += 1;
    }
    tar.write_all(&[0u8; 1024]).map_err(|e| Fault::io(format!("cannot write {}: {e}", out.display())))?;
    tar.flush().map_err(|e| Fault::io(format!("cannot write {}: {e}", out.display())))?;
    Ok((files, bytes))
}

/// Writes the files of `ws` that are to be sent, all of them, into the tar file `out`. See the module's words for what is and is not.
/// (The manifest way sends only what the machine lacks; this is the whole workspace in one file.)
pub fn pack(ws: &Path, git: &Path, out: &Path, cancel: &CancelToken) -> Outcome<Packed> {
    let plan = plan(ws, git, &[], cancel)?;
    let wanted = vec![true; plan.items.len()];
    let (files, bytes) = write_tar(&plan, &wanted, out, cancel)?;
    Ok(Packed { files, bytes, whole: true, ..plan.packed() })
}

enum Entry<'a> {
    File { mode: u32, mtime: u64, size: u64, source: &'a mut dyn Read },
    Link { target: &'a [u8], mtime: u64 },
}

/// Writes `value` as an octal number filling `field`: zero padded, ending in a NUL.
fn octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    let bytes = text.as_bytes();
    let take = bytes.len().min(width);
    field[..width].fill(b'0');
    field[width - take..width].copy_from_slice(&bytes[bytes.len() - take..]);
    field[width] = 0;
}

/// One 512 byte header.
fn header(name: &[u8], mode: u32, size: u64, mtime: u64, kind: u8, link: &[u8]) -> [u8; 512] {
    let mut block = [0u8; 512];
    block[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
    octal(&mut block[100..108], u64::from(mode));
    octal(&mut block[108..116], 0);
    octal(&mut block[116..124], 0);
    octal(&mut block[124..136], size);
    octal(&mut block[136..148], mtime);
    block[148..156].fill(b' ');
    block[156] = kind;
    block[157..157 + link.len().min(100)].copy_from_slice(&link[..link.len().min(100)]);
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    let sum: u64 = block.iter().map(|b| u64::from(*b)).sum();
    let text = format!("{sum:06o}");
    block[148..154].copy_from_slice(text.as_bytes());
    block[154] = 0;
    block[155] = b' ';
    block
}

/// One extended header record: `<length> <key>=<value>\n`, where the length counts the whole record.
fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let rest = key.len() + value.len() + 3;
    let mut length = rest;
    loop {
        let next = rest + length.to_string().len();
        if next == length {
            break;
        }
        length = next;
    }
    let mut record = format!("{length} {key}=").into_bytes();
    record.extend_from_slice(value);
    record.push(b'\n');
    record
}

fn pad(out: &mut impl Write, written: u64) -> std::io::Result<()> {
    let rest = (512 - written % 512) % 512;
    out.write_all(&vec![0u8; usize::try_from(rest).unwrap_or(0)])
}

fn write_entry(out: &mut impl Write, rel: &[u8], entry: Entry<'_>) -> Outcome<()> {
    let io = |e: std::io::Error| Fault::io(format!("cannot write the tar of the files to send: {e}"));
    let link_text = match &entry {
        Entry::Link { target, .. } => target.to_vec(),
        Entry::File { .. } => Vec::new(),
    };
    // A path or a link target of more than 100 bytes goes in an extended header that comes first.
    let mut records = Vec::new();
    if rel.len() > 100 {
        records.extend(pax_record("path", rel));
    }
    if link_text.len() > 100 {
        records.extend(pax_record("linkpath", &link_text));
    }
    if !records.is_empty() {
        out.write_all(&header(b"././@PaxHeader", 0o644, records.len() as u64, 0, b'x', &[])).map_err(io)?;
        out.write_all(&records).map_err(io)?;
        pad(out, records.len() as u64).map_err(io)?;
    }
    match entry {
        Entry::Link { mtime, .. } => out.write_all(&header(rel, 0o777, 0, mtime, b'2', &link_text)).map_err(io),
        Entry::File { mode, mtime, size, source } => {
            out.write_all(&header(rel, mode, size, mtime, b'0', &[])).map_err(io)?;
            let copied = std::io::copy(&mut source.take(size), out).map_err(io)?;
            if copied != size {
                return Err(Fault::io(format!("{} changed while it was being read: {copied} of {size} bytes", String::from_utf8_lossy(rel))));
            }
            pad(out, size).map_err(io)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?}");
    }

    /// The names in a tar file, as the system's `tar` reads them.
    fn names(tar: &Path) -> Vec<String> {
        let out = Command::new("tar").arg("-tf").arg(tar).output().unwrap();
        assert!(out.status.success(), "tar reads what was written: {}", String::from_utf8_lossy(&out.stderr));
        let mut names: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect();
        names.sort();
        names
    }

    #[test]
    fn a_tracked_an_untracked_and_an_uncommitted_file_are_sent_and_an_ignored_one_a_git_folder_a_secret_and_an_outside_link_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(ws.join("src/lib.rs"), "fn a() {}\n").unwrap();
        std::fs::write(ws.join("gone.txt"), "x").unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "one"]);
        // Uncommitted change, a file git has not seen, a file deleted here that git still lists, and what must not go.
        std::fs::write(ws.join("src/lib.rs"), "fn a() { /* edited */ }\n").unwrap();
        std::fs::write(ws.join("new.rs"), "fn n() {}\n").unwrap();
        std::fs::remove_file(ws.join("gone.txt")).unwrap();
        std::fs::create_dir_all(ws.join("target")).unwrap();
        std::fs::write(ws.join("target/out.bin"), "built").unwrap();
        for secret in [".env", ".env.local", "key.pem", "cert.p12", "AuthKey.p8", "app.mobileprovision", "my.key", "client_secret.json", "Credentials.txt"] {
            std::fs::write(ws.join(secret), "s").unwrap();
        }
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "o").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("out-link")).unwrap();
        std::os::unix::fs::symlink("../../../etc/hosts", ws.join("out-rel-link")).unwrap();
        std::os::unix::fs::symlink("src/lib.rs", ws.join("in-link")).unwrap();
        // N9: an absolute target (even inside the workspace) and one that climbs out and back in are not sent either.
        std::os::unix::fs::symlink(ws.join("src/lib.rs"), ws.join("abs-in-link")).unwrap();
        std::os::unix::fs::symlink("../ws/src/lib.rs", ws.join("up-and-back")).unwrap();

        let tar = dir.path().join("ws.tar");
        let packed = pack(&ws, Path::new("git"), &tar, &CancelToken::new()).unwrap();
        assert_eq!(names(&tar), [".gitignore", "in-link", "new.rs", "src/lib.rs"], "tracked, untracked and a link that stays inside; not ignored, secret, deleted or outside");
        assert_eq!((packed.files, packed.secrets_left_out, packed.links_left_out), (4, 9, 4));
        let listing = Command::new("tar").arg("-xOf").arg(&tar).arg("src/lib.rs").output().unwrap();
        assert!(String::from_utf8_lossy(&listing.stdout).contains("edited"), "the file as it is on disk, not as it was committed");
    }

    #[test]
    fn a_long_path_is_written_so_that_a_reader_gets_it_whole_and_the_time_and_mode_of_a_file_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let deep = "d".repeat(60);
        let long = format!("{deep}/{deep}/file-with-a-long-name.txt");
        std::fs::create_dir_all(ws.join(format!("{deep}/{deep}"))).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join(&long), "hello").unwrap();
        std::fs::write(ws.join("run.sh"), "#!/bin/sh\n").unwrap();
        let mut perms = std::fs::metadata(ws.join("run.sh")).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(ws.join("run.sh"), perms).unwrap();
        // A time in the past.
        let ok = Command::new("touch").args(["-t", "202001020304.05"]).arg(ws.join("run.sh")).status().unwrap().success();
        assert!(ok);
        let tar = dir.path().join("ws.tar");
        pack(&ws, Path::new("git"), &tar, &CancelToken::new()).unwrap();
        assert_eq!(names(&tar), [long.clone(), "run.sh".to_string()]);
        let verbose = Command::new("tar").arg("-tvf").arg(&tar).output().unwrap();
        let text = String::from_utf8_lossy(&verbose.stdout).to_string();
        let line = text.lines().find(|l| l.ends_with("run.sh")).unwrap_or("");
        assert!(line.starts_with("-rwxr-xr-x") && line.contains("2020"), "mode and time kept: {line}");
    }

    #[test]
    fn a_secret_is_known_by_any_part_of_its_path_and_by_the_files_that_hold_a_login_and_a_file_with_two_hard_links_is_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("secrets")).unwrap();
        std::fs::create_dir_all(ws.join(".aws")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        git(&ws, &["init", "-q"]);
        for secret in ["secrets/notes.txt", ".aws/credentials", ".envrc", ".netrc", ".npmrc", ".pypirc", "id_rsa", "id_ed25519.pub", "src/id_ecdsa"] {
            std::fs::write(ws.join(secret), "s").unwrap();
        }
        std::fs::write(ws.join("src/ok.rs"), "fn main() {}\n").unwrap();
        std::fs::write(ws.join("one"), "same file").unwrap();
        std::fs::hard_link(ws.join("one"), ws.join("two")).unwrap();
        let tar = dir.path().join("ws.tar");
        let packed = pack(&ws, Path::new("git"), &tar, &CancelToken::new()).unwrap();
        assert_eq!(names(&tar), ["src/ok.rs"], "only what is not a secret by any part of its path, and not a hard link");
        assert_eq!((packed.secrets_left_out, packed.hard_links_left_out), (9, 2));
    }

    #[test]
    fn a_folder_that_is_not_a_repository_is_refused_and_a_secret_name_is_judged_by_the_files_own_name() {
        let dir = tempfile::tempdir().unwrap();
        let said = pack(dir.path(), Path::new("git"), &dir.path().join("x.tar"), &CancelToken::new()).err().map(|f| f.message).unwrap_or_default();
        assert!(said.contains("git could not list"), "{said}");
        for name in [".env", ".ENV.production", "x.PEM", "mysecrets.txt", "aws_credentials"] {
            assert!(looks_secret(name), "{name}");
        }
        for name in ["environment.rs", "env.rs", "monkey.rs", "keyboard.rs", ".envrc-less"] {
            assert!(!looks_secret(name), "{name}");
        }
    }

    /// The manifest names each file and link with its kind, mode, size and fingerprint, and a link's fingerprint is that of its
    /// target text, so that it is never the fingerprint of a file whose bytes are that text.
    #[test]
    fn the_manifest_tells_a_link_from_a_file_whose_bytes_are_the_links_target() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join("target.txt"), "hello").unwrap();
        std::fs::write(ws.join("same-as-target"), "target.txt").unwrap();
        std::os::unix::fs::symlink("target.txt", ws.join("link")).unwrap();
        let plan = plan(&ws, Path::new("git"), &[], &CancelToken::new()).unwrap();
        let value: Value = serde_json::from_slice(&manifest_json(&plan)).unwrap();
        let entries = value["entries"].as_array().unwrap();
        let find = |name: &str| entries.iter().find(|e| e["p"] == name).unwrap().clone();
        assert_eq!((find("link")["k"].as_str(), find("same-as-target")["k"].as_str()), (Some("l"), Some("f")));
        assert_eq!(find("link")["h"], find("same-as-target")["h"], "the same bytes: only the kind tells them apart");
        assert_eq!(find("target.txt")["s"], json!(5));
    }

    /// A secret-named file is sent only when `send_also` names its exact path and git tracks it; `.env.local` beside it stays out.
    #[test]
    fn a_secret_named_file_is_sent_when_send_also_names_its_exact_path_and_git_tracks_it_and_not_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("src/server/admin")).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join("src/server/admin/credentials.ts"), "export const x = 1\n").unwrap();
        std::fs::write(ws.join("src/server/admin/.env.local"), "K=V\n").unwrap();
        std::fs::write(ws.join("src/server/admin/new-secrets.ts"), "x\n").unwrap();
        git(&ws, &["add", "src/server/admin/credentials.ts", "src/server/admin/.env.local"]);
        let also = vec!["src/server/admin/credentials.ts".to_string(), "src/server/admin/new-secrets.ts".to_string()];
        let plan = plan(&ws, Path::new("git"), &also, &CancelToken::new()).unwrap();
        let sent: Vec<String> = plan.items.iter().map(|i| String::from_utf8_lossy(&i.rel).into_owned()).collect();
        assert_eq!(sent, ["src/server/admin/credentials.ts"], "the tracked one named exactly; the untracked one named is not tracked, and `.env.local` is not named");
        assert_eq!((plan.secrets_left_out, plan.allowed_also), (2, 1));
    }
}
