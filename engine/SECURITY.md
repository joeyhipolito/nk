# Security

## Reporting a problem

nk lives in the `engine/` folder of the Nanika repository. Use GitHub's private vulnerability
reporting for that repository: open the Security tab and choose "Report a vulnerability". Please do not put the details in a public issue or pull request.

If that button is not there, open a public issue that says only that you have a security report and
asks for a private way to send it. Leave out the details.

Please say which version or commit you used, what you did, what you expected and what happened.
This is a one-person project. I read reports as soon as I can and cannot promise a date.

## What nk may do on your machine

nk is a program that starts other programs. Know this before you run it.

- **It starts agents.** For each phase nk starts `claude` or `codex` as a child process. An agent
  reads files, edits files and runs commands. Without the sandbox it has your permissions.
- **It runs the commands in a mission file.** Every `CHECK` line runs as you, through `bash`, in the
  phase's workspace. A mission file is code. Read it before you run it.
- **It makes worktrees and branches.** Each run gets a git worktree and a branch named `nk/<run>`
  in your repository. Your checked-out branch and files are not touched. nk never pushes by itself.
  A worker's `git push` is made to fail, and with the sandbox on the credentials a push needs are
  hidden. An agent that sets out to undo this can: it can unset the variables nk sets, run
  `git -c`, or use a program that is not `git push`, such as `gh` or `curl`. See
  `crates/nk-worker/src/guard.rs` for what the guard does and does not stop. `nk deliver --pr`
  pushes the run's branch and opens a pull request, only when you ask for it.
- **It writes logs.** Each run's log and folder are stored in nk's own folder in your home
  folder, `~/.alluka/engine/` (`runs/` and `worktrees/` inside it; the README lists the rest). They hold the agents' messages, check output and the changes the run made. They stay on
  disk unless you upload them (see below).

## The sandbox: what it stops

With the sandbox on, which is the default, a writing agent is confined:

- It can write files only in its own workspace, the system temp folders, the folders you name with
  `--writable`, and nk's own tool cache folders. It cannot write your own caches, so code planted in
  a cache cannot run later in your own builds.
- It cannot read your credential stores: `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, `~/.npmrc`,
  `~/.config/gh` and more. `nk doctor` lists the ones that exist on your machine. `--hide PATH` adds
  a path to the list. `--readable PATH` takes one off.
- It cannot change the source repository's branches or refs, or the git pointer of its workspace.
  The engine makes the commits. Before every git call on a workspace, the engine checks that the
  pointer is what it recorded, and refuses if it is not.
- The environment it starts with has tokens, keys, passwords and cloud credentials removed.
  `--pass-env NAME` lets one name through.
- **Checks are walled too, but less tightly.** On macOS a check runs as you under
  `/usr/bin/sandbox-exec`. The wall hides the same credential stores from reading. A check may not
  write the files that run code later: your shell start-up files, `~/Library/LaunchAgents`,
  `~/.alluka/bin`, Claude's settings and hooks, git's config and `~/.ssh`. Everything else is
  writable and the network is open. Without `sandbox-exec`, a check runs with no wall and nk says
  so in a note. If the wall exists but cannot be applied (nk is itself inside a sandbox), the run
  fails at its start with one plain sentence, and does not go on unwalled.
- A reviewer is confined the same way. It may run the project's tests. What it leaves behind is
  thrown away, and its verdict is read only from its final message.

The walls are made with Claude Code's sandbox and a Codex permission profile that nk builds for
each attempt. A Claude Code older than 2.1.314 cannot enforce them, and nk stops the run instead of
running unconfined. `--sandbox off` removes all of this, and nk says so in capital letters.

## The sandbox: what it does not stop

- **The network is open.** Anything an agent can read can leave the machine. The sandbox hides
  listed credential stores. It does not hide the rest of your files from reading.
- **Checks run as you, with a narrow wall.** A check runs your project's tests, and those tests are
  code the agent wrote. That code runs with your permissions whenever a check runs. The wall above
  only hides credential stores from it and keeps it from writing the few files that run code later.
  It can read the rest of your files, write anywhere else and use the network. The environment of a
  check is filtered too. Read the diff of a run before you trust its code.
- **The wall is only as strong as the programs that enforce it.** A flaw in Claude Code's sandbox or
  in Codex's is outside nk's control.
- **Tool caches.** nk gives each build tool its own cache folder, so the first run of a toolchain
  downloads again. A private registry that worked from your warm caches may fail in a worker.
- **Only macOS has been tested.** On another system, treat the sandbox as untested.

## What leaves the machine, and where

nk itself has no telemetry and no update check. Data leaves in these ways only.

1. **To the agents' providers.** `claude` and `codex` send prompts and the files they read to their
   own services. That is how they work, and their terms apply. `nk plan` and `nk adopt` use them
   too.
2. **To a Nanika server, if you use `--nika-channel` or `nk serve`.** A run then posts its progress
   to a Nanika channel and sends its whole event log and its change as one patch, through the
   `nika` program. `--no-upload` keeps the messages and skips the log and the patch. `"upload": false`
   in the `nk serve` settings does that for every mission. Without a Nanika channel, nothing is sent.
3. **To a Colab runtime, if you write a `remote.json`.** Remote checks are off until that file
   exists. When on, a heavy check's command and the workspace's files are sent through the `colab`
   tool to a runtime in your Google account, where the command runs. The files git tracks, and the
   files it would track, are sent. `.git` is not sent. Files named like secrets (`.env`, `.env.*`,
   keys, `.npmrc` and similar) are left out, and so are links that leave the workspace. A repository's
   `send_also` list can name exact paths, each tracked by git, that are sent even though their names
   look secret. The machine does not get your environment. The agent itself never runs there.
4. **To an AI gateway, if you set a Jev key file.** Jev is the name of a small, fast scoring model.
   nk can ask it, through Vercel's AI Gateway (`https://ai-gateway.vercel.sh/v1/evaluate`, with
   your key), which tier a phase should start on and what kind of message a chat line is. It is off
   unless a key file is named in the `nk serve` settings or in `NK_JEV_KEY_FILE`. The request holds
   the text of the phase or message.
5. **To your git remote, with `nk deliver --pr`.** It pushes the run's `nk/` branch and opens a pull
   request with `gh`.

If you find a way for data to leave that is not on this list, please report it.
