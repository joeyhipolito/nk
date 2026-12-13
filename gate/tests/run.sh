#!/usr/bin/env bash
# nk gate tests. Plain bash; temp state and temp project folders.
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GATE="$HERE/../scripts/gate.sh"
STOP="$HERE/../scripts/stop.sh"
ROOT=$(mktemp -d "${TMPDIR:-/tmp}/nk-gate-tests.XXXXXX")
export NK_GATE_STATE="$ROOT/state"
unset CLAUDE_PROJECT_DIR NK_GATE_MAX NK_GATE_TIMEOUT NK_GATE_CHECK_LIMIT NK_GATE_TESTING_HOLD_SPAWN NK_GATE_TESTING_HOLD_RECORD
export NK_GATE_TESTING=1 # lets the hold switches work; testing_switch_needs_flag unsets it
P="$ROOT/proj"; mkdir -p "$P"
pass=0; failed=0

ok()   { echo "ok $1"; pass=$((pass+1)); }
fail() { echo "FAIL $1: $2"; failed=$((failed+1)); }
gate() { (cd "$1" && shift && bash "$GATE" "$@"); }
stop() { # project [session]
  printf '{"session_id":"%s","cwd":"%s","hook_event_name":"Stop"}' "${2:-s1}" "$1" | bash "$STOP"
}
stop_t() { # project transcript [session]: a stop whose hook input names a transcript
  python3 -c 'import json,sys; print(json.dumps({"session_id": sys.argv[1], "cwd": sys.argv[2], "transcript_path": sys.argv[3], "hook_event_name": "Stop"}))' \
    "${3:-s1}" "$1" "$2" | bash "$STOP"
}
# transcript entries, one JSON line each, as Claude Code writes them
tr_prompt()  { python3 -c 'import json,sys; print(json.dumps({"type":"user","uuid":sys.argv[1],"message":{"role":"user","content":sys.argv[2]}}))' "$1" "$2"; }
tr_command() { # uuid name: the user's /nk:<name>, then its expanded prompt (meta) and the reply
  tr_prompt "$1" "$(printf '<command-message>nk:%s</command-message>\n<command-name>/nk:%s</command-name>\n<command-args></command-args>' "$2" "$2")"
  python3 -c 'import json,sys; print(json.dumps({"type":"user","uuid":sys.argv[1]+"m","isMeta":True,"message":{"role":"user","content":[{"type":"text","text":"Show the output above as it is."}]}}))' "$1"
  python3 -c 'import json,sys; print(json.dumps({"type":"assistant","uuid":sys.argv[1]+"a","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}))' "$1"
}
tr_tool() { # uuid text: a tool result the agent's own command produced
  python3 -c 'import json,sys; print(json.dumps({"type":"user","uuid":sys.argv[1],"toolUseResult":{"stdout":sys.argv[2]},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t"+sys.argv[1],"content":sys.argv[2]}]}}))' "$1" "$2"
}
jget() { python3 -c 'import json,sys; d=json.loads(sys.stdin.read()); v=d.get(sys.argv[1],""); print(v)' "$1"; }
statedir() { python3 -c 'import hashlib,sys,os; print(hashlib.sha256(os.path.realpath(sys.argv[1]).encode()).hexdigest()[:16])' "$1"; }
reset() { rm -rf "$NK_GATE_STATE"; rm -f "$P"/flag; }

t() { local name="$1"; reset; "$name"; }

