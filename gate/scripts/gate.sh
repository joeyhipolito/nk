#!/usr/bin/env bash
# nk gate: shared logic. Run as `bash gate.sh <check|off|tally> ...`; stop.sh sources it.

# The project is the git repo of the current folder (nearest ancestor with a
# .git), else the current folder itself. A repo at $HOME never counts: the
# folder itself is the project then. $1 = current folder (the hook passes
# its JSON cwd; a command passes nothing and gets $PWD). No environment
# variable is read, so a command and the hook agree inside one repo.
gate_project() {
  python3 -c '
import os, sys
d = os.path.realpath(sys.argv[1])
home = os.path.realpath(os.path.expanduser("~"))
p = d
while True:
    if os.path.exists(os.path.join(p, ".git")):
        print(d if p == home else p); break
    q = os.path.dirname(p)
    if q == p:
        print(d); break
    p = q' "${1:-$PWD}"
}

gate_dir() { # $1 = absolute project path
  local base="${NK_GATE_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/nk-gate}" h
  h=$(python3 -c 'import hashlib,sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest()[:16])' "$1") || return 1
  printf '%s/%s\n' "$base" "$h"
}

gate_tally() { # dir session event
  mkdir -p "$1" && printf '%s\t%s\t%s\n' "$(date +%s)" "$2" "$3" >> "$1/tally.tsv"
}

# gate_tmp: makes this run's private temp folder (mktemp -d, mode 0700) and
# puts its path in GATE_TMP. Every temp file of the run lives inside it, made
# with mktemp, so no file is ever opened by a predictable name; the caller
# removes the whole folder with gate_tmp_rm.
GATE_TMP=""
gate_tmp() {
  GATE_TMP=$(mktemp -d "${TMPDIR:-/tmp}/nk-gate.XXXXXX") || { GATE_TMP=""; return 1; }
}
gate_tmp_rm() { [ -z "$GATE_TMP" ] || rm -rf -- "$GATE_TMP"; GATE_TMP=""; }

# gate_testing: true only when the tests asked for it (tests/run.sh sets
# NK_GATE_TESTING=1). The hold switches below are ignored otherwise.
gate_testing() { [ "${NK_GATE_TESTING:-}" = 1 ]; }

# gate_run <project> <seconds> <command> <outfile>: runs the check in its own
# process group, output to outfile; returns its exit code (124 on timeout).
# Needs GATE_TMP (gate_tmp). A real timeout is recorded by the runner itself
# (it writes into a marker made with mktemp in GATE_TMP, read into
# GATE_TIMED_OUT=1), so a check that exits 124 on its own is a plain failure.
# It runs python in the background and waits, so a caller's trap fires at once;
# GATE_PID is that python, and TERM/HUP to it kills the check's whole group.
# NK_GATE_TESTING_HOLD_SPAWN and NK_GATE_TESTING_HOLD_RECORD are for tests only
# and count only with NK_GATE_TESTING=1: each makes a new marker file with
# mktemp inside GATE_TMP, prints "nk gate hold: <path>" to stderr, and pauses
# 5 s inside one of the two windows a signal must not slip through (after the
# runner starts but before GATE_PID is set; after the check starts but before
# the runner has recorded it). The value of a switch is never used as a path.
GATE_PID=""
GATE_TIMED_OUT=0
gate_run() {
  GATE_TIMED_OUT=0
  local mark runner h hold_record=""
  mark=$(mktemp "$GATE_TMP/timeout.XXXXXX") || return 1
  if gate_testing && [ -n "${NK_GATE_TESTING_HOLD_RECORD:-}" ]; then hold_record=1; fi
  python3 - "$@" "$mark" "$GATE_TMP" "$hold_record" <<'PY' &
import os, signal, subprocess, sys, tempfile, time
project, secs, cmd, out, mark, tmp, hold = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4], sys.argv[5], sys.argv[6], sys.argv[7]
child = None
SIGS = {signal.SIGTERM, signal.SIGHUP}
def on_term(signum, frame):
    if child is not None:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        try:
            child.wait(timeout=3)
        except Exception:
            pass
    os._exit(143)
signal.signal(signal.SIGTERM, on_term)
signal.signal(signal.SIGHUP, on_term)
# Block TERM/HUP until the child is recorded, so an early signal is held
# and then kills the group; the child itself starts with them unblocked.
signal.pthread_sigmask(signal.SIG_BLOCK, SIGS)
try:
    with open(out, "wb") as f:
        try:
            p = subprocess.Popen(["bash", "-c", cmd], cwd=project, stdin=subprocess.DEVNULL,
                                 stdout=f, stderr=subprocess.STDOUT, start_new_session=True,
                                 preexec_fn=lambda: signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGS))
        except OSError as e:  # the project folder went away after the caller looked
            f.write(("nk gate: could not start the check: %s\n" % e.strerror).encode())
            sys.exit(126)
        if hold:
            fd, path = tempfile.mkstemp(prefix="hold.", dir=tmp)
            os.close(fd)
            print("nk gate hold: " + path, file=sys.stderr, flush=True)
            time.sleep(5)
        child = p
        signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGS)
        try:
            rc = p.wait(timeout=secs)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            p.wait()
            f.write(("\nnk gate: timed out after %d s\n" % secs).encode())
            with open(mark, "w") as m:
                m.write("1")
            rc = 124
