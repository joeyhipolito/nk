#!/usr/bin/env python3
"""A stand-in for the `colab` tool, for tests. It never reaches a network and spends nothing. It behaves as the real tool was
measured to behave on 5 Dec 2026.

"The machine" is a folder (@@DIR@@/machines/<name>). The stand-in understands what nk-remote calls:
  sessions, new -s NAME [--high-mem], usage, upload -s NAME LOCAL REMOTE, exec -s NAME -f FILE [--timeout SECS], stop -s NAME.
`ssh` in any form is refused: exit 255 and the 403 line the real tool gives.
`upload` copies a file and, like the real tool, does not make a missing folder (exit 1 and the `Upload failed: 500` line).
`exec` hands the Python file to the KERNEL as one cell and waits for what it printed: the kernel is one process that keeps running between
calls (it is started by `testing::write_stand_in`, not by any call, and it ends by itself when its folder is removed), runs ONE CELL AT A
TIME in the order they were asked, with a small environment of the "machine's" own (nothing of the caller's), and its output is passed
through with exit 0 whether the file raised or not. A cell whose caller is ended (or lost) still runs to its end, and the next cell
waits behind it, as on the real machine, where nothing nk starts is a child of a call nk can end.

Every call is written to @@DIR@@/calls.log, one JSON line {"sub": "exec-start", "args": [...]}; `sub` is the command, and for `exec`
`exec-<kind>`, where the kind is what the file says on its second line (`# nk-cell: <kind>`). The names of the variables the stand-in
itself was started with go to @@DIR@@/env-<sub>. What each cell ran for goes to @@DIR@@/cells.log, one JSON line each. When each call began and ended (a call that was ended by a signal
has no end) goes to @@DIR@@/calls-time.log, one JSON line {"sub", "start", "end"} each (seconds since the epoch).

A file in @@DIR@@ makes a call misbehave (`<name>` is the command or the `sub`); a file that holds the word `once` is used once:
  hang-<name>   the call sleeps for an hour before it does anything (its process id is written to hung.pid)
  fail-<name>   the call prints an error (with an account name in it) and exits 1
  lose-<name>   for `exec`: the cell is started, then the call is lost (it ends with exit 1 and prints nothing) while the cell runs on
  busy          the next `exec` holds the kernel for as many seconds as the file says before its cell starts (a cell that was there)
  fail-upload-nth     holds a number N: the Nth `upload` call (counting from the first one ever heard) fails, once
  hang-after-<name>   for `exec`: the cell is started, then the call sleeps for an hour (it is ended at its limit; the cell runs on)
  slow-upload-once    holds a number of seconds: the next `upload` sleeps that long before it copies, once
  upload-copies-nothing  `upload` says it uploaded and copies nothing
  upload-copies-nothing-for  holds a text: an `upload` whose destination holds it says it uploaded and copies nothing
  fail-upload-for     holds `TEXT TIMES`: an `upload` whose destination holds TEXT fails, TIMES times in all
  slow-upload-each    holds a number of seconds: every `upload` sleeps that long before it copies
  hold-after-upload   holds `TEXT SECONDS`: once, an `upload` whose destination holds TEXT is copied and then held for SECONDS
  A switch file (`hang-`, `fail-`, `lose-`, `hang-after-`) that holds `SKIP TIMES` lets the first SKIP calls through, then acts TIMES times.
  What each copied upload carried goes to @@DIR@@/uploads.log, one JSON line {"remote", "bytes"} each.
The runner file each cell was told to run goes to @@DIR@@/cell-runners.log, one JSON line {"kind", "runner"} each.
"""
import atexit
import json
import os
import shutil
import subprocess
import sys
import time

D = "@@DIR@@"
args = sys.argv[1:]
cmd = args[0] if args else ""


