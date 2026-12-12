#!/usr/bin/env python3
"""The runner nk puts on the machine that runs a check for it.

It uses only Python's standard library. The tool can reach the machine only through `colab exec`, which runs one cell at a time
in one kernel and lets a cell outlive the call that asked for it, so nothing here may take long: every call below ends within
8 seconds, and the work itself (putting the files in place, the command, the setup) is done by a supervisor that is detached
from the call and writes a result file. nk asks for the result again until it is there.

  start                job as one line of JSON on stdin (`kind` is `run` or `setup`). When the job's folder is not there, make it
                       and start the supervisor; when it is there (the call was asked twice), start nothing. Then wait up to 8 s
                       for the result file and print `NK-RESULT <json>`, or `NK-PENDING`.
  result <dir> <secs>  wait up to <secs> (8 at most) for the result file; print `NK-RESULT <json>`, `NK-PENDING` or `NK-NONE`
                       (no such job)
  end <dir>            leave a mark in the job's folder (so that a job that has not started never will) and end the command and
                       everything it started; print `NK-ENDED`

The supervisor first puts the sent files in place, then runs the command (or the setup commands, with one limit for all of them).

A job of the kind `ask` (it carries a `manifest`: the parts of a gzipped JSON list of every file and link the workspace
holds, with its kind, mode, size and SHA-256) hashes what is really on this machine's copy of the workspace and answers which entries
it lacks or has different (`missing`, as numbers in the list, or `all`). A `run` or `setup` job that carries a `manifest` puts the entries
it was sent (`incoming`: the parts of a gzipped tar) in place, removes the names it placed before that the manifest does not hold, and then
checks the whole copy against the manifest, still under the same hold of `ws.lock` that runs the command: any difference is a Fault.
A result is `{"id", "nonce", ...}`. The nonce is given to the supervisor on its standard input and is in no file of the job; it stops a
result written by mistake or left by an earlier job from being taken for this one's. It does NOT stop a command that goes looking for
it on the machine (the cell that carried it may be in the kernel's history). A result with a `fault` is not the command's verdict: the machine could not do what
was asked (a file was not there, the command could not be started, the machine ended the command). Nothing here prints a variable
of the environment.
"""
import fcntl
import gzip
import hashlib
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import time
import zlib

TAIL_CHARS = 4000
# An `ask` that finds more than this many entries missing says "all" and gives no list (the answer is read through a call that keeps
# only the end of what it printed).
ASK_LIST_MAX = 20000
WAIT_AT_MOST = 8.0


class Fault(Exception):
    """The machine could not do what was asked; this is not the command's verdict."""


def say(line):
    sys.stdout.write(line + "\n")
    sys.stdout.flush()


def tail_of(path):
    """The last TAIL_CHARS characters of a file, with bytes that are not UTF-8 replaced."""
    try:
        size = os.path.getsize(path)
        with open(path, "rb") as f:
            f.seek(max(0, size - (TAIL_CHARS * 4 + 16)))
            data = f.read()
    except OSError:
        return ""
    return data.decode("utf-8", "replace")[-TAIL_CHARS:]


def key_dir(job):
    return os.path.join(job["root"], job["key"])


def inside(base, rel):
    """The path of `rel` under `base`, or None when `rel` would leave it."""
    if not rel or rel.startswith("/") or ".." in rel.split("/"):
        return None
    return os.path.join(base, rel)


def real_parents(ws, dest):
    """Every folder from `ws` down to the folder of `dest` is a real folder of this copy. What is in the way (a link, which is never
    followed, or a file) is removed and a folder made in its place. A command that left `ws/out -> /usr` on the machine therefore cannot
    make a later placement write or remove anything outside the copy."""
    rel = os.path.relpath(os.path.dirname(dest), ws)
    if rel == ".":
        return
    here = ws
    for part in rel.split("/"):
        here = os.path.join(here, part)
        try:
            kind = os.lstat(here)
        except FileNotFoundError:
            os.mkdir(here)
            continue
        if not stat.S_ISDIR(kind.st_mode):
            os.remove(here)
            os.mkdir(here)