finally:
    signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGS)
sys.exit(rc if rc >= 0 else 128 - rc)
PY
  runner=$!
  if gate_testing && [ -n "${NK_GATE_TESTING_HOLD_SPAWN:-}" ]; then
    h=$(mktemp "$GATE_TMP/hold.XXXXXX") && echo "nk gate hold: $h" >&2
    sleep 5 & wait $! # waited on, so a trap still fires at once
  fi
  GATE_PID=$runner
  wait "$GATE_PID"; local rc=$?
  [ ! -s "$mark" ] || GATE_TIMED_OUT=1
  rm -f -- "$mark"
  return $rc
}

gate_kill() { # stop the running check (used by the hook's signal trap)
  # jobs -p also finds the runner when the signal came before GATE_PID was set
  local p
  for p in $GATE_PID $(jobs -p 2>/dev/null); do
    kill -TERM "$p" 2>/dev/null
    wait "$p" 2>/dev/null
  done
}

gate_timeout() {
  # whole seconds 1..840 (the hook's own limit is 900); a bad value means 300
  local t="${NK_GATE_TIMEOUT:-300}"
  [[ "$t" =~ ^[0-9]{1,9}$ ]] || t=300
  t=$((10#$t))
  [ "$t" -gt 0 ] || t=300
  [ "$t" -le 840 ] || t=840
  printf '%s\n' "$t"
}

gate_check_limit() { # seconds for the first run in /nk:check, 1..100; NK_GATE_CHECK_LIMIT is for tests
  local l="${NK_GATE_CHECK_LIMIT:-100}"
  [[ "$l" =~ ^[0-9]{1,9}$ ]] || l=100
  l=$((10#$l))
  [ "$l" -ge 1 ] || l=1
  [ "$l" -le 100 ] || l=100
  printf '%s\n' "$l"
}

# gate_command_turn <dir> <session> <transcript>: true when the turn that is
# ending was started by the user's own /nk:check, /nk:tally or /nk:off, read
# from the hook's transcript (the latest user entry that is not a tool result,
# a meta entry or a side chain). Each such entry lets one stop through, once:
# its id is kept in <dir>/passed-<session> (written with mktemp, then renamed),
# so a second stop in that turn runs the check. Nothing the agent runs can
# start a command turn (entries a tool made, such as the Skill tool's, carry
# sourceToolUseID and are skipped); another session's command is in its own transcript.
gate_command_turn() {
  [ -n "$3" ] && [ -f "$3" ] || return 1
  python3 - "$1" "$2" "$3" <<'PY' 2>/dev/null
import hashlib, json, os, re, sys, tempfile
d, sid, path = sys.argv[1:4]
CMD = re.compile(r"<command-name>\s*/?nk:(check|tally|off)\s*</command-name>")
START = re.compile(r"\s*<command-(message|name)>")

def lines_backwards(f, block=65536):
    f.seek(0, os.SEEK_END)
    pos, rest = f.tell(), b""
    while pos > 0:
        n = min(block, pos); pos -= n
        f.seek(pos); buf = f.read(n) + rest
        parts = buf.split(b"\n")
        rest = parts.pop(0)
        for line in reversed(parts):
            yield line
    yield rest

def texts(content):
    if isinstance(content, str):
        return [content], False
    out, tool = [], False
    for b in content if isinstance(content, list) else []:
        if isinstance(b, dict):
            if b.get("type") == "tool_result":
                tool = True
            elif b.get("type") == "text" and isinstance(b.get("text"), str):
                out.append(b["text"])
    return out, tool

def latest_user(f):
    for raw in lines_backwards(f):
        raw = raw.strip()
        if not raw:
            continue
        try:
            e = json.loads(raw)
        except ValueError:
            continue
        if not isinstance(e, dict) or e.get("type") != "user":
            continue
        if e.get("isMeta") or e.get("isSidechain") or "toolUseResult" in e:
            continue
        if e.get("sourceToolUseID") or e.get("sourceToolAssistantUUID"):
            continue  # made by the agent's own tool call (the Skill tool), not typed
        msg = e.get("message") or {}
        ts, tool = texts(msg.get("content") if isinstance(msg, dict) else None)
        if tool:
            continue
        return e, raw, ts
    return None, None, []

with open(path, "rb") as f:
    e, raw, ts = latest_user(f)
if e is None or not any(START.match(t) and CMD.search(t) for t in ts):
    sys.exit(1)
key = str(e.get("uuid") or hashlib.sha256(raw).hexdigest())
mark = os.path.join(d, "passed-" + sid)
try:
    with open(mark) as m:
        if m.read().strip() == key:
            sys.exit(1)  # this command's turn already had its one stop
except OSError:
    pass
fd, tmp = tempfile.mkstemp(prefix=".passed.", dir=d)
try:
    with os.fdopen(fd, "w") as m:
        m.write(key + "\n")
    os.replace(tmp, mark)
except OSError:
    try: os.unlink(tmp)
    except OSError: pass
    sys.exit(1)  # without the record it could pass again: run the check
sys.exit(0)
PY
}

# gate_drop_markers <dir>: removes pass-next-* markers an earlier build left in
# the state folder. They let nothing through any more.
gate_drop_markers() {
  find "$1" -maxdepth 1 -name 'pass-next-*' -type f -exec rm -f -- {} + 2>/dev/null || true
}

gate_enterable() { [ -d "$1" ] && (cd -- "$1") 2>/dev/null; } # $1 = project folder

gate_max() { # refusals before giving up: whole numbers 1 to 99, else 3
  local m="${NK_GATE_MAX:-3}"
  [[ "$m" =~ ^([1-9]|[1-9][0-9])$ ]] || m=3
  printf '%s\n' "$m"
}

gate_main() {
  local sub="${1:-}"; shift || true
  local project dir cmd out rc sid="${CLAUDE_SESSION_ID:-manual}"
  project=$(gate_project) || return 0
  dir=$(gate_dir "$project") || return 0
  case "$sub" in
    check)
      if ! gate_enterable "$project"; then
        echo "nk gate: the project folder is missing."
        return 1
      fi
      if [ $# -eq 0 ]; then
        if [ -s "$dir/check" ]; then cat "$dir/check"; echo
        else echo "nk gate: no check set. Use /nk:check <command>."; fi
        return 0
      fi
      if [ "$*" = "-" ]; then cmd=$(cat); else cmd="$*"; fi
      if [ -z "${cmd//[[:space:]]/}" ]; then
        if [ -s "$dir/check" ]; then cat "$dir/check"; echo
        else echo "nk gate: no check set. Use /nk:check <command>."; fi
        return 0
      fi
      rm -f "$dir"/refusals-*
      mkdir -p "$dir" && printf '%s' "$cmd" > "$dir/check" && printf '%s\n' "$project" > "$dir/project"
      trap 'gate_kill; gate_tmp_rm; exit 1' TERM HUP INT
      gate_tmp && out=$(mktemp "$GATE_TMP/out.XXXXXX") || { gate_tmp_rm; echo "nk gate: stored, but could not make a temp file to run it."; return 1; }
      # Claude Code ends a ! command after 2 minutes, so the first run gets at most 100 s.
      local t l; t=$(gate_timeout); l=$(gate_check_limit); [ "$t" -le "$l" ] || t=$l
      gate_run "$project" "$t" "$cmd" "$out"; rc=$?
      gate_tmp_rm
      trap - TERM HUP INT
      if [ "$GATE_TIMED_OUT" = 1 ]; then
        gate_tally "$dir" "$sid" set_slow
        echo "nk gate: stored. The check took over $t s here, so it was not proven red. The stop hook gives it NK_GATE_TIMEOUT seconds."
      elif [ "$rc" -ne 0 ]; then
        gate_tally "$dir" "$sid" set_red
        echo "nk gate: red first. The check fails now, as it should. The agent cannot stop until it passes."
      else
        gate_tally "$dir" "$sid" set_green
        echo "nk gate: warning. The check already passes, so it proves nothing about the work to come. A check should fail before the work."
      fi ;;
    timeout) gate_timeout ;; # debug: the effective NK_GATE_TIMEOUT
    off)
      rm -f "$dir/check"
      echo "nk gate: off." ;;
    tally)
      python3 - "$dir/tally.tsv" <<'PY'
import sys, time
n = m = g = 0
try:
    for line in open(sys.argv[1]):
        p = line.rstrip("\n").split("\t")
        if len(p) < 3 or not p[0].isdigit() or int(p[0]) < time.time() - 7 * 86400:
            continue
        if p[2] == "stop_pass": n += 1
        elif p[2] == "stop_refused": n += 1; m += 1
        elif p[2] == "gave_up": n += 1; m += 1; g += 1
except OSError:
    pass
def w(k): return "%d time%s" % (k, "" if k == 1 else "s")
print("This week your agent stopped %s. %s the check still failed. The gate gave up %s." % (w(n), w(m), w(g)))
PY
      ;;
    *) echo "usage: gate.sh check [command...] | off | tally" ;;
  esac
  return 0
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  gate_main "$@"
  exit $?
fi
