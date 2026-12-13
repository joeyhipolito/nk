# nk gate

A Claude Code plugin that will not let the agent stop while your check fails.

It is nk's rule in its smallest form: one check, one session. You give it a command. When the agent tries to stop, the gate runs the command. If it fails, the agent is told why and must keep working. If it passes, the agent stops and a receipt is written.

## Install

```
/plugin marketplace add joeyhipolito/nk
/plugin install nk@nk
```

## Commands

- `/nk:check <command>` stores the check and runs it once. It should fail now ("red first"); a warning means it already passes and proves nothing. With no command it shows the stored check.
- `/nk:tally` shows the last 7 days: how often the agent stopped, how often the check still failed, how often the gate gave up.
- `/nk:off` removes the check.

The turn of a /nk command is never refused: the first stop of a turn you started with /nk:check, /nk:tally or /nk:off goes through without running the check (the hook reads this from the session's transcript, so a command the agent runs itself, by its shell or its Skill tool, does not count; the three commands cannot be started by the model).

After `NK_GATE_MAX` refusals in one session the gate gives up and lets the agent stop, so a broken check cannot trap a session.

The refusal count is per session. It resets when the check passes, when the gate gives up, and when a new check is set.

`/nk:check` runs inside Claude Code's 2-minute limit for `!` commands, so its first run of the check stops after 100 s (or `NK_GATE_TIMEOUT` if that is smaller; tests lower the limit with `NK_GATE_CHECK_LIMIT`). Only a real timeout, which the gate records itself, counts as slow: a check that exits 124 on its own is a plain failure. If it takes longer, the check is still stored, but it was not proven red; the stop hook gives it the full `NK_GATE_TIMEOUT`.

Claude Code replaces `${CLAUDE_...}` variables written inside a check before the check is stored, so do not rely on them in a check.

## What it is not

No fresh reviewer, no worktree, no budget, no model ladder. That is nk itself: see the [main README](../README.md).

## State

The project is the git repo Claude is in (the nearest folder with a `.git`), else the folder it is in. If that repo is your `$HOME`, the folder itself is the project. A command and the hook agree whenever they are in the same repo. No environment variable is read to find it.

State lives per project in
`${NK_GATE_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/nk-gate}/<first 16 hex of sha256 of the project path>/`:
`check`, `project`, `refusals-<session_id>`, `tally.tsv`, `receipts/<unix time>-<session id>-<random>.txt`.

## Environment variables

The `NK_GATE_*` variables reach the hook only if they are exported in the shell that starts `claude`, or set in the `env` block of Claude Code's settings.

- `NK_GATE_STATE`: where state lives.
- `NK_GATE_TIMEOUT`: seconds the check may run in the stop hook, whole seconds from 1 to 840 (default 300; a bad value means 300). On timeout the whole process group is killed and the check counts as failed.
- `NK_GATE_MAX`: how many times a session is refused before the gate gives up, a whole number from 1 to 99, default 3 (anything else means 3).

Tests alone set `NK_GATE_CHECK_LIMIT` (the first run's limit in `/nk:check`, whole seconds from 1 to 100) and `NK_GATE_TESTING_HOLD_SPAWN` / `NK_GATE_TESTING_HOLD_RECORD` (a 5 s pause inside each window where a cancel of the hook must still kill the check). The hold switches work only when `NK_GATE_TESTING=1` is set too, and their values are never used as paths. Leave them all unset.

Each run of the check gets its own private temp folder (made with `mktemp -d` under `$TMPDIR`), removed when the run ends, the hook is cancelled included.

If the project folder is missing or cannot be entered, the stop hook lets the stop through silently, and `/nk:check` says `nk gate: the project folder is missing.`

## Privacy

Bash and the python3 standard library only. No network. Nothing leaves the machine.

## A slow check

The check runs on every stop attempt, so a slow check makes every stop slow. Keep it fast.

## Tests

`bash tests/run.sh`