def clear_way(ws, dest):
    """Make `dest` free to be written as a file or link: its folders are real folders (see `real_parents`) and what is at `dest`
    itself is removed without following it."""
    real_parents(ws, dest)
    try:
        kind = os.lstat(dest)
    except OSError:
        return
    if stat.S_ISDIR(kind.st_mode):
        shutil.rmtree(dest)
    else:
        os.remove(dest)


def remove_gone(ws, rel):
    """Remove a name that was placed before and is no longer sent. A link on the way to it is never followed: the name is then not
    inside this copy, and nothing is removed."""
    dest = inside(ws, rel)
    if dest is None:
        return
    here = ws
    folder = os.path.dirname(rel)
    for part in (folder.split("/") if folder else []):
        here = os.path.join(here, part)
        try:
            kind = os.lstat(here)
        except OSError:
            return
        if not stat.S_ISDIR(kind.st_mode):
            return
    try:
        kind = os.lstat(dest)
    except OSError:
        return
    if stat.S_ISDIR(kind.st_mode):
        return
    os.remove(dest)
    parent = os.path.dirname(dest)
    while len(parent) > len(ws):
        try:
            os.rmdir(parent)
        except OSError:
            break
        parent = os.path.dirname(parent)


def write_json(path, value):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(value, f)
    os.replace(tmp, path)


def same_file(tf, member, dest, mode):
    """True when `dest` is a plain file (not a link) that has the sent size, the sent mode and the sent bytes. Never judged by time."""
    try:
        have = os.lstat(dest)
    except OSError:
        return False
    if not stat.S_ISREG(have.st_mode) or have.st_size != member.size or (have.st_mode & 0o777) != mode:
        return False
    try:
        with open(dest, "rb") as mine:
            sent = tf.extractfile(member)
            while True:
                chunk = sent.read(1 << 16)
                if not chunk:
                    return True
                if mine.read(len(chunk)) != chunk:
                    return False
    except OSError:
        return False


def names_in(path):
    """The names a placement list holds (a JSON list of names), or none when the file is not there or cannot be read."""
    try:
        with open(path) as f:
            return set(json.load(f))
    except (OSError, ValueError, TypeError):
        return set()


def file_sha256(path):
    """The SHA-256 of a file's bytes, as hex."""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                return h.hexdigest()
            h.update(chunk)


def entry_path(e):
    """The name of a manifest entry: `p` is text, `pb` the bytes of a name that is not UTF-8, in hex."""
    if "pb" in e:
        return bytes.fromhex(e["pb"]).decode("utf-8", "surrogateescape")
    return e["p"]


class Disk:
    """What is really on this machine's copy of a workspace, looked at by a manifest. Nothing here believes a record: it reads the disk."""

    def __init__(self, ws):
        self.ws = ws
        self.real = os.path.realpath(ws)
        self.folders = {}

    def folder_ok(self, folder):
        """No folder on the way to a file is a link out of the copy."""
        found = self.folders.get(folder)
        if found is None:
            rel = os.path.relpath(folder, self.ws)
            found = os.path.realpath(folder) == (self.real if rel == "." else os.path.join(self.real, rel))
            self.folders[folder] = found
        return found

    def has(self, e):
        """True when the copy holds exactly this entry: a link of this very target, or a plain file of this kind, size, mode and SHA-256.
        The kind is part of it, so a link never passes for a file whose bytes equal its target."""
        dest = inside(self.ws, entry_path(e))
        if dest is None or not self.folder_ok(os.path.dirname(dest)):
            return False
        try:
            have = os.lstat(dest)
            if e["k"] == "l":
                return stat.S_ISLNK(have.st_mode) and hashlib.sha256(os.fsencode(os.readlink(dest))).hexdigest() == e["h"]
            if not stat.S_ISREG(have.st_mode) or have.st_size != e["s"] or (have.st_mode & 0o777) != e["m"]:
                return False
            return file_sha256(dest) == e["h"]
        except OSError:
            return False


