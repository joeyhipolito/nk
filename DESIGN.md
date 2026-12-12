# How nk is designed

This is a short account of the ideas. The code is the full account.

## Missions and phases

A mission is a Markdown file. Its text is for people. Its `PHASE:` lines are for nk. A phase says
what must be true when it is done (the objective), which phases must pass first, and which checks
prove it. nk runs the phases one at a time, in order, each in its own git worktree on its own
branch. A phase that fails makes the phases that depend on it skip. The others still run.

## Checks decide

An agent saying "done" proves nothing. A phase passes when its check commands exit 0. nk runs them
itself, outside the agent, after the agent stops. A work phase with no check is refused unless the
mission says it may be unchecked.

## Checks that fail first

A check that always passes proves nothing. So before the first attempt of a work phase, nk runs
its checks once and records which already pass. The agent is told. If every check passed before
any work, nk warns that the phase proved nothing, and a run can be told to refuse such a phase.

## One log

Every run is one append-only file of events. Status, cost, the timeline, the delivery summary and
what the Nanika app shows are all folded from that file. Nothing else holds state. A run whose
process died can be resumed from its log.

## The tier ladder

A phase starts on a tier: quick, work, think or apex, from the smallest model to the strongest.
Each failed attempt moves one tier up and carries what failed into the next prompt. A phase that
has used its attempts asks a person, if one can be asked, and fails if not. Cost is recorded for
every attempt. A run may be given a budget. When it is reached, nk asks a person whether to go on,
or fails the phase.

## Reviews fail closed

A review phase reads the work of the phases it depends on and ends with a verdict: blockers and
warnings. Blockers send the work back, with the blockers in the prompt. A verdict nobody can read
fails the phase. A reviewer may run the project's tests, confined like a writer. Whatever it
leaves behind is thrown away, and only its final message counts as the verdict. After the first
review, later reviews judge the fix and write other findings down without blocking.

## Confinement

A writing agent runs inside a sandbox: it writes only in its workspace and temp folders, it cannot
read credential stores, its `git push` is made to fail, and it does not make the commits. The
engine commits, and it checks before every git call that the workspace's git pointer is the one it
recorded. Checks run as the user, with a filtered environment, under a lighter wall: it hides the
same credential stores from reading and keeps a check from writing the files that run code later
(shell start-up files, LaunchAgents, git and Claude settings, `~/.ssh`). Everything else is writable
and the network is open. `SECURITY.md` says what this does and does not protect.

## Delivery

An accepted run leaves its work on a branch. Taking it further is the user's decision: a patch
file, a merge or a pull request, each with a dry run first. Nothing is merged or pushed by
itself.

## Asking people

A run can stop and ask: try again, accept anyway, or stop. It asks on the terminal, or through the
Nanika app, or never.

## Measuring changes

An eval set of past missions can be replayed against the engine and scored. `nk eval compare`
shows which cases got better or worse after a change, with cost and time beside each.

## Shape of the code

One Cargo workspace, one crate for each job, and `nk-core` for the types and traits they share.
Synchronous Rust with threads and child processes. No async runtime. Crates depend on `nk-core`
and a few others, and take a trait where they need another crate's behaviour so that tests can use
a small fake.
