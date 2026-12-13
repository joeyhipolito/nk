#!/usr/bin/env bash
# nk gate Stop hook. Always exits 0.
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$here/gate.sh"
# If Claude Code cancels the hook, kill the check's whole process group first.
# The run's private temp folder goes on every exit path (the EXIT trap).
trap 'gate_tmp_rm' EXIT
trap 'gate_kill; exit 0' TERM HUP

input=$(cat)
sid=$(python3 -c 'import json,sys
try: print(json.loads(sys.argv[1]).get("session_id") or "unknown")
except Exception: print("unknown")' "$input" 2>/dev/null)
transcript=$(python3 -c 'import json,sys
try: print(json.loads(sys.argv[1]).get("transcript_path") or "")
except Exception: print("")' "$input" 2>/dev/null)
cwd=$(python3 -c 'import json,sys
try: print(json.loads(sys.argv[1]).get("cwd") or "")
except Exception: print("")' "$input" 2>/dev/null)
sid="${sid//[^A-Za-z0-9_.-]/_}"

project=$(gate_project "$cwd") || exit 0
gate_enterable "$project" || exit 0 # a missing project folder: nothing to check, no block
dir=$(gate_dir "$project") || exit 0
gate_drop_markers "$dir"
[ -s "$dir/check" ] || exit 0
# The stop that ends the turn of the user's /nk:check, /nk:tally or /nk:off
# goes through once, without running the check, counting a refusal or writing
# a tally event. The transcript decides, not a file the agent could make.
if gate_command_turn "$dir" "$sid" "$transcript"; then exit 0; fi
cmd=$(cat "$dir/check")
max=$(gate_max)
rfile="$dir/refusals-$sid"
refusals=$(cat "$rfile" 2>/dev/null); [[ "$refusals" =~ ^[0-9]+$ ]] || refusals=0

# A cancel while the folder is being made is held until GATE_TMP is set, so
# the folder it made is still removed.
cancelled=0
trap 'cancelled=1' TERM HUP
gate_tmp || exit 0
trap 'gate_kill; exit 0' TERM HUP
[ "$cancelled" = 0 ] || exit 0
out=$(mktemp "$GATE_TMP/out.XXXXXX") || exit 0
gate_run "$project" "$(gate_timeout)" "$cmd" "$out"; rc=$?

receipt() { # text
  mkdir -p "$dir/receipts" || return 1
  local r n=0
  while :; do # unique name, never overwrites (noclobber)
    r="$dir/receipts/$(date +%s)-$sid-$RANDOM$RANDOM.txt"
    if (set -C; printf 'project: %s\ncheck: %s\ntime: %s\n%s\nrefusals before it: %s\n' \
      "$project" "$cmd" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$1" "$refusals" > "$r") 2>/dev/null; then
      printf '%s\n' "$r"; return 0
    fi
    n=$((n+1)); [ "$n" -lt 20 ] || return 1
  done
}

if [ "$rc" -eq 0 ]; then
  { echo 0 > "$rfile"; } 2>/dev/null || true # a failed reset only means an earlier count stays
  gate_tally "$dir" "$sid" stop_pass
  r=$(receipt passed)
  python3 -c 'import json,sys; print(json.dumps({"systemMessage": "nk gate: the check passed. Receipt: " + sys.argv[1]}))' "$r"
elif [ "$refusals" -lt "$max" ]; then
  if ! { echo $((refusals + 1)) > "$rfile"; } 2>/dev/null; then
    # no block without a count: it could never give up
    echo '{"systemMessage": "nk gate: could not record the refusal, so it let the stop through. The check still fails."}'
    exit 0
  fi
  gate_tally "$dir" "$sid" stop_refused
  python3 - "$cmd" "$rc" "$out" <<'PY'
import json, sys
cmd, rc, path = sys.argv[1], sys.argv[2], sys.argv[3]
lines = [l[:400] for l in open(path, errors="replace").read().splitlines()[-30:]]
if len(cmd) > 500:
    cmd = cmd[:500] + "..."
head = "no kidding: the check `%s` still fails (exit %s). Fix it before you stop. Last 30 lines:\n" % (cmd, rc)
body = "\n".join(lines)
room = 6000 - len(head)
body = body[-room:] if room > 0 else ""  # cut from the front, the last lines stay
reason = head + body
print(json.dumps({"decision": "block", "reason": reason}))
PY
else
  { echo 0 > "$rfile"; } 2>/dev/null || true # a failed reset only means the next stop may give up again
  gate_tally "$dir" "$sid" gave_up
  receipt "gave up after $max refusals" >/dev/null
  python3 -c 'import json,sys; print(json.dumps({"systemMessage": "nk gate: gave up after %s refusals. The check still fails." % sys.argv[1]}))' "$max"
fi
exit 0