def own_part(job, path):
    """True when `path` is one of this slot's own parts: a plain file (not a link) in the job's own folder whose name starts with the
    slot's key and a dot and holds `.part-`. A job never makes this runner read or remove any other file."""
    base = os.path.basename(path)
    try:
        in_root = os.path.realpath(os.path.dirname(os.path.abspath(path))) == os.path.realpath(job["root"])
    except (OSError, ValueError):
        return False
    return in_root and base.startswith(job["key"] + ".") and ".part-" in base and not os.path.islink(path)


def join_parts(job, spec, dest):
    """The parts of an upload put end to end in `dest`. A Fault unless every part is one of this slot's own and the whole is the size and
    the SHA-256 nk said."""
    h = hashlib.sha256()
    size = 0
    for part in spec["parts"]:
        if not own_part(job, part):
            raise Fault("a part of what was sent is not one of this copy's own parts: " + part)
    try:
        with open(dest, "wb") as out:
            for part in spec["parts"]:
                try:
                    f = open(part, "rb")
                except OSError:
                    raise Fault("a part of what was sent is not at " + part)
                with f:
                    while True:
                        chunk = f.read(1 << 20)
                        if not chunk:
                            break
                        h.update(chunk)
                        size += len(chunk)
                        out.write(chunk)
    except OSError as e:
        raise Fault("the parts of what was sent could not be joined: %s" % e)
    if size != spec["size"] or h.hexdigest() != spec["sha256"]:
        raise Fault("the parts of what was sent do not make the file that was sent (their size or SHA-256 differs)")


def gunzip(src, dest, limit):
    """`src` gunzipped into the plain file `dest` (a tar is never placed from a gzip stream: reading it back needs a seek). A Fault when
    it unpacks to more than `limit` bytes, which is what the manifest and the tar's own blocks can account for."""
    written = 0
    try:
        with gzip.open(src, "rb") as f, open(dest, "wb") as out:
            while True:
                chunk = f.read(1 << 20)
                if not chunk:
                    break
                written += len(chunk)
                if written > limit:
                    raise Fault("what was sent unpacks to more than the manifest allows (%d bytes)" % limit)
                out.write(chunk)
    except (OSError, EOFError, zlib.error) as e:
        raise Fault("what was sent cannot be unpacked: %s" % e)


def remove_quietly(path):
    try:
        os.remove(path)
    except OSError:
        pass


def remove_parts(job, spec):
    """Remove the parts of an upload, and only the ones that are this slot's own (see `own_part`)."""
    if isinstance(spec, dict):
        for part in spec.get("parts", []):
            if own_part(job, part):
                remove_quietly(part)


def load_manifest(job):
    """The entries of the job's manifest, from its parts."""
    kd = key_dir(job)
    os.makedirs(kd, exist_ok=True)
    tmp = os.path.join(kd, "manifest-%s.gz" % job["id"])
    try:
        join_parts(job, job["manifest"], tmp)
        try:
            with gzip.open(tmp, "rb") as f:
                data = json.load(f)
        except (OSError, EOFError, zlib.error, ValueError) as e:
            raise Fault("the manifest cannot be read: %s" % e)
    finally:
        remove_quietly(tmp)
    entries = data.get("entries") if isinstance(data, dict) else None
    if not isinstance(data, dict) or data.get("v") != 1 or not isinstance(entries, list):
        raise Fault("the manifest is not one this runner reads")
    return entries