def kernel():
    """The kernel: runs the queued cells one at a time until its folder is gone. Started once, detached from everything."""
    if os.fork() != 0:
        for _ in range(400):
            if os.path.exists(D + "/kernel.ready"):
                sys.exit(0)
            time.sleep(0.025)
        sys.exit(1)
    os.setsid()
    if os.fork() != 0:
        os._exit(0)
    null = os.open(os.devnull, os.O_RDWR)
    for fd in (0, 1, 2):
        os.dup2(null, fd)
    os.makedirs(D + "/queue", exist_ok=True)
    with open(D + "/kernel.ready", "w") as f:
        f.write(str(os.getpid()))
    quiet = time.time()
    while os.path.isdir(D) and time.time() - quiet < 600:
        waiting = sorted(n for n in os.listdir(D + "/queue") if n.endswith(".req"))
        if not waiting:
            time.sleep(0.02)
            continue
        quiet = time.time()
        stem = waiting[0][:-4]
        try:
            with open(D + "/queue/" + waiting[0]) as f:
                req = json.load(f)
        except (OSError, ValueError):
            time.sleep(0.02)
            continue
        if os.path.exists(D + "/busy"):
            try:
                with open(D + "/busy") as f:
                    seconds = float(f.read().strip() or "1")
                os.remove(D + "/busy")
                time.sleep(seconds)
            except (OSError, ValueError):
                pass
        try:
            # Which runner file the cell is told to run (the cell holds its data as base64), for the tests that look at it.
            import base64
            import re
            with open(req["cell"]) as f:
                found = re.search(r"b64decode\(\"([^\"]*)\"\)", f.read())
            if found:
                said = json.loads(base64.b64decode(found.group(1)).decode()).get("runner")
                with open(D + "/cell-runners.log", "a") as f:
                    f.write(json.dumps({"kind": req["kind"], "runner": said}) + "\n")
        except Exception:
            pass
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": D + "/machines/" + req["machine"],
            "MACHINE_OWN": "yes",
            "NK_RUNNER_FS_ROOT": D + "/fs",
        }
        with open(D + "/queue/" + stem + ".out", "wb") as out, open(D + "/queue/" + stem + ".err", "wb") as err:
            subprocess.run([sys.executable, "-c", WRAP, req["cell"], D + "/cells.log", req["kind"]], env=env, cwd="/", stdout=out, stderr=err, stdin=subprocess.DEVNULL)
        os.rename(D + "/queue/" + waiting[0], D + "/queue/" + stem + ".done")
    os._exit(0)


WRAP = (
    "import json,subprocess,sys,time\n"
    "t=time.time()\n"
    "r=subprocess.run([sys.executable,sys.argv[1]])\n"
    "open(sys.argv[2],'a').write(json.dumps({'kind':sys.argv[3],'seconds':round(time.time()-t,3)})+'\\n')\n"
    "sys.exit(r.returncode)\n"
)


if cmd == "__kernel":
    kernel()
    sys.exit(0)


def option(name, default=None):
    if name in args:
        i = args.index(name)
        if i + 1 < len(args):
            return args[i + 1]
    return default


def cell_kind(path):
    try:
        with open(path) as f:
            for line in f.read().splitlines()[:3]:
                if line.startswith("# nk-cell:"):
                    return line.split(":", 1)[1].strip()
    except OSError:
        pass
    return "unknown"


sub = cmd
if cmd == "exec":
    sub = "exec-" + cell_kind(option("-f", ""))

with open(D + "/calls.log", "a") as log:
    log.write(json.dumps({"sub": sub, "args": args}) + "\n")

# When each call began and ended. A call that is ended by a signal
# writes no end, as the real tool would not.
_began = time.time()


def _record_end():
    try:
        with open(D + "/calls-time.log", "a") as f:
            f.write(json.dumps({"sub": sub, "start": _began, "end": time.time()}) + "\n")
    except OSError:
        pass


atexit.register(_record_end)
with open(D + "/env-" + sub, "w") as f:
    f.write("\n".join(sorted(os.environ)) + "\n")


