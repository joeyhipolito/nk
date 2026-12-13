# nk

nk runs missions for coding agents. A mission is a Markdown file that lists phases of work. Each
phase has a check, a command that must exit 0. A phase passes when its check passes, not when the
agent says it is done. A review phase fails when its reviewer reports blockers or cannot be read.

Every run writes one log file. `nk status`, `nk timeline`, cost figures and the delivery summary are
all read from that log.

nk is the mission engine of Nanika. It lives in its own repository,
github.com/joeyhipolito/nk, and the Rust workspace is the repository root. The repository was renamed
from an earlier project and keeps that project's commits. nk's own development history is not public:
nk arrived in this repository as one commit.

nk is a Rust program. It starts Claude Code (`claude`) or Codex (`codex`) as child processes and
gives each phase its own git worktree and branch. Your own checkout is never touched.

This is the work of one person, built first for their own use. Expect rough edges. It has been
used and tested on macOS only.

## What you need

- Rust 1.85 or newer (the code uses edition 2024).
- `git` 2.31 or newer, and `bash`.
- `claude` (Claude Code, version 2.1.314 or newer, which the sandbox needs) or `codex`, installed and
  signed in. nk starts them and they bill your account. nk can limit what a run may spend with `--budget`.
- macOS. The sandbox is built and tested there. Other systems are untried.
- Optional: `gh`, for `nk deliver --pr`.
- Optional: Google's `colab` command-line tool, for running heavy checks on another machine. It is off
  unless you write a `remote.json` file.
- Optional: the Nanika app and its `nika` program, for the parts that need it. They are not public (see
  below).

## Install from source

```sh
cargo build --release -p nk-cli       # the program is target/release/nk
cargo install --path crates/nk-cli    # or install it as `nk` in ~/.cargo/bin
nk --help
nk doctor                             # what a run would use, and what is wrong
```

Build and test one crate at a time with `-p <crate>`. A whole-workspace build is slow and heavy.
The tests use fake agents and spend nothing: `cargo test -p nk-cli`.

## A first mission, end to end

Make a small repository with one commit:

```sh
mkdir demo && cd demo
git init -q -b main
printf '# demo\n' > README.md
git add README.md && git commit -q -m "first commit"
```

Write `mission.md` in it:

```markdown
---
title: Add slugify
repo: .
---

PHASE: slugify | OBJECTIVE: Add `slugify(text)` to `slug.py`. It lowercases the text and joins its words with `-`. Add `test_slug.py` with tests for it. `python3 -m unittest test_slug` passes | CHECK: python3 -m unittest test_slug | CHECK: grep -q "def slugify" slug.py

PHASE: review | OBJECTIVE: Review the change for correctness and test coverage. Report blockers only for real defects | KIND: review | DEPENDS: slugify
```

Read it back without starting any agent:

```sh
nk check mission.md
```

Both checks fail today, because the files do not exist. That is the point: a check should fail
before the work and pass after it. nk runs each check once before the work and records the result.

Run it:

```sh
nk run mission.md --budget 2
```

nk prints the run id first, then one line for each step. When the run ends it prints a line such as
`run finished: accepted in 4m12s, 2 attempts, $0.4100`. The exit code is 0 when the run was
accepted, 1 when it failed, 130 when you cancelled it with Ctrl-C and 2 for a bad command line or
mission file.

Look at what happened:

```sh
nk runs                      # runs, newest first
nk status <run>              # outcome, each phase, checks, cost
nk timeline <run>            # a tree of phases, attempts, checks and verdicts
```

The work is on the branch `nk/<run>`. Take it when you are ready:

```sh
nk deliver <run> --dry-run   # what it would do, command by command
nk deliver <run> --merge     # or --patch, or --pr
```

`<run>` can be a run id, any unique start of one, or a path to the run's folder.

## What works alone

These need only nk, git and an agent program:

- `nk check`, `nk run`, `nk resume`, `nk status`, `nk watch`, `nk timeline`, `nk runs`
- `nk plan "<goal>"` drafts a mission file from a sentence. It never runs it.
- `nk adopt` adds the checks that an older mission file lacks.
- `nk deliver`: a patch, a merge or a pull request (`gh` for the last).
- `nk doctor`, `nk prune`, `nk stats`, `nk effort report`
- `nk eval run` and `nk eval compare`, which score the engine on cases you write.
- `nk room`, which limits how much heavy work runs at once on one machine.
- `nk remote`, with `colab` installed and a `remote.json` you write.

## The gate, for Claude Code on its own

If you only want nk's rule inside an ordinary Claude Code session, install the plugin in `gate/`:

```
/plugin marketplace add joeyhipolito/nk
/plugin install nk@nk
```

`/nk:check <command>` sets a command that must exit 0. It runs straight away and should fail, since the
work is not done yet. While it fails, Claude Code may not stop: the Stop hook runs it again and hands
the failure back, up to three times a session, then lets the stop through. A pass writes a receipt.
`/nk:tally` prints the week's counts and `/nk:off` removes the check. It runs on your machine and sends
nothing anywhere. It is not nk: there is no fresh reviewer, no worktree and no budget. `gate/README.md`
has the rest.

## What needs the Nanika app

The Nanika app and its `nika` program are not public. They are the author's own tools, and you
cannot get them from this repository or from anywhere else. nk works without them. These parts need
them, and do nothing useful without them:

- `nk serve` runs nk as an agent inside the Nanika app, so missions can be started from a chat.
  `nk serve check`, `nk serve drain` and `nk answers` go with it. Without `nika`, `nk serve check`
  reports a problem, and `nk serve` has nothing to serve.
- `--ask nika`, `--nika-channel` and the upload of a run's trace and patch need the `nika` program.
  Without it, a run that asks for one of them stops with a "cannot start nika" error. A run that does
  not ask for them never calls `nika`. `nk doctor` shows `nika` as an optional program, with the note
  that without it nothing is reported to Nanika and nobody is asked there.
- `nk brief` writes a short brief of your work at the start of a session. It reads the Nanika
  tracker, notes and scheduler files of the author's own setup, so it shows little without them.

## Where nk keeps things

nk keeps its own files in one folder in your home folder, `~/.alluka/engine/`. If you find `~/.alluka`
there and wonder where it came from, it is nk's. The name is older than nk.

- `runs/`: one folder for each run, with its log and its files. `NK_RUNS_DIR` or `--runs-dir` moves it.
- `worktrees/`: the git worktrees that runs work in. `NK_WORKTREES_DIR` or `--worktrees-dir` moves it.
- `room/`: the queue for heavy work (`nk room`).
- `remote.json`, `serve.json`, `prices.json`: settings you write yourself, only if you use remote
  checks, `nk serve` or a price table. They do not exist until you make them. `prices.json` is
  described at the top of `crates/nk-worker/src/price.rs`.

nk also reads two kinds of folder that it never writes:

- **Personas**, the files that give a phase a role: the `personas` folder inside a folder named
  `nanika` in your home folder. `--personas-dir` or `NK_PERSONAS_DIR` names another. A missing
  folder is fine: nk runs without personas.
- **Skills**, the Claude Code skills a worker may be shown: `~/.claude/skills`, then the
  `.claude/skills` folder inside that same `nanika` folder. `--skills-dir` (it may be repeated) or
  `NK_SKILLS_DIRS` (folders separated by `:`) names others.

`nk doctor` prints the places nk would use.

## What is not here

- No nk development history. The repository keeps the commits of the earlier project it was renamed from, and nk arrived as one commit.
- No packaged release. You build from source.
- No Windows. No Linux testing.
- No eval cases. The ones the author uses are real past missions and stay private.
- No documentation site yet. This file, `crates/*/src` and `nk --help` are the manual.
- No promise of support. See `CONTRIBUTING.md`.

## Before you run a mission

A mission file is code. Each `CHECK` line runs as you, through `bash`. Read a mission before you run
it, the same way you would read a script. Read `SECURITY.md` for what nk may do on your machine and
what leaves it.

## More

- `DESIGN.md`: the ideas behind nk, in one page.
- `SECURITY.md`: how to report a problem, and what nk can and cannot protect.
- `CONTRIBUTING.md`: how to send a change.
- `LICENSE`: MIT.