def apply_sent(job):
    """Puts what was sent (the parts of a gzipped tar of the entries the machine lacked, or nothing) in place, with the rules of
    `apply_incoming` (a file is written with the machine's clock, a link is replaced), removes the names it placed before that the manifest
    does not hold, and then checks the whole copy against the manifest. Any entry that is not exactly what the manifest says is a Fault, so
    that a command never runs on bytes that are not the workspace's."""
    kd = key_dir(job)
    ws = os.path.join(kd, "ws")
    if os.path.islink(ws):
        os.remove(ws)
    os.makedirs(ws, exist_ok=True)
    spec = job.get("incoming")
    plain = None
    tf = None
    members = []
    try:
        entries = load_manifest(job)
        names = set(entry_path(e) for e in entries)
        for name in sorted(names):
            if inside(ws, name) is None:
                raise Fault("the manifest names a file that leaves the workspace: " + name)
        if spec:
            # What the manifest and the tar's own blocks (a header, a long name and padding for each member, the end) can account for.
            limit = sum(e["s"] for e in entries if isinstance(e.get("s"), int)) + 4096 * len(entries) + 20480
            plain = os.path.join(kd, "incoming-%s.tar" % job["id"])
            joined = plain + ".gz"
            try:
                join_parts(job, spec, joined)
                gunzip(joined, plain, limit)
            finally:
                remove_quietly(joined)
            try:
                tf = tarfile.open(plain)
            except (OSError, tarfile.TarError) as e:
                raise Fault("the sent files cannot be read: %s" % e)
            members = [m for m in tf.getmembers() if m.isfile() or m.issym()]
            for m in members:
                if m.name not in names:
                    raise Fault("a file was sent that the manifest does not name: " + m.name)
        placed = os.path.join(kd, "placed.json")
        legacy = os.path.join(kd, "manifest.json")
        old = names_in(placed)
        # An older runner's list: its placement cannot be judged by content, so the ask said "all" and every file is written here.
        whole = os.path.lexists(legacy)
        if whole:
            old |= names_in(legacy)
        # Written before anything is put in place: a run that is cut short leaves names the next one still knows to remove.
        write_json(placed, sorted(old | names))
        for gone in old - names:
            remove_gone(ws, gone)
        for m in members:
            dest = inside(ws, m.name)
            if dest is None:
                raise Fault("a file was sent with a name that leaves the workspace: " + m.name)
            # Before anything is looked at through it: no folder on the way is a link.
            real_parents(ws, dest)
            if m.issym():
                if not whole and os.path.islink(dest) and os.readlink(dest) == m.linkname:
                    continue
                clear_way(ws, dest)
                os.symlink(m.linkname, dest)
                continue
            mode = m.mode & 0o777
            if not whole and same_file(tf, m, dest, mode):
                continue
            clear_way(ws, dest)
            src = tf.extractfile(m)
            with open(dest, "xb") as out:
                shutil.copyfileobj(src, out)
            os.chmod(dest, mode)
        disk = Disk(ws)
        for e in entries:
            if not disk.has(e):
                raise Fault("the machine's copy of %s is not what was sent, even after the files were put in place" % entry_path(e))
        write_json(placed, sorted(names))
        if whole:
            os.remove(legacy)
    finally:
        if tf is not None:
            tf.close()
        if plain is not None:
            remove_quietly(plain)
        # This send's parts go on every end, a fault included.
        remove_parts(job, spec)
        remove_parts(job, job.get("manifest"))