def switch(prefix, name):
    """Whether the file `<prefix><name>` is there and says now. A file that says `once` is used up by its first call; one that says two
    numbers `SKIP TIMES` lets the first SKIP calls through and then says yes TIMES times (a fault that must land on the second
    `exec-start` of a visit, the first being the ask); any other file says yes for good."""
    path = D + "/" + prefix + name
    if not os.path.exists(path):
        return False
    try:
        with open(path) as f:
            parts = f.read().split()
    except OSError:
        parts = []
    skip, times = 0, None
    if parts == ["once"]:
        times = 1
    elif len(parts) == 2 and all(p.isdigit() for p in parts):
        skip, times = int(parts[0]), int(parts[1])
    if times is None:
        return True
    try:
        if skip > 0:
            with open(path, "w") as f:
                f.write("%d %d" % (skip - 1, times))
            return False
        if times <= 1:
            os.remove(path)
        else:
            with open(path, "w") as f:
                f.write("0 %d" % (times - 1))
    except OSError:
        pass
    return True


if cmd == "ssh":
    sys.stderr.write("[colab] Forbidden (HTTP 403): the server refused this request; the runtime-proxy token may lack permission for this action.\n")
    sys.exit(255)

for name in dict.fromkeys((cmd, sub)):
    if switch("hang-", name):
        with open(D + "/hung.pid", "a") as f:
            f.write("%d\n" % os.getpid())
        time.sleep(3600)
    if switch("fail-", name):
        sys.stderr.write("[colab] request failed for tester@example.com: injected failure\n")
        sys.exit(1)

machines = D + "/machines"
os.makedirs(machines, exist_ok=True)


def endpoints():
    found = {}
    for name in sorted(os.listdir(machines)):
        with open(machines + "/" + name + "/endpoint") as f:
            found[name] = f.read().strip()
    return found


def need_machine():
    name = option("-s")
    if name not in endpoints():
        sys.stderr.write("[colab] session '%s' not found.\n" % name)
        sys.exit(2)
    return name


if cmd == "sessions":
    found = endpoints()
    if not found:
        print("[colab] No active sessions found on server.")
    for name, endpoint in found.items():
        print("[%s] %s | Hardware: CPU | Shape: High-RAM | Variant: DEFAULT" % (name, endpoint))
elif cmd == "new":
    name = option("-s")
    counter = 0
    try:
        with open(D + "/counter") as f:
            counter = int(f.read())
    except (OSError, ValueError):
        pass
    counter += 1
    with open(D + "/counter", "w") as f:
        f.write(str(counter))
    os.makedirs(machines + "/" + name)
    with open(machines + "/" + name + "/endpoint", "w") as f:
        f.write("ep-%d" % counter)
    if "--high-mem" in args:
        open(machines + "/" + name + "/high_mem", "w").close()
    print("[colab] Creating session '%s'...\n[colab] Session READY." % name)
elif cmd == "usage":
    balance = "100.0"
    try:
        with open(D + "/balance") as f:
            balance = f.read().strip()
    except OSError:
        pass
    print("Current balance: %s compute units\nUsage rate: 0.26/hr\nActive assignments: 1\nAccount: tester@example.com" % balance)
elif cmd == "stop":
    name = option("-s")
    if name in endpoints():
        shutil.rmtree(machines + "/" + name)
    print("[colab] Session terminated.")