no_check_allows() {
  local o; o=$(stop "$P"); rc=$?
  [ "$rc" = 0 ] && [ -z "$o" ] && ok no_check_allows || fail no_check_allows "rc=$rc out=$o"
}
set_red_first() {
  local o; o=$(gate "$P" check test -f flag)
  [ "$o" = "nk gate: red first. The check fails now, as it should. The agent cannot stop until it passes." ] \
    && grep -q set_red "$NK_GATE_STATE/$(statedir "$P")/tally.tsv" && ok set_red_first || fail set_red_first "$o"
}
set_warns_when_green() {
  touch "$P/flag"
  local o; o=$(gate "$P" check test -f flag)
  [ "$o" = "nk gate: warning. The check already passes, so it proves nothing about the work to come. A check should fail before the work." ] \
    && [ "$(cat "$NK_GATE_STATE/$(statedir "$P")/check")" = "test -f flag" ] && ok set_warns_when_green || fail set_warns_when_green "$o"
}
failing_check_blocks() {
  gate "$P" check test -f flag >/dev/null
  local o; o=$(stop "$P")
  [ "$(jget decision <<<"$o")" = block ] && ok failing_check_blocks || fail failing_check_blocks "$o"
}
block_reason_has_output() {
  gate "$P" check 'echo MARKER_XYZ; exit 3' >/dev/null
  local r; r=$(stop "$P" | jget reason)
  [[ "$r" == *MARKER_XYZ* && "$r" == *"exit 3"* && "$r" == "no kidding:"* ]] && ok block_reason_has_output || fail block_reason_has_output "$r"
}
block_json_escapes() {
  gate "$P" check 'printf "a\"b\\\\c\nd\n"; exit 1' >/dev/null
  local o; o=$(stop "$P")
  python3 - "$o" <<'PY' && ok block_json_escapes || fail block_json_escapes "$o"
import json, sys
d = json.loads(sys.argv[1])
assert d["decision"] == "block"
assert 'a"b\\c\nd' in d["reason"], repr(d["reason"])
PY
}
gives_up_after_limit() {
  export NK_GATE_MAX=3
  gate "$P" check test -f flag >/dev/null
  local i o
  for i in 1 2 3; do o=$(stop "$P"); [ "$(jget decision <<<"$o")" = block ] || { fail gives_up_after_limit "stop $i: $o"; unset NK_GATE_MAX; return; }; done
  o=$(stop "$P"); unset NK_GATE_MAX
  [ -z "$(jget decision <<<"$o")" ] && [[ "$(jget systemMessage <<<"$o")" == "nk gate: gave up after 3 refusals."* ]] \
    && ok gives_up_after_limit || fail gives_up_after_limit "$o"
}
passing_check_allows() {
  gate "$P" check test -f flag >/dev/null
  stop "$P" >/dev/null
  touch "$P/flag"
  local o d; o=$(stop "$P"); d="$NK_GATE_STATE/$(statedir "$P")"
  python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert "decision" not in d and "Receipt:" in d["systemMessage"]' "$o" \
    && ls "$d"/receipts/*.txt >/dev/null 2>&1 && [ "$(cat "$d/refusals-s1")" = 0 ] \
    && ok passing_check_allows || fail passing_check_allows "$o"
}
timeout_blocks() {
  export NK_GATE_TIMEOUT=1
  gate "$P" check sleep 5 >/dev/null
  local s=$SECONDS o; o=$(stop "$P"); local el=$((SECONDS - s)); unset NK_GATE_TIMEOUT
  [ "$el" -lt 4 ] && [ "$(jget decision <<<"$o")" = block ] && [[ "$(jget reason <<<"$o")" == *"timed out"* ]] \
    && ok timeout_blocks || fail timeout_blocks "elapsed=$el out=$o"
}
tally_counts() {
  export NK_GATE_MAX=1
  gate "$P" check test -f flag >/dev/null
  stop "$P" >/dev/null   # refused
  stop "$P" >/dev/null   # gave up
  touch "$P/flag"; stop "$P" >/dev/null  # pass
  unset NK_GATE_MAX
  local o; o=$(gate "$P" tally)
  [ "$o" = "This week your agent stopped 3 times. 2 times the check still failed. The gate gave up 1 time." ] \
    && ok tally_counts || fail tally_counts "$o"
}
off_removes_check() {
  gate "$P" check test -f flag >/dev/null
  local o; o=$(gate "$P" off); local s; s=$(stop "$P")
  [ "$o" = "nk gate: off." ] && [ -z "$s" ] && ok off_removes_check || fail off_removes_check "$o / $s"
}
separate_projects() {
  local Q="$ROOT/proj2"; mkdir -p "$Q"
  gate "$P" check test -f flag >/dev/null
  gate "$Q" check true >/dev/null
  local a b; a=$(gate "$P" check); b=$(gate "$Q" check)
  [ "$a" = "test -f flag" ] && [ "$b" = "true" ] && [ "$(jget decision <<<"$(stop "$P")")" = block ] && [[ "$(stop "$Q")" == *passed* ]] \
    && ok separate_projects || fail separate_projects "$a / $b"
}
stdin_check_keeps_shell_syntax() {
  printf '%s\n' 'test -f flag && echo "foo bar"' | gate "$P" check - >/dev/null
  local c; c=$(gate "$P" check)
  [ "$c" = 'test -f flag && echo "foo bar"' ] && ok stdin_check_keeps_shell_syntax || fail stdin_check_keeps_shell_syntax "$c"
}
rearms_after_give_up() {
  export NK_GATE_MAX=1
  gate "$P" check test -f flag >/dev/null
  stop "$P" >/dev/null; stop "$P" >/dev/null   # refused, gave up
  gate "$P" check test -f flag2 >/dev/null
  local o; o=$(stop "$P"); unset NK_GATE_MAX
  [ "$(jget decision <<<"$o")" = block ] && ok rearms_after_give_up || fail rearms_after_give_up "$o"
}
waitdead() { # pid...: true when all are gone within 5 s
  local i p alive
  for i in $(seq 1 50); do
    alive=0; for p in "$@"; do kill -0 "$p" 2>/dev/null && alive=1; done
    [ "$alive" = 0 ] && return 0; sleep 0.1
  done
  return 1
}
rearms_after_give_up_stop() {
  export NK_GATE_MAX=2
  gate "$P" check test -f flag >/dev/null
  local a b c d
  a=$(jget decision <<<"$(stop "$P")"); b=$(jget decision <<<"$(stop "$P")")
  c=$(stop "$P"); d=$(jget decision <<<"$(stop "$P")"); unset NK_GATE_MAX
  [ "$a" = block ] && [ "$b" = block ] && [[ "$(jget systemMessage <<<"$c")" == *"gave up"* ]] && [ "$d" = block ] \
    && ok rearms_after_give_up_stop || fail rearms_after_give_up_stop "$a $b $c $d"
}
refusals_per_session() {
  export NK_GATE_MAX=2
  gate "$P" check test -f flag >/dev/null
  local r="" s
  for s in A B; do for i in 1 2; do r+="$(jget decision <<<"$(stop "$P" $s)") "; done; done
  local x; x=$(stop "$P" A); unset NK_GATE_MAX
  [ "$r" = "block block block block " ] && [[ "$(jget systemMessage <<<"$x")" == *"gave up"* ]] \
    && ok refusals_per_session || fail refusals_per_session "$r / $x"
}
timeout_kills_grandchild() {
  export NK_GATE_TIMEOUT=1
  gate "$P" check "echo \$\$ >> '$P/pids'; (echo \$BASHPID >> '$P/pids'; sleep 30; touch '$P/marker'; sleep 30) & sleep 30" >/dev/null
  rm -f "$P/pids"
  stop "$P" >/dev/null; unset NK_GATE_TIMEOUT
  sleep 0.3
  local pids; pids=$(cat "$P/pids" 2>/dev/null)
  [ -n "$pids" ] && waitdead $pids && [ ! -e "$P/marker" ] && ok timeout_kills_grandchild || fail timeout_kills_grandchild "pids=$pids"
}
reason_capped() {
  gate "$P" check 'for i in $(seq 1 200); do printf "L%03d" $i; head -c 1996 /dev/zero | tr "\\0" x; echo; done; exit 1' >/dev/null
  local r n; r=$(stop "$P" | jget reason); n=${#r}
  [ "$n" -le 6000 ] && [[ "$r" == *L200xxxx* ]] && [[ "$r" != *L100* ]] && ok reason_capped || fail reason_capped "len=$n"
}
refusal_write_fails_allows() {
  gate "$P" check test -f flag >/dev/null
  mkdir -p "$NK_GATE_STATE/$(statedir "$P")/refusals-s1"
  local o; o=$(stop "$P")
  [ "$o" = '{"systemMessage": "nk gate: could not record the refusal, so it let the stop through. The check still fails."}' ] \
    && ok refusal_write_fails_allows || fail refusal_write_fails_allows "$o"
}
receipts_unique() {
  gate "$P" check true >/dev/null
  stop "$P" >/dev/null; stop "$P" >/dev/null
  local n; n=$(ls "$NK_GATE_STATE/$(statedir "$P")"/receipts | wc -l | tr -d ' ')
  [ "$n" = 2 ] && ok receipts_unique || fail receipts_unique "files=$n"
}
timeout_clamped() {
  local a b c d
  a=$(NK_GATE_TIMEOUT=99999 bash "$GATE" timeout); b=$(NK_GATE_TIMEOUT=abc bash "$GATE" timeout)
  c=$(NK_GATE_TIMEOUT=20 bash "$GATE" timeout); d=$(bash "$GATE" timeout)
  [ "$a" = 840 ] && [ "$b" = 300 ] && [ "$c" = 20 ] && [ "$d" = 300 ] && ok timeout_clamped || fail timeout_clamped "$a $b $c $d"
}
hook_killed_kills_group() {
  NK_GATE_TIMEOUT=1 gate "$P" check "echo \$\$ > '$P/pid'; sleep 30; exit 1" >/dev/null
  rm -f "$P/pid"
  printf '{"session_id":"s1","cwd":"%s"}' "$P" | bash "$STOP" >/dev/null 2>&1 &
  local hp=$!
  sleep 1
  kill -TERM "$hp"
  local pid; pid=$(cat "$P/pid" 2>/dev/null)
  [ -n "$pid" ] && waitdead "$pid" && ok hook_killed_kills_group || fail hook_killed_kills_group "pid=$pid"
  wait "$hp" 2>/dev/null
}
tally_one_line() {
  gate "$P" check test -f flag >/dev/null; stop "$P" >/dev/null; stop "$P" >/dev/null
  local o; o=$(gate "$P" tally)
  [ "$(wc -l <<<"$o" | tr -d ' ')" = 1 ] && [[ "$o" == "This week your agent stopped"* ]] && ok tally_one_line || fail tally_one_line "$o"
}
project_from_git() {
  local R="$ROOT/repo" O="$ROOT/other"; mkdir -p "$R/.git" "$R/sub/deep" "$O"
  (cd "$R/sub" && CLAUDE_PROJECT_DIR="$O" bash "$GATE" check test -f flag >/dev/null)
  local c; c=$(cd "$R" && CLAUDE_PROJECT_DIR="$O" bash "$GATE" check)
  local o; o=$(stop "$R/sub/deep")
  local n; n=$(cat "$NK_GATE_STATE/$(statedir "$R")/project" 2>/dev/null)
  [ "$c" = "test -f flag" ] && [ "$n" = "$(cd "$R" && pwd -P)" ] && [ "$(jget decision <<<"$o")" = block ] \
    && [ ! -d "$NK_GATE_STATE/$(statedir "$O")" ] && ok project_from_git || fail project_from_git "c=$c n=$n o=$o"
}

check_exits_124_is_red() {
  local o; o=$(gate "$P" check 'exit 124')
  [ "$o" = "nk gate: red first. The check fails now, as it should. The agent cannot stop until it passes." ] \
    && grep -q set_red "$NK_GATE_STATE/$(statedir "$P")/tally.tsv" || { fail check_exits_124_is_red "set: $o"; return; }
  local s r; s=$(stop "$P"); r=$(jget reason <<<"$s")
  [ "$(jget decision <<<"$s")" = block ] && [[ "$r" == *"exit 124"* && "$r" != *"timed out"* ]] \
    && ok check_exits_124_is_red || fail check_exits_124_is_red "$s"
}
set_slow_branch() {
  local o; o=$(NK_GATE_CHECK_LIMIT=1 gate "$P" check sleep 5)
  [[ "$o" == "nk gate: stored. The check took over"*"not proven red"* ]] \
    && grep -q set_slow "$NK_GATE_STATE/$(statedir "$P")/tally.tsv" && ok set_slow_branch || fail set_slow_branch "$o"
}
sigterm_in_window() { # hold variable: TERM the hook while gate.sh is paused in that window and the check runs
  local hv="$1" err="$ROOT/hold-err" m="" hp i pid
  rm -f "$P/pid" "$err"
  printf '{"session_id":"s1","cwd":"%s"}' "$P" | env "$hv=1" bash "$STOP" >/dev/null 2>"$err" &
  hp=$!
  # the pause lasts 5 s; wait up to 5 s for its marker and the check's pid
  for i in $(seq 1 100); do
    m=$(sed -n 's/^nk gate hold: //p' "$err" 2>/dev/null | head -n 1)
    [ -n "$m" ] && [ -e "$m" ] && [ -s "$P/pid" ] && break; sleep 0.05
  done
  pid=$(cat "$P/pid" 2>/dev/null)
  if [ -z "$m" ] || [ ! -e "$m" ] || [ -z "$pid" ]; then
    kill -TERM "$hp" 2>/dev/null; wait "$hp" 2>/dev/null
    [ -z "$pid" ] || kill -KILL -- "-$pid" 2>/dev/null
    echo "[$hv: never paused in the window, or the check never started]"; return 1
  fi
  # the probe must see the live group first, or "gone" below would mean nothing
  kill -0 -- "-$pid" 2>/dev/null || { kill -TERM "$hp" 2>/dev/null; wait "$hp" 2>/dev/null; echo "[$hv: kill -0 cannot see group $pid]"; return 1; }
  kill -TERM "$hp"
  wait "$hp" 2>/dev/null
  for i in $(seq 1 50); do kill -0 -- "-$pid" 2>/dev/null || return 0; sleep 0.1; done
  kill -KILL -- "-$pid" 2>/dev/null
  echo "[$hv: group $pid left]"; return 1
}
sigterm_early_kills_group() {
  NK_GATE_CHECK_LIMIT=1 gate "$P" check "echo \$\$ > '$P/pid'; sleep 30; exit 1" >/dev/null 2>&1
  local bad="" d hp i pid
  # The two windows, hit for certain: TERM after the runner started but before
  # GATE_PID is set, and after the check started but before the runner has it.
  bad+=$(sigterm_in_window NK_GATE_TESTING_HOLD_SPAWN)
  bad+=$(sigterm_in_window NK_GATE_TESTING_HOLD_RECORD)
  # Then a sweep of TERM delays from the hook's start, with no pause.
  for d in 0 0.01 0.03 0.06 0.1 0.15 0.2 0.3 0.5; do
    rm -f "$P/pid"
    printf '{"session_id":"s1","cwd":"%s"}' "$P" | bash "$STOP" >/dev/null 2>&1 &
    hp=$!
    sleep "$d"
    kill -TERM "$hp" 2>/dev/null
    wait "$hp" 2>/dev/null
    sleep 0.5 # a check that was still starting would write its pid by now
    pid=$(cat "$P/pid" 2>/dev/null)
    [ -n "$pid" ] || continue
    for i in $(seq 1 50); do kill -0 -- "-$pid" 2>/dev/null || break; sleep 0.1; done
    if kill -0 -- "-$pid" 2>/dev/null; then bad+="[delay $d: group $pid left] "; kill -KILL -- "-$pid" 2>/dev/null; fi
  done
  [ -z "$bad" ] && ok sigterm_early_kills_group || fail sigterm_early_kills_group "$bad"
}
check_gets_signals() { # the check starts with TERM unblocked, though the runner blocks it while starting it
  local o; o=$(gate "$P" check 'kill -TERM $$; exit 0')
  [[ "$o" == "nk gate: red first."* ]] && ok check_gets_signals || fail check_gets_signals "$o"
}
home_repo_not_project() {
  local H="$ROOT/home"; mkdir -p "$H/.git" "$H/a" "$H/b"
  (cd "$H/a" && HOME="$H" bash "$GATE" check test -f flag >/dev/null)
  (cd "$H/b" && HOME="$H" bash "$GATE" check true >/dev/null)
  local a b sa; a=$(cd "$H/a" && HOME="$H" bash "$GATE" check); b=$(cd "$H/b" && HOME="$H" bash "$GATE" check)
  sa=$(printf '{"session_id":"s1","cwd":"%s"}' "$H/a" | HOME="$H" bash "$STOP")
  [ "$a" = "test -f flag" ] && [ "$b" = true ] && [ "$(jget decision <<<"$sa")" = block ] \
    && [ ! -d "$NK_GATE_STATE/$(statedir "$H")" ] && ok home_repo_not_project || fail home_repo_not_project "$a / $b / $sa"
}
max_bounds() {
  local v i o res=""
  for v in 99999999999 abc; do
    reset; gate "$P" check test -f flag >/dev/null
    for i in 1 2 3; do o=$(NK_GATE_MAX=$v stop "$P"); [ "$(jget decision <<<"$o")" = block ] || res+="[$v stop $i] "; done
    o=$(NK_GATE_MAX=$v stop "$P")
    [[ "$(jget systemMessage <<<"$o")" == "nk gate: gave up after 3 refusals."* ]] || res+="[$v gave up] "
  done
  [ -z "$res" ] && ok max_bounds || fail max_bounds "$res"
}
tally_singular() {
  gate "$P" check test -f flag >/dev/null; stop "$P" >/dev/null
  local o; o=$(gate "$P" tally)
  [ "$o" = "This week your agent stopped 1 time. 1 time the check still failed. The gate gave up 0 times." ] \
    && ok tally_singular || fail tally_singular "$o"
}
missing_project_allows() {
  local M="$ROOT/gone"; mkdir -p "$M"
  gate "$M" check test -f flag >/dev/null
  rmdir "$M"
  local o rc e; o=$(printf '{"session_id":"s1","cwd":"%s"}' "$M" | bash "$STOP" 2>"$ROOT/err"); rc=$?; e=$(cat "$ROOT/err")
  [ "$rc" = 0 ] && [ -z "$o" ] && [ -z "$e" ] || { fail missing_project_allows "rc=$rc out=$o err=$e"; return; }
  # gate.sh check in a folder that was removed under it
  mkdir -p "$M"
  o=$(cd "$M" && rmdir "$M" && bash "$GATE" check true 2>/dev/null); rc=$? # bash itself warns about getcwd on stderr
  [ "$rc" = 1 ] && [ "$o" = "nk gate: the project folder is missing." ] \
    && ok missing_project_allows || fail missing_project_allows "check: rc=$rc out=$o"
}
testing_switch_needs_flag() {
  local f="$ROOT/victim"; printf 'keep me\n' > "$f"
  gate "$P" check true >/dev/null
  local s=$SECONDS o
  o=$(printf '{"session_id":"s1","cwd":"%s"}' "$P" \
    | env -u NK_GATE_TESTING NK_GATE_TESTING_HOLD_SPAWN="$f" NK_GATE_TESTING_HOLD_RECORD="$f" bash "$STOP" 2>&1)
  local el=$((SECONDS - s))
  [ "$(cat "$f")" = "keep me" ] && [ "$el" -lt 2 ] && [[ "$o" == *passed* && "$o" != *"nk gate hold"* ]] \
    && ok testing_switch_needs_flag || fail testing_switch_needs_flag "elapsed=$el file=$(cat "$f") out=$o"
}
no_temp_left() {
  local T="$ROOT/tmpdir" hp left; mkdir -p "$T"
  TMPDIR="$T" gate "$P" check test -f flag >/dev/null          # red first
  TMPDIR="$T" stop "$P" >/dev/null                              # failing stop
  TMPDIR="$T" NK_GATE_CHECK_LIMIT=1 gate "$P" check sleep 5 >/dev/null # slow set
  TMPDIR="$T" NK_GATE_TIMEOUT=1 stop "$P" >/dev/null            # timed-out stop
  printf '{"session_id":"s1","cwd":"%s"}' "$P" | TMPDIR="$T" NK_GATE_TIMEOUT=5 bash "$STOP" >/dev/null 2>&1 &
  hp=$!; sleep 1; kill -TERM "$hp"; wait "$hp" 2>/dev/null     # cancelled stop
  gate "$P" check true >/dev/null
  TMPDIR="$T" stop "$P" >/dev/null                              # passing stop
  left=$(ls -A "$T" | grep nk-gate)
  [ -z "$left" ] && ok no_temp_left || fail no_temp_left "left: $left"
}
command_turn_not_refused() {
  gate "$P" check test -f flag >/dev/null
  local d tr o r1 t1 r2 t2 b; d="$NK_GATE_STATE/$(statedir "$P")"; tr="$ROOT/tr-cmd.jsonl"
  { tr_prompt u1 "fix the bug"; tr_command u2 check; } > "$tr"
  r1=$(cat "$d/refusals-s1" 2>/dev/null); t1=$(cat "$d/tally.tsv")
  o=$(stop_t "$P" "$tr"); r2=$(cat "$d/refusals-s1" 2>/dev/null); t2=$(cat "$d/tally.tsv")
  b=$(stop_t "$P" "$tr")
  [ -z "$o" ] && [ "$r1" = "$r2" ] && [ "$t1" = "$t2" ] && [ "$(jget decision <<<"$b")" = block ] \
    && ok command_turn_not_refused || fail command_turn_not_refused "first=$o refusals=$r1/$r2 second=$b"
}
tally_turn_not_refused() {
  gate "$P" check test -f flag >/dev/null
  gate "$P" tally >/dev/null
  local d tr o r1 t1 r2 t2 b; d="$NK_GATE_STATE/$(statedir "$P")"; tr="$ROOT/tr-tally.jsonl"
  { tr_prompt u1 "fix the bug"; tr_command u2 tally; } > "$tr"
  r1=$(cat "$d/refusals-s1" 2>/dev/null); t1=$(cat "$d/tally.tsv")
  o=$(stop_t "$P" "$tr"); r2=$(cat "$d/refusals-s1" 2>/dev/null); t2=$(cat "$d/tally.tsv")
  b=$(stop_t "$P" "$tr")
  [ -z "$o" ] && [ "$r1" = "$r2" ] && [ "$t1" = "$t2" ] && [ "$(jget decision <<<"$b")" = block ] \
    && ok tally_turn_not_refused || fail tally_turn_not_refused "first=$o refusals=$r1/$r2 second=$b"
}
old_marker_ignored() { # a pass-next marker an earlier build left lets nothing through and goes
  gate "$P" check test -f flag >/dev/null
  local d m o; d="$NK_GATE_STATE/$(statedir "$P")"
  m=$(mktemp "$d/pass-next-$(( $(date +%s) - 601 )).XXXXXX")
  touch -t "$(python3 -c 'import time; print(time.strftime("%Y%m%d%H%M.%S", time.localtime(time.time() - 601)))')" "$m"
  o=$(stop "$P")
  [ "$(jget decision <<<"$o")" = block ] && [ ! -e "$m" ] && ok old_marker_ignored || fail old_marker_ignored "out=$o marker_left=$([ -e "$m" ] && echo yes)"
}
agent_command_still_refused() { # the agent runs gate.sh tally and check itself, then stops
  gate "$P" check test -f flag >/dev/null
  gate "$P" tally >/dev/null; gate "$P" check >/dev/null
  local tr o1 o2; tr="$ROOT/tr-agent.jsonl"
  { tr_prompt u1 "fix the bug"; tr_tool u2 "This week your agent stopped 0 times."
    tr_tool u3 '<command-message>nk:tally</command-message><command-name>/nk:tally</command-name>'; } > "$tr"
  o1=$(stop_t "$P" "$tr"); o2=$(stop "$P")
  [ "$(jget decision <<<"$o1")" = block ] && [ "$(jget decision <<<"$o2")" = block ] \
    && ok agent_command_still_refused || fail agent_command_still_refused "with transcript=$o1 without=$o2"
}
other_session_command_still_refused() { # session B's /nk:tally does not let session A stop
  gate "$P" check test -f flag >/dev/null
  local ta tb a b; ta="$ROOT/tr-a.jsonl"; tb="$ROOT/tr-b.jsonl"
  tr_prompt u1 "fix the bug" > "$ta"
  { tr_prompt v1 "hello"; tr_command v2 tally; } > "$tb"
  a=$(stop_t "$P" "$ta" sA); b=$(stop_t "$P" "$tb" sB)
  [ "$(jget decision <<<"$a")" = block ] && [ -z "$b" ] \
    && ok other_session_command_still_refused || fail other_session_command_still_refused "A=$a B=$b"
}
skill_command_still_refused() { # the agent starts /nk:tally through its Skill tool, then stops
  gate "$P" check test -f flag >/dev/null
  local tr o; tr="$ROOT/tr-skill.jsonl"
  { tr_prompt u1 "fix the bug"
    python3 -c 'import json; print(json.dumps({"type":"user","uuid":"u2","sourceToolUseID":"toolu_1","message":{"role":"user","content":"<command-message>nk:tally</command-message>\n<command-name>/nk:tally</command-name>"}}))'
    python3 -c 'import json; print(json.dumps({"type":"user","uuid":"u3","sourceToolUseID":"toolu_1","message":{"role":"user","content":[{"type":"text","text":"<command-message>nk:tally</command-message>\n<command-name>/nk:tally</command-name>"}]}}))'
  } > "$tr"
  o=$(stop_t "$P" "$tr")
  local fm=1 f; for f in "$HERE"/../commands/*.md; do grep -qx 'disable-model-invocation: true' "$f" || fm=0; done
  [ "$(jget decision <<<"$o")" = block ] && [ "$fm" = 1 ] \
    && ok skill_command_still_refused || fail skill_command_still_refused "out=$o commands_model_invocable=$((1-fm))"
}
next_prompt_runs_check() { # after the command turn, a new prompt's stop runs the check
  gate "$P" check test -f flag >/dev/null
  local tr o1 o2; tr="$ROOT/tr-next.jsonl"
  tr_command u1 off > "$tr"; o1=$(stop_t "$P" "$tr")
  tr_prompt u2 "now do the work" >> "$tr"; o2=$(stop_t "$P" "$tr")
  [ -z "$o1" ] && [ "$(jget decision <<<"$o2")" = block ] \
    && ok next_prompt_runs_check || fail next_prompt_runs_check "command=$o1 next=$o2"
}

for n in no_check_allows set_red_first set_warns_when_green failing_check_blocks block_reason_has_output \
  block_json_escapes gives_up_after_limit passing_check_allows timeout_blocks tally_counts off_removes_check separate_projects stdin_check_keeps_shell_syntax rearms_after_give_up \
  rearms_after_give_up_stop refusals_per_session timeout_kills_grandchild reason_capped refusal_write_fails_allows receipts_unique timeout_clamped hook_killed_kills_group tally_one_line project_from_git \
  check_exits_124_is_red set_slow_branch sigterm_early_kills_group check_gets_signals home_repo_not_project max_bounds tally_singular \
  missing_project_allows testing_switch_needs_flag no_temp_left command_turn_not_refused tally_turn_not_refused old_marker_ignored \
  agent_command_still_refused other_session_command_still_refused next_prompt_runs_check skill_command_still_refused; do
  t "$n"
done
rm -rf "$ROOT"
echo "gate tests: $pass passed, $failed failed"
[ "$failed" = 0 ]