def apply_incoming(job):
    """Replace the machine's copy of the workspace with what was sent, by content and never by time. A sent file that the
    machine already has with the same bytes and the same mode is left alone, its time too. Any other is written, and its time is the
    machine's clock at that moment (never the time it had where it was sent from), so that a tool that goes by time sees every change
    of bytes as later than whatever was built before, and nothing that did not change. A link is left when it points where the sent one
    points, else replaced. Files that are no longer sent are removed, and what the sender never sent (the build's own folders) is left
    alone. The times in the archive are not used.

    This holds only when the last placement on the copy was by content. The list of placed names is `placed.json`, which this runner
    writes and an older one does not know; an older runner writes `manifest.json` instead. When that file is there the placement is
    whole: see below.

    A sent file that is not on the machine is a Fault, never a run on the copy the last check left. `incoming` of null means that
    an earlier job already put the files in place, and that is allowed."""
    kd = key_dir(job)
    ws = os.path.join(kd, "ws")
    os.makedirs(ws, exist_ok=True)
    tar_path = job.get("incoming")
    if not tar_path:
        return
    if not os.path.exists(tar_path):
        raise Fault("the sent workspace is not at " + tar_path)
    placed = os.path.join(kd, "placed.json")
    legacy = os.path.join(kd, "manifest.json")
    old = names_in(placed)
    # `manifest.json` is what an older runner wrote. When it is there, an older runner put files in place
    # here, before this one or since, with the times of the machine they came from, so nothing in the copy can be judged by its
    # content: this placement is whole (every sent file and link is written and gets the machine's clock). The names the older runner
    # knew join the ones this runner knows. The file goes last, so that a placement cut short leaves it for the next one.
    whole = os.path.lexists(legacy)
    if whole:
        old |= names_in(legacy)
    try:
        tf = tarfile.open(tar_path)
    except (OSError, tarfile.TarError) as e:
        raise Fault("the sent workspace cannot be read: %s" % e)
    with tf:
        members = [m for m in tf.getmembers() if m.isfile() or m.issym()]
        names = set(m.name for m in members)
        # Written before anything is put in place: a run that is cut short leaves files the next one still knows to remove.
        write_json(placed, sorted(old | names))
        for gone in old - names:
            remove_gone(ws, gone)
        for m in members:
            dest = inside(ws, m.name)
            if dest is None:
                continue
            if m.issym():
                if not whole and os.path.islink(dest) and os.readlink(dest) == m.linkname:
                    continue
                clear_way(ws, dest)
                os.symlink(m.linkname, dest)
                continue
            mode = m.mode & 0o777
            if not whole and same_file(tf, m, dest, mode):
                continue
            clear_way(ws, dest)
            src = tf.extractfile(m)
            with open(dest, "wb") as out:
                shutil.copyfileobj(src, out)
            os.chmod(dest, mode)
    write_json(placed, sorted(names))
    os.remove(tar_path)
    if whole:
        os.remove(legacy)


def apply_moves_and_links(job):
    """Put each extra file that was just sent where it lives, and make its absolute path on the sender's machine resolve
    to that copy when nothing is at that path."""
    for move in job.get("moves", []):
        os.makedirs(os.path.dirname(move["to"]), exist_ok=True)
        if not os.path.exists(move["from"]):
            raise Fault("the sent file is not at " + move["from"])
        os.replace(move["from"], move["to"])
    base = os.environ.get("NK_RUNNER_FS_ROOT", "")
    for link in job.get("links", []):
        path = base + link["path"]
        if os.path.lexists(path):
            if not os.path.islink(path) or os.readlink(path) == link["copy"]:
                continue
            if not os.readlink(path).startswith(os.path.join(job["root"], "files")):
                continue
        os.makedirs(os.path.dirname(path), exist_ok=True)
        make_link(path, link["copy"])


def make_link(path, target):
    """A link at `path` to `target`, made beside it and renamed over what is there: the links at this machine's absolute paths
    are shared by every slot, so a command in another slot must never find the path missing, and two jobs that make the same link at the
    same moment must both succeed."""
    beside = "%s.nk-%d" % (path, os.getpid())
    try:
        os.remove(beside)
    except OSError:
        pass
    os.symlink(target, beside)
    os.replace(beside, path)


def prepare(job):
    try:
        if job.get("manifest"):
            apply_sent(job)
        else:
            apply_incoming(job)
        apply_moves_and_links(job)
        if job.get("incoming") or job.get("manifest"):
            remove_left_behind(job)
        if job.get("sweep_holding"):
            sweep_holding(job)
    except OSError as e:
        raise Fault("the sent files could not be put in place: %s" % e)