elif cmd == "upload":
    need_machine()
    if os.path.exists(D + "/fail-upload-nth"):
        with open(D + "/fail-upload-nth") as f:
            nth = int(f.read().strip())
        with open(D + "/calls.log") as f:
            heard = sum(1 for line in f if json.loads(line)["sub"] == "upload")
        if heard == nth:
            print("[colab] Upload failed: 500 Server Error: Internal Server Error for url: http://stand-in/upload")
            sys.exit(1)
    positional = [a for i, a in enumerate(args[1:], 1) if a != "-s" and args[i - 1] != "-s"]
    local, remote = positional[0], positional[1]
    if os.path.exists(D + "/fail-upload-for"):
        # `TEXT TIMES`: an upload whose destination holds TEXT fails, TIMES times (a part that fails again and again).
        with open(D + "/fail-upload-for") as f:
            text, times = f.read().split()
        if text in remote and int(times) > 0:
            with open(D + "/fail-upload-for", "w") as f:
                f.write("%s %d" % (text, int(times) - 1))
            print("[colab] Upload failed: 500 Server Error: Internal Server Error for url: http://stand-in/upload")
            sys.exit(1)
    if os.path.exists(D + "/slow-upload-each"):
        # Every upload holds the tool for as many seconds as the file says (a slow link: two checks' parts then take turns).
        try:
            with open(D + "/slow-upload-each") as f:
                time.sleep(float(f.read().strip() or "0.1"))
        except (OSError, ValueError):
            pass
    if not os.path.isdir(os.path.dirname(remote)):
        print("[colab] Upload failed: 500 Server Error: Internal Server Error for url: http://stand-in/upload")
        sys.exit(1)
    if os.path.exists(D + "/slow-upload-once"):
        # Holds the tool for as many seconds as the file says, once (a long upload, as the real tool made on 5 Dec).
        try:
            with open(D + "/slow-upload-once") as f:
                seconds = float(f.read().strip() or "1")
            os.remove(D + "/slow-upload-once")
            time.sleep(seconds)
        except (OSError, ValueError):
            pass
    skip = os.path.exists(D + "/upload-copies-nothing")
    if os.path.exists(D + "/upload-copies-nothing-for"):
        with open(D + "/upload-copies-nothing-for") as f:
            skip = skip or f.read().strip() in remote
    if not skip:
        shutil.copyfile(local, remote)
        # What each upload carried, for the tests that say how much went over the wire.
        with open(D + "/uploads.log", "a") as f:
            f.write(json.dumps({"remote": remote, "bytes": os.path.getsize(remote)}) + "\n")
        if os.path.exists(D + "/hold-after-upload"):
            # `TEXT SECONDS`, once: an upload whose destination holds TEXT is copied, and then the call is held for SECONDS before it
            # returns (a test cancels the check in that moment: the file is there, and nothing has been told to place it).
            with open(D + "/hold-after-upload") as f:
                text, seconds = f.read().split()
            if text in remote:
                os.remove(D + "/hold-after-upload")
                time.sleep(float(seconds))
    print("[colab] Uploaded '%s' to '%s'" % (local, remote))
elif cmd == "exec":
    name = need_machine()
    cell = option("-f")
    # Handed to the kernel (which runs it whether or not this call is still there to hear it), then waited for.
    if not os.path.exists(D + "/kernel.ready"):
        sys.stderr.write("[colab] the stand-in kernel is not running\n")
        sys.exit(1)
    with open(D + "/cell-mode-" + sub, "w") as f:
        f.write("%o" % (os.stat(cell).st_mode & 0o777))
    stem = "%020d-%d" % (time.time_ns(), os.getpid())
    request = D + "/queue/" + stem + ".req"
    # The file is copied now, when the call is made: nk removes its own as soon as the call returns, and a cell that was sent still runs.
    shutil.copyfile(cell, D + "/queue/" + stem + ".cell.py")
    with open(request + ".tmp", "w") as f:
        json.dump({"cell": D + "/queue/" + stem + ".cell.py", "machine": name, "kind": sub[len("exec-"):]}, f)
    os.rename(request + ".tmp", request)
    if switch("lose-", sub):
        time.sleep(0.4)
        sys.exit(1)
    if switch("hang-after-", sub):
        with open(D + "/hung.pid", "a") as f:
            f.write("%d\n" % os.getpid())
        time.sleep(3600)
    while not os.path.exists(D + "/queue/" + stem + ".done"):
        time.sleep(0.02)
    with open(D + "/queue/" + stem + ".out", "rb") as f:
        sys.stdout.buffer.write(f.read())
    with open(D + "/queue/" + stem + ".err", "rb") as f:
        sys.stderr.buffer.write(f.read())
    sys.stdout.flush()
    sys.exit(0)
else:
    sys.stderr.write("[colab] unknown command %s\n" % cmd)
    sys.exit(2)