def remove_left_behind(job):
    """Once this job's own archive is in place: any other archive of this repository and any holding file of an extra file that an
    earlier visit uploaded and never put in place is removed, so that nothing later can be taken for what a visit sent."""
    root = job["root"]
    own = set()
    for spec in (job.get("incoming"), job.get("manifest")):
        if isinstance(spec, dict):
            own |= set(os.path.basename(part) for part in spec["parts"])
        elif spec:
            own.add(os.path.basename(spec))
    # A job in a slot removes only what is its own: other archives of its own slot's name. Never an `in-*` holding file: those
    # belong to whoever holds the machine's lock (a check that is getting the machine ready), and a slot's job does not hold it. Never
    # another slot's archive or the old way's: their names do not start with this key and a dot.
    holding = not job.get("slot")
    for name in os.listdir(root):
        # An archive of this key that an earlier visit sent and nothing used (a whole tar of the old way, or the parts of a visit that sends in parts
        # that was cancelled or faulted between the upload and the placement), and the parts of an earlier manifest.
        sent_before = name.endswith(".incoming.tar") or ".incoming.tar.gz.part-" in name or ".manifest.gz.part-" in name
        stale_tar = name.startswith(job["key"] + ".") and sent_before and name not in own
        if (stale_tar or (holding and name.startswith("in-"))) and os.path.isfile(os.path.join(root, name)):
            try:
                os.remove(os.path.join(root, name))
            except OSError:
                pass


def sweep_holding(job):
    """A holding file (`in-*`) that is over an hour old is one that a visit uploaded and never put in place (it faulted, or nk was
    killed). Only a job that is run while the machine's lock is held asks for this: nobody else may be using a holding name."""
    root = job["root"]
    for name in os.listdir(root):
        path = os.path.join(root, name)
        try:
            if name.startswith("in-") and os.path.isfile(path) and time.time() - os.path.getmtime(path) > 3600:
                os.remove(path)
        except OSError:
            pass


def environment(job, check):
    env = dict(os.environ)
    env.update(job.get("env", {}))
    if check:
        env["NK_CHECK"] = "1"
    return env


def end_group(pid):
    for target in (lambda: os.killpg(pid, signal.SIGKILL), lambda: os.kill(pid, signal.SIGKILL)):
        try:
            target()
        except OSError:
            pass


def read_result(jd):
    try:
        with open(os.path.join(jd, "result.json")) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def wait_result(jd, seconds):
    """The result file once it is there, or None after `seconds`."""
    stop = time.time() + seconds
    while True:
        found = read_result(jd)
        if found is not None:
            return found
        if time.time() >= stop:
            return None
        time.sleep(0.05)


def tidy_old_jobs(kd):
    jobs = os.path.join(kd, "jobs")
    try:
        names = os.listdir(jobs)
    except OSError:
        return
    for name in names:
        path = os.path.join(jobs, name)
        try:
            if time.time() - os.path.getmtime(path) > 86400:
                shutil.rmtree(path)
        except OSError:
            pass


def ended(jd):
    return os.path.exists(os.path.join(jd, "ended"))


def supervisor_gone(jd):
    """A fault (as a result without a nonce) when nothing will ever write this job's result: it was only ended, or its supervisor is
    dead, or none was ever started (job.json is more than 10 s old and there is no sup.json)."""
    found = read_result(jd)
    if found is not None:
        return found
    jid = os.path.basename(jd)
    try:
        made = os.path.getmtime(os.path.join(jd, "job.json"))
    except OSError:
        return {"id": jid, "nonce": None, "fault": "the job was ended before it started"}
    try:
        with open(os.path.join(jd, "sup.json")) as f:
            pid = json.load(f)["pid"]
    except (OSError, ValueError, KeyError):
        if time.time() - made > 10:
            return {"id": jid, "nonce": None, "fault": "no supervisor was started for the job"}
        return None
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return read_result(jd) or {"id": jid, "nonce": None, "fault": "the supervisor of the job is gone"}
    except OSError:
        pass
    return None


def pending_line(jd):
    """`NK-PENDING`, and how long the command has run (in seconds, by the machine's own clock) once it has begun."""
    try:
        with open(os.path.join(jd, "pid.json")) as f:
            return "NK-PENDING %.1f" % max(0.0, time.time() - float(json.load(f)["started"]))
    except (OSError, ValueError, KeyError):
        return "NK-PENDING"


def answer(jd, seconds):
    found = wait_result(jd, min(float(seconds), WAIT_AT_MOST))
    if found is None:
        found = supervisor_gone(jd)
    say("NK-RESULT " + json.dumps(found) if found is not None else pending_line(jd))


# ------------------------------------------------------------------------------------------------ the calls nk makes


def command_start():
    job = json.loads(sys.stdin.read())
    nonce = job.pop("nonce")
    kd = key_dir(job)
    jd = os.path.join(kd, "jobs", job["id"])
    jobs = os.path.join(kd, "jobs")
    os.makedirs(jobs, exist_ok=True)
    # The folder appears whole: written beside, then renamed into place, so that "the folder is there" always means "the job is
    # there". A folder that `end` made (it holds only its mark) is not empty, so the rename does not replace it.
    beside = os.path.join(jobs, ".new-%s-%d" % (job["id"], os.getpid()))
    made = False
    try:
        os.mkdir(beside)
        write_json(os.path.join(beside, "job.json"), job)
        try:
            os.rename(beside, jd)
            made = True
        except OSError:
            made = False
    finally:
        if not made:
            shutil.rmtree(beside, ignore_errors=True)
    if made:
        tidy_old_jobs(kd)
        try:
            supervisor = subprocess.Popen(
                [sys.executable, os.path.abspath(__file__), "supervise", jd],
                stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                start_new_session=True, close_fds=True,
            )
            supervisor.stdin.write((nonce + "\n").encode())
            supervisor.stdin.close()
        except OSError as e:
            write_json(os.path.join(jd, "result.json"), {"id": job["id"], "nonce": nonce, "fault": "the supervisor could not be started: %s" % e})
    elif not os.path.exists(os.path.join(jd, "job.json")):
        # Asked after `end` came first (its mark is there and no job was ever given): the answer is that the job was ended, so that
        # the command never runs.
        write_json(os.path.join(jd, "result.json"), {"id": job["id"], "nonce": nonce, "fault": "the job was ended before it started"})
    answer(jd, job.get("wait", WAIT_AT_MOST))


def command_result(jd, seconds):
    if not os.path.isdir(jd):
        say("NK-NONE")
        return
    answer(jd, seconds)


def command_end(jd):
    os.makedirs(jd, exist_ok=True)
    with open(os.path.join(jd, "ended"), "w"):
        pass
    try:
        with open(os.path.join(jd, "pid.json")) as f:
            end_group(json.load(f)["pid"])
    except (OSError, ValueError, KeyError):
        pass
    say("NK-ENDED")


# ------------------------------------------------------------------------------------------------ the supervisor


def run_one(jd, job, text, check, limit):
    """Runs `text` with bash in the workspace, for at most `limit` seconds. Returns (exit code, timed out, seconds, tail).
    A command that the machine ended with a signal, short of its limit, is a Fault (and so is one that cannot be started)."""
    ws = os.path.join(key_dir(job), "ws")
    out_path = os.path.join(jd, "out.log")
    try:
        with open(out_path, "wb") as out:
            proc = subprocess.Popen(
                ["bash", "-o", "pipefail", "-c", text],
                cwd=ws, env=environment(job, check), stdin=subprocess.DEVNULL,
                stdout=out, stderr=subprocess.STDOUT, start_new_session=True,
            )
            began = time.time()
            write_json(os.path.join(jd, "pid.json"), {"pid": proc.pid, "started": began})
            # An `end` that came while the command was being started: the mark is there, so it is ended now.
            if ended(jd):
                end_group(proc.pid)
            timed_out = False
            try:
                code = proc.wait(timeout=max(limit, 0.01))
            except subprocess.TimeoutExpired:
                timed_out = True
                end_group(proc.pid)
                code = proc.wait()
            end_group(proc.pid)
    except OSError as e:
        raise Fault("could not start bash: %s" % e)
    if code < 0 and not timed_out:
        raise Fault("the command was ended by signal %d on the machine, short of its limit" % -code)
    return (None if code < 0 else code), timed_out, round(time.time() - began, 3), tail_of(out_path)


def supervise_ask(jd, job):
    """What of the manifest this machine's copy of the workspace lacks or has different, by what is really on its disk. `missing` is the
    positions in the manifest's list; `all` (no list) when the copy has none of it, an older runner's placement is there (its times cannot
    be believed) or more than ASK_LIST_MAX are missing."""
    kd = key_dir(job)
    ws = os.path.join(kd, "ws")
    os.makedirs(ws, exist_ok=True)
    try:
        entries = load_manifest(job)
    except Fault:
        # The run that would have used these parts will not be sent: they go now.
        remove_parts(job, job.get("manifest"))
        raise
    if os.path.lexists(os.path.join(kd, "manifest.json")):
        return {"total": len(entries), "have": 0, "all": True}
    disk = Disk(ws)
    missing = [i for i, e in enumerate(entries) if not disk.has(e)]
    body = {"total": len(entries), "have": len(entries) - len(missing)}
    if body["have"] == 0 or len(missing) > ASK_LIST_MAX:
        body["all"] = True
    else:
        body["missing"] = missing
    return body


def supervise_run(jd, job):
    code, timed_out, seconds, tail = run_one(jd, job, job["command"], True, job["timeout_secs"])
    return {"exit_code": code, "seconds": seconds, "timed_out": timed_out, "tail": tail}


def supervise_setup(jd, job):
    deadline = time.time() + job["timeout_secs"]
    for text in job["commands"]:
        left = deadline - time.time()
        if left <= 0:
            return {"ok": False, "command": text, "exit_code": None, "tail": "the setup ran over its limit before this command started"}
        code, timed_out, _, tail = run_one(jd, job, text, False, left)
        if timed_out or code != 0:
            return {"ok": False, "command": text, "exit_code": None if timed_out else code, "tail": tail}
    return {"ok": True}


def lock_copy(jd, job):
    path = os.path.join(key_dir(job), "ws.lock")
    os.makedirs(key_dir(job), exist_ok=True)
    held = open(path, "w")
    stop = time.time() + job.get("lock_wait", job.get("wait", WAIT_AT_MOST) + 60)
    while True:
        try:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return held
        except OSError:
            pass
        if ended(jd):
            raise Fault("the job was ended before it started")
        if time.time() >= stop:
            raise Fault("the machine's copy of the workspace is busy (another job holds it)")
        time.sleep(0.1)


def command_supervise(jd):
    nonce = sys.stdin.readline().strip()
    write_json(os.path.join(jd, "sup.json"), {"pid": os.getpid()})
    with open(os.path.join(jd, "job.json")) as f:
        job = json.load(f)

    def finish(body):
        body.update({"id": job["id"], "nonce": nonce})
        write_json(os.path.join(jd, "result.json"), body)

    try:
        if ended(jd):
            raise Fault("the job was ended before it started")
        # The machine's copy of the workspace is one job's at a time, from before the files are put in place until its command has
        # ended (the lock goes when this process does). A job that cannot have it in time is a fault, not a second writer.
        held = lock_copy(jd, job)
        if ended(jd):
            raise Fault("the job was ended before it started")
        if job.get("kind") == "ask":
            body = supervise_ask(jd, job)
        else:
            prepare(job)
            if ended(jd):
                raise Fault("the job was ended before it started")
            body = supervise_setup(jd, job) if job.get("kind") == "setup" else supervise_run(jd, job)
    except Fault as e:
        body = {"fault": str(e)}
    except Exception as e:  # nothing the machine does may leave a job without a result
        body = {"fault": "the runner failed: %s" % e}
    finish(body)


def main(argv):
    if len(argv) >= 2 and argv[1] == "start":
        command_start()
    elif len(argv) >= 3 and argv[1] == "supervise":
        command_supervise(argv[2])
    elif len(argv) >= 4 and argv[1] == "result":
        command_result(argv[2], argv[3])
    elif len(argv) >= 3 and argv[1] == "end":
        command_end(argv[2])
    else:
        sys.stderr.write("usage: nk-runner.py start | result DIR SECS | end DIR\n")
        sys.exit(2)


if __name__ == "__main__":
    main(sys.argv)
